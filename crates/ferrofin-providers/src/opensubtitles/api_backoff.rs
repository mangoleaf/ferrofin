//! The OpenSubtitles plugin's `ApiBackoff` (`OpenSubtitlesHandler/ApiBackoff.cs`,
//! jellyfin-plugin-opensubtitles `de36d5c`): how long every OpenSubtitles
//! request waits after a `429 Too Many Requests`, and whether the API refused
//! this version with a `426 Upgrade Required`. One per provider, so it lives
//! as long as the server's wiring, as the plugin's singleton does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// The longest wait a 429 sets (`_maxBackoff`).
const MAX_BACKOFF: Duration = Duration::from_mins(15);

/// A `Retry-After` header (`RetryConditionHeaderValue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryAfter {
    /// Seconds to wait (`Delta`).
    Delta(Duration),
    /// When to send again (`Date`).
    Date(chrono::DateTime<chrono::Utc>),
}

impl RetryAfter {
    /// The `Retry-After` of `headers`: whole seconds or an HTTP date, else
    /// `None`, as .NET drops a value it cannot parse.
    pub(super) fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        let value = headers
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim();
        if let Ok(seconds) = value.parse::<u64>() {
            return Some(Self::Delta(Duration::from_secs(seconds)));
        }
        chrono::DateTime::parse_from_rfc2822(value)
            .ok()
            .map(|date| Self::Date(date.with_timezone(&chrono::Utc)))
    }
}

