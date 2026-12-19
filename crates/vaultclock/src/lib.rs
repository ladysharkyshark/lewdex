//! The wall clock behind a trait, so timestamps (date added, when a pass
//! expires, when a background task finished) are deterministic in tests,
//! and the one place times are turned into Unix seconds or nanoseconds.
//!
//! Shared by the app and vaultauth, which can't depend on the app.

#![forbid(unsafe_code)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

/// Where the current time comes from.
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
}

/// The real clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// A clock that only moves when told to, for tests.
#[derive(Debug)]
pub struct ManualClock(Mutex<SystemTime>);

impl ManualClock {
    /// A clock showing `secs` seconds after the Unix epoch.
    pub fn at_secs(secs: u64) -> Self {
        Self(Mutex::new(from_unix_secs(secs)))
    }

    pub fn advance(&self, by: Duration) {
        *self.0.lock() += by;
    }

    pub fn set(&self, to: SystemTime) {
        *self.0.lock() = to;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        *self.0.lock()
    }
}

/// Whole seconds since the Unix epoch; 0 before it.
pub fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whole milliseconds since the Unix epoch; 0 before it.
pub fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Signed nanoseconds since the Unix epoch (negative before it), as file
/// stamps count them. Saturates outside about 1678 to 2262.
pub fn unix_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

/// The time `secs` seconds after the Unix epoch.
pub fn from_unix_secs(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// The inverse of [`unix_ns`].
pub fn from_unix_ns(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        UNIX_EPOCH + d
    } else {
        UNIX_EPOCH - d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanoseconds_round_trip_on_both_sides_of_the_epoch() {
        for ns in [0, 1, -1, 1_700_000_000_123_456_789, -86_400_000_000_000] {
            assert_eq!(unix_ns(from_unix_ns(ns)), ns);
        }
    }

    #[test]
    fn seconds_and_milliseconds_floor_and_stop_at_the_epoch() {
        let t = UNIX_EPOCH + Duration::from_millis(1_500);
        assert_eq!(unix_secs(t), 1);
        assert_eq!(unix_ms(t), 1_500);
        assert_eq!(unix_secs(UNIX_EPOCH - Duration::from_secs(5)), 0);
        assert_eq!(unix_ms(UNIX_EPOCH - Duration::from_secs(5)), 0);
        assert_eq!(unix_secs(from_unix_secs(42)), 42);
    }

    #[test]
    fn a_manual_clock_moves_only_when_told() {
        let c = ManualClock::at_secs(10);
        assert_eq!(unix_secs(c.now()), 10);
        c.advance(Duration::from_secs(5));
        assert_eq!(unix_secs(c.now()), 15);
        c.set(from_unix_secs(3));
        assert_eq!(unix_secs(c.now()), 3);
    }
}
