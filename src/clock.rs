//! The ledger's wall clock. Production code asks `clock::now()` (never `Utc::now()` or `SystemTime::now()` directly)
//! for every timestamp it records or compares, so a test can pin the instant a call happens at.
//!
//! Nothing outside the process can move this clock: there is no environment variable, configuration key, request field or
//! runtime switch. The only override is [`fixed`], a function a test calls in its own code; no server code path calls it,
//! so a running server always reads the real time. (It is compiled into every build and not behind a cargo feature
//! because the integration suites in tests/ link the ordinary library, and a feature only they enable would need a
//! dev-dependency of the crate on itself, which changes Cargo.lock.)
//!
//! The override is per thread, so tests running in parallel never see each other's clock. A `#[tokio::test]` runs on
//! the current-thread runtime by default, so everything the test awaits sees the fixed time; work moved to another
//! thread (a `multi_thread` runtime, `spawn_blocking`, an emcp-testkit server) sees the real time.
use chrono::{DateTime, Utc};

/// The current instant: the real time, unless a test fixed the calling thread's clock with [`fixed`].
pub fn now() -> DateTime<Utc> {
    test_clock::get().unwrap_or_else(Utc::now)
}

/// `now()` as whole seconds since the Unix epoch (0 for an instant before it).
pub fn unix_secs() -> u64 {
    u64::try_from(now().timestamp()).unwrap_or(0)
}

/// `now()` as RFC 3339 with milliseconds and a `Z` suffix ("2026-11-25T09:04:00.000Z"), the form the planner and the
/// collaboration tables record.
pub fn now_rfc3339_millis() -> String {
    now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub use test_clock::{FixedClock, fixed};

mod test_clock {
    use std::cell::Cell;

    use chrono::{DateTime, Utc};

    thread_local! {
        static FIXED: Cell<Option<DateTime<Utc>>> = const { Cell::new(None) };
    }

    pub(super) fn get() -> Option<DateTime<Utc>> {
        FIXED.with(Cell::get)
    }

    /// Fixes this thread's clock at `at` until the returned guard is dropped, which restores what was there before (the
    /// real time, or an outer guard's instant). For tests only: never call it from server code.
    pub fn fixed(at: DateTime<Utc>) -> FixedClock {
        let previous = FIXED.with(|c| c.replace(Some(at)));
        FixedClock { previous, _not_send: std::marker::PhantomData }
    }

    /// A fixed clock on the thread that made it (see [`fixed`]).
    #[must_use = "the clock returns to what it was when the guard is dropped"]
    pub struct FixedClock {
        previous: Option<DateTime<Utc>>,
        // The override lives on the creating thread, so the guard must be dropped there.
        _not_send: std::marker::PhantomData<*const ()>,
    }

    impl FixedClock {
        /// Moves the fixed instant to `at`.
        pub fn set(&self, at: DateTime<Utc>) {
            FIXED.with(|c| c.set(Some(at)));
        }

        /// Moves the fixed instant forward by `seconds`.
        pub fn advance_secs(&self, seconds: i64) {
            FIXED.with(|c| c.set(c.get().map(|t| t + chrono::Duration::seconds(seconds))));
        }
    }

    impl Drop for FixedClock {
        fn drop(&mut self) {
            FIXED.with(|c| c.set(self.previous));
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    #[test]
    fn real_time_unless_fixed_and_restored_on_drop() {
        let before = Utc::now();
        assert!(super::now() >= before);
        let at = Utc.with_ymd_and_hms(2026, 11, 25, 9, 4, 0).unwrap();
        {
            let clock = super::fixed(at);
            assert_eq!(super::now(), at);
            assert_eq!(super::now_rfc3339_millis(), "2026-11-25T09:04:00.000Z");
            assert_eq!(crate::db::now_iso8601(), "2026-11-25T09:04:00Z");
            clock.advance_secs(61);
            assert_eq!(crate::db::now_iso8601(), "2026-11-25T09:05:01Z");
            {
                let _inner = super::fixed(at);
                assert_eq!(super::now(), at);
            }
            assert_eq!(crate::db::now_iso8601(), "2026-11-25T09:05:01Z", "an inner guard restores the outer instant");
        }
        assert!(super::now() >= before, "the real time again once the guard is dropped");
    }

    #[test]
    fn another_thread_keeps_the_real_time() {
        let _clock = super::fixed(Utc.with_ymd_and_hms(2001, 1, 1, 0, 0, 0).unwrap());
        let elsewhere = std::thread::spawn(super::now).join().unwrap();
        assert!(elsewhere.timestamp() > 1_700_000_000, "{elsewhere}");
    }

    #[test]
    fn the_planner_and_collab_read_the_fixed_clock() {
        let at = Utc.with_ymd_and_hms(2026, 11, 25, 12, 0, 0).unwrap();
        let _clock = super::fixed(at);
        // 13 hours before the fixed instant: stale by the planner's 12h / 48h freshness bands, whatever the real time is.
        let (label, hours) = crate::planner::compute_freshness(Some("2026-11-24T23:00:00.000Z"));
        assert_eq!((label.as_str(), hours), ("stale", Some(13.0)));
    }
}