/// `GetDelay`: the wait after a 429, the `consecutive`-th in a row. It is
/// `Retry-After` (seconds, or its date less `now`), else `ratelimit-reset`
/// (seconds, fractions allowed), else, when neither gives a wait, 1, 2, 4 …
/// seconds by `consecutive`; at most 15 minutes.
pub(super) fn delay(
    retry_after: Option<RetryAfter>,
    rate_limit_reset: Option<&str>,
    consecutive: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> Duration {
    let hint = match retry_after {
        Some(RetryAfter::Delta(delta)) => Some(delta),
        // A date passed is no wait, and leaves `ratelimit-reset` unread, as
        // the negative `TimeSpan` upstream gets does.
        Some(RetryAfter::Date(date)) => Some((date - now).to_std().unwrap_or_default()),
        None => rate_limit_reset.and_then(reset_seconds),
    };
    hint.filter(|hint| !hint.is_zero())
        .unwrap_or_else(|| Duration::from_secs(1 << consecutive.saturating_sub(1).min(20)))
        .min(MAX_BACKOFF)
}

/// `ratelimit-reset` as `double.TryParse` reads it: zero for a value that is
/// not positive (NaN included), the cap for one past `Duration`'s range.
fn reset_seconds(text: &str) -> Option<Duration> {
    let seconds: f64 = text.trim().parse().ok()?;
    Some(if seconds > 0.0 {
        Duration::try_from_secs_f64(seconds).unwrap_or(MAX_BACKOFF)
    } else {
        Duration::ZERO
    })
}

/// The shared backoff: when requests may be sent again, how many 429s came
/// in a row, and the `426` latch.
#[derive(Debug, Default)]
pub(super) struct ApiBackoff {
    state: Mutex<State>,
    upgrade_required: AtomicBool,
}

#[derive(Debug, Default)]
struct State {
    /// No request is sent before this (`_blockedUntil`).
    blocked_until: Option<Instant>,
    /// 429s in a row (`_consecutiveRateLimits`).
    consecutive_rate_limits: u32,
}

impl ApiBackoff {
    /// Whether the API refused this version (`UpgradeRequired`).
    pub(super) fn upgrade_required(&self) -> bool {
        self.upgrade_required.load(Ordering::SeqCst)
    }

    /// The wait before the next request may be sent (`GetRemaining`); zero
    /// once it may.
    pub(super) fn remaining(&self, now: Instant) -> Duration {
        self.state()
            .blocked_until
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    /// `OnRateLimited`: a 429, which moves the block later (never earlier) by
    /// its [`delay`]; the wait left from `now`.
    pub(super) fn on_rate_limited(
        &self,
        retry_after: Option<RetryAfter>,
        rate_limit_reset: Option<&str>,
        now: Instant,
    ) -> Duration {
        let mut state = self.state();
        state.consecutive_rate_limits = state.consecutive_rate_limits.saturating_add(1);
        let delay = delay(
            retry_after,
            rate_limit_reset,
            state.consecutive_rate_limits,
            chrono::Utc::now(),
        );
        let until = state
            .blocked_until
            .map_or(now + delay, |blocked| blocked.max(now + delay));
        state.blocked_until = Some(until);
        until.saturating_duration_since(now)
    }

    /// `OnSuccess`: a reply that was no 429 starts the doubling over; the
    /// block already set stays.
    pub(super) fn on_success(&self) {
        self.state().consecutive_rate_limits = 0;
    }

    /// `OnUpgradeRequired`: sets the latch, and says whether it was the first.
    pub(super) fn on_upgrade_required(&self) -> bool {
        !self.upgrade_required.swap(true, Ordering::SeqCst)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Upstream's `ApiBackoffTests`.
#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn retry_after_seconds_is_respected() {
        let retry_after = RetryAfter::Delta(Duration::from_secs(7));
        assert_eq!(
            delay(Some(retry_after), None, 1, now()),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn retry_after_date_is_respected() {
        let retry_after = RetryAfter::Date(now() + chrono::TimeDelta::seconds(30));
        assert_eq!(
            delay(Some(retry_after), None, 1, now()),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn rate_limit_reset_is_used_without_retry_after() {
        assert_eq!(delay(None, Some("3"), 1, now()), Duration::from_secs(3));
    }

    #[rstest::rstest]
    #[case(1, 1)]
    #[case(2, 2)]
    #[case(3, 4)]
    #[case(6, 32)]
    fn no_hint_backs_off_exponentially(#[case] consecutive: u32, #[case] expected_seconds: u64) {
        assert_eq!(
            delay(None, None, consecutive, now()),
            Duration::from_secs(expected_seconds)
        );
    }

    #[test]
    fn delay_is_capped() {
        assert_eq!(delay(None, None, 50, now()), Duration::from_mins(15));
        let day = RetryAfter::Delta(Duration::from_hours(24));
        assert_eq!(delay(Some(day), None, 1, now()), Duration::from_mins(15));
    }

    #[test]
    fn backoff_is_shared_and_reset_on_success() {
        let backoff = ApiBackoff::default();
        let now = Instant::now();
        assert_eq!(
            backoff.on_rate_limited(None, None, now),
            Duration::from_secs(1)
        );
        assert_eq!(
            backoff.on_rate_limited(None, None, now),
            Duration::from_secs(2)
        );
        assert_eq!(backoff.remaining(now), Duration::from_secs(2));

        backoff.on_success();
        // The backoff already in effect stays, but the doubling starts over (1 s, 2 s, …).
        assert_eq!(
            backoff.on_rate_limited(None, None, now),
            Duration::from_secs(2)
        );
        assert_eq!(
            backoff.on_rate_limited(None, None, now + Duration::from_secs(5)),
            Duration::from_secs(2)
        );
    }

    /// Ferrofin's: what each header gives when it gives no wait. A zero
    /// `Retry-After` or a past date falls back to the doubling without
    /// reading `ratelimit-reset`; a malformed one is no header at all.
    #[rstest::rstest]
    #[case(Some("0"), Some("9"), 1)]
    #[case(Some("Thu, 01 Jan 2026 11:59:00 GMT"), Some("9"), 1)]
    #[case(Some("Thu, 01 Jan 2026 12:00:20 GMT"), None, 20)]
    #[case(Some("soon"), Some("9"), 9)]
    #[case(None, Some("2.5e0"), 2)]
    #[case(None, Some("-3"), 1)]
    #[case(None, Some("NaN"), 1)]
    #[case(None, Some("inf"), 900)]
    fn headers_without_a_wait_back_off_exponentially(
        #[case] retry_after: Option<&'static str>,
        #[case] reset: Option<&str>,
        #[case] expected_seconds: u64,
    ) {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(value) = retry_after {
            headers.insert(
                reqwest::header::RETRY_AFTER,
                reqwest::header::HeaderValue::from_static(value),
            );
        }
        let delay = delay(RetryAfter::from_headers(&headers), reset, 1, now());
        assert_eq!(delay.as_secs(), expected_seconds);
    }
}
