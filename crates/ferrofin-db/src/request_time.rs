//! How long a request uses the database: the time its statements run and the
//! time it waits for a connection.
//!
//! Both are wall-clock time of the request and never overlap, so together they
//! are never longer than the request. Four statements of 2 ms side by side are
//! 2 ms of it, not 8.
//!
//! [`measure`] runs a request with a clock of its own, and every statement of
//! [`crate::sql`] in the request's task finds it: also the ones it joins
//! (`tokio::try_join!`, `buffered`). **`tokio::spawn` loses the clock.** Work
//! that a request spawns and waits for is spawned as [`inherited`]`(work)`; work
//! that goes on without the request is spawned as it is, and not counted. Nor is
//! what a WASM plugin's web route asks for: the plugin has a thread of its own.
//! Outside a request (a scan, a scheduled task, a server with its metrics off) a
//! statement finds no clock, and that look-up is all this costs.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::Either;

tokio::task_local! {
    /// The clock of the request this task works for.
    static CLOCK: Arc<Clock>;
}

/// How long a request used the database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestTime {
    /// While at least one statement of the request ran, `COMMIT` and `ROLLBACK`
    /// among them. A read that streams its rows runs until it ends or is
    /// dropped, the time its caller takes over a row included.
    pub query: Duration,
    /// While none ran and at least one waited for a connection: for a free one,
    /// for a new one to open, and for the ping of one that was idle for long.
    /// Beginning a transaction on a pool is such a wait in full, with the write
    /// lock and `BEGIN`.
    pub connection_wait: Duration,
}

/// Runs a request; its answer, and how long it used the database.
pub async fn measure<T>(request: impl Future<Output = T>) -> (T, RequestTime) {
    let clock = Arc::<Clock>::default();
    let answer = CLOCK.scope(Arc::clone(&clock), request).await;
    // A task that got the clock may still run a statement: up to now, it counts.
    let time = clock.change(|_| ());
    (answer, time)
}

/// `work` with the clock of the request it is called in, for a task that the
/// request starts and waits for.
pub fn inherited<F: Future>(work: F) -> impl Future<Output = F::Output> {
    match CLOCK.try_with(Arc::clone) {
        Ok(clock) => Either::Left(CLOCK.scope(clock, work)),
        Err(_) => Either::Right(work),
    }
}

/// Counts one use of the database in the request's time until the first guard is
/// dropped; with `waits`, as a wait for a connection until the second is. Both
/// are `None` outside a request.
pub(crate) fn count(waits: bool) -> (Option<Open>, Option<Waiting>) {
    let Ok(clock) = CLOCK.try_with(Arc::clone) else {
        return (None, None);
    };
    clock.change(|state| {
        state.open += 1;
        state.waiting += u32::from(waits);
    });
    let waiting = waits.then(|| Waiting(Arc::clone(&clock)));
    (Some(Open(clock)), waiting)
}

/// A use of the database that has not ended, waiting for a connection or
/// running.
#[derive(Debug)]
pub(crate) struct Open(Arc<Clock>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.change(|state| state.open -= 1);
    }
}

/// One that still waits for its connection.
#[derive(Debug)]
pub(crate) struct Waiting(Arc<Clock>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.change(|state| state.waiting -= 1);
    }
}

/// The clock of one request.
#[derive(Debug, Default)]
struct Clock(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// How many uses of the database are open, waiting ones included.
    open: u32,
    /// How many of them wait for a connection.
    waiting: u32,
    /// The last change of either, up to which `time` counts.
    changed: Option<Instant>,
    time: RequestTime,
}

impl Clock {
    /// Counts the time since the last change for what was open during it, then
    /// makes this one. The time up to now.
    fn change(&self, make: impl FnOnce(&mut State)) -> RequestTime {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let passed = state
            .changed
            .replace(now)
            .map_or(Duration::ZERO, |changed| now.duration_since(changed));
        if state.open > state.waiting {
            state.time.query += passed;
        } else if state.open > 0 {
            state.time.connection_wait += passed;
        }
        make(&mut state);
        state.time
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;
    use futures_util::future::FutureExt as _;

    use super::*;
    use crate::sql;
    use crate::test_support::test_db;

    /// How many uses of the database `clock` has open, and how many of them wait.
    fn uses(clock: &Clock) -> (u32, u32) {
        let state = clock.0.lock().expect("the clock");
        (state.open, state.waiting)
    }

    /// A client that hangs up drops its request, in the middle of a wait or of a read.
    #[tokio::test]
    async fn a_dropped_request_leaves_nothing_open() {
        let db = test_db().await;

        let held = db.writer().acquire().await.expect("the one connection");
        let (begun, clock) = tokio::sync::oneshot::channel();
        let mut request = Box::pin(measure(async {
            begun.send(CLOCK.with(Arc::clone)).expect("the test");
            sql::query("SELECT 1").execute(db.writer()).await
        }));
        assert!(request.as_mut().now_or_never().is_none());
        let clock = clock.await.expect("a clock");
        assert_eq!(uses(&clock), (1, 1), "it does not wait");
        drop(request);
        assert_eq!(uses(&clock), (0, 0), "a wait");
        drop(held);

        let (at_a_row, clock) = tokio::sync::oneshot::channel();
        let mut request = Box::pin(measure(async {
            let mut rows = sql::query("SELECT 1 UNION ALL SELECT 2").fetch(db.pool());
            rows.next().await.expect("a row").expect("read");
            at_a_row.send(CLOCK.with(Arc::clone)).expect("the test");
            std::future::pending::<()>().await;
        }));
        let clock = tokio::select! {
            _ = &mut request => unreachable!("it never ends"),
            clock = clock => clock.expect("a clock"),
        };
        assert_eq!(uses(&clock), (1, 0), "it does not read");
        drop(request);
        assert_eq!(uses(&clock), (0, 0), "a read");
    }
}
