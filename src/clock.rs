//! Time behind traits, so tests move it by hand: the wall clock and Unix
//! time conversions (from vaultclock, shared with vaultauth) and the
//! monotonic [`Ticker`] for rate limits and pacing.

pub use vaultclock::{
    Clock, SystemClock, from_unix_ns, from_unix_secs, unix_ms, unix_ns, unix_secs,
};

#[cfg(test)]
pub use vaultclock::ManualClock;

/// Monotonic time, as the time elapsed since some fixed start, for rate
/// limits and pacing. Behind a trait for the same reason as [`Clock`]: tests
/// move it by hand instead of sleeping.
pub trait Ticker: Send + Sync + std::fmt::Debug {
    fn elapsed(&self) -> std::time::Duration;
}

/// The real monotonic clock. It reads tokio's clock, so a test that pauses
/// tokio's time (`start_paused`) moves this one along with its timers.
#[derive(Clone, Copy, Debug)]
pub struct TokioTicker(tokio::time::Instant);

impl TokioTicker {
    pub fn new() -> Self {
        Self(tokio::time::Instant::now())
    }
}

impl Default for TokioTicker {
    fn default() -> Self {
        Self::new()
    }
}

impl Ticker for TokioTicker {
    fn elapsed(&self) -> std::time::Duration {
        self.0.elapsed()
    }
}

/// A monotonic clock that only moves when told to.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct ManualTicker(parking_lot::Mutex<std::time::Duration>);

#[cfg(test)]
impl ManualTicker {
    pub fn advance(&self, by: std::time::Duration) {
        *self.0.lock() += by;
    }
}

#[cfg(test)]
impl Ticker for ManualTicker {
    fn elapsed(&self) -> std::time::Duration {
        *self.0.lock()
    }
}

/// A [`Ticker`] as a `governor` clock, so its rate limiters run on the same
/// time as everything else (and on a [`ManualTicker`] in tests).
#[derive(Clone, Debug)]
pub struct GovernorClock(pub std::sync::Arc<dyn Ticker>);

impl governor::clock::Clock for GovernorClock {
    type Instant = std::time::Duration;

    fn now(&self) -> std::time::Duration {
        self.0.elapsed()
    }
}
