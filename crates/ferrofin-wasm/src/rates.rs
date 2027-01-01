//! How often a plugin may do what reaches people or costs the server work.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// At most so many of a thing in a time.
struct Rate {
    max: usize,
    window: Duration,
    /// What `max` counts, for the refusal.
    what: &'static str,
    /// When the ones of the last `window` were.
    at: Mutex<VecDeque<Instant>>,
}

impl Rate {
    fn new(max: usize, window: Duration, what: &'static str) -> Self {
        let at = Mutex::default();
        Self {
            max,
            window,
            what,
            at,
        }
    }

    /// Counts one at `now`, unless it is one too many.
    fn count(&self, now: Instant) -> Result<(), String> {
        let mut at = self.at.lock().unwrap_or_else(PoisonError::into_inner);
        at.retain(|at| now.saturating_duration_since(*at) < self.window);
        if at.len() >= self.max {
            return Err(format!("at most {} {}", self.max, self.what));
        }
        at.push_back(now);
        Ok(())
    }
}

/// What a plugin did lately. One for all the instances a plugin goes through,
/// so that a trap does not start it anew. The numbers are in the WIT contract.
pub struct Rates {
    messages: Rate,
    refreshes: Rate,
    activity: Rate,
}

impl Default for Rates {
    fn default() -> Self {
        let (minute, hour) = (Duration::from_mins(1), Duration::from_hours(1));
        Self {
            messages: Rate::new(30, minute, "messages a minute"),
            refreshes: Rate::new(60, hour, "refreshes an hour"),
            activity: Rate::new(60, hour, "activity entries an hour"),
        }
    }
}

impl Rates {
    /// Counts a message, unless it is one too many.
    pub(crate) fn message(&self) -> Result<(), String> {
        self.messages.count(Instant::now())
    }

    /// Counts a refresh, unless it is one too many.
    pub(crate) fn refresh(&self) -> Result<(), String> {
        self.refreshes.count(Instant::now())
    }

    /// Counts a line in the activity log, unless it is one too many.
    pub(crate) fn activity(&self) -> Result<(), String> {
        self.activity.count(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_does_so_many_of_a_thing_in_a_time() {
        let (rate, start) = (Rates::default().messages, Instant::now());
        for _ in 0..30 {
            rate.count(start).unwrap();
        }
        let refusal = rate.count(start + rate.window / 2).unwrap_err();
        assert_eq!(refusal, "at most 30 messages a minute");
        // A refused one does not count.
        for _ in 0..30 {
            rate.count(start + rate.window).unwrap();
        }
    }
}
