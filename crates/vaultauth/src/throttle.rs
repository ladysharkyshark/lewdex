//! Growing delays after failed logins, per account and client address and
//! per client address, in memory only, plus a loose hourly ceiling per
//! account. A delay always runs out, and a success clears the count of that
//! account from that address.
//!
//! Failures from one address never delay another address's attempts on the
//! same account: only the ceiling is shared, and a browser holding a known
//! device cookie for the account (see `routes`) is let past it.

use parking_lot::Mutex;

use crate::ClientKey;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Failures allowed before any delay.
pub const FREE: u32 = 3;
/// Longest delay.
pub const MAX_DELAY: Duration = Duration::from_secs(15 * 60);
/// A key with no failure for this long is forgotten.
const FORGET: Duration = Duration::from_secs(24 * 60 * 60);
/// Above this many keys, forgotten ones are swept on the next failure.
const SWEEP_AT: usize = 4096;
/// The ceiling's window.
pub const HOUR: Duration = Duration::from_secs(60 * 60);
/// `LOGIN_FAILURES_PER_HOUR` default.
pub const CEILING: u32 = 100;

/// IPv6 clients are counted per /64 (see [`ClientKey`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// One account (its lowercased name, known or not) from one client.
    AccountClient(String, ClientKey),
    /// One client, whatever the account.
    Client(ClientKey),
}

#[derive(Debug)]
struct Entry {
    failures: u32,
    last: Instant,
}

impl Entry {
    /// When the next attempt may be made.
    fn open_at(&self) -> Instant {
        self.last + delay(self.failures)
    }
}

/// The wait after `failures` failures in a row: none for the first
/// [`FREE`], then 1 s, doubling, up to [`MAX_DELAY`].
pub fn delay(failures: u32) -> Duration {
    match failures.checked_sub(FREE) {
        None | Some(0) => Duration::ZERO,
        Some(n) => Duration::from_secs(1u64 << (n - 1).min(20)).min(MAX_DELAY),
    }
}

/// An account's failures in the hour since `start`.
#[derive(Debug)]
struct Window {
    start: Instant,
    failures: u32,
}

#[derive(Debug)]
pub(crate) struct Throttle {
    keys: Mutex<HashMap<Key, Entry>>,
    windows: Mutex<HashMap<String, Window>>,
    /// Failures per account per hour before only known devices may try.
    ceiling: u32,
}

impl Throttle {
    pub(crate) fn new(ceiling: u32) -> Throttle {
        Throttle {
            keys: Mutex::default(),
            windows: Mutex::default(),
            ceiling,
        }
    }

    /// How long until `account` is under its ceiling again. The window is
    /// fixed from its first failure, so nothing sent meanwhile extends it.
    pub(crate) fn ceiling_wait(&self, account: &str, now: Instant) -> Duration {
        match self.windows.lock().get(account) {
            Some(w) if w.failures >= self.ceiling => {
                (w.start + HOUR).saturating_duration_since(now)
            }
            _ => Duration::ZERO,
        }
    }

    /// How long until an attempt for all of `keys` may be made.
    pub(crate) fn wait(&self, keys: &[Key], now: Instant) -> Duration {
        let map = self.keys.lock();
        keys.iter()
            .filter_map(|k| map.get(k))
            .map(|e| e.open_at().saturating_duration_since(now))
            .max()
            .unwrap_or_default()
    }

    /// Counts a failure for `account` from the client `keys` name.
    pub(crate) fn failed(&self, account: &str, keys: &[Key], now: Instant) {
        {
            let mut windows = self.windows.lock();
            if windows.len() >= SWEEP_AT {
                windows.retain(|_, w| now.saturating_duration_since(w.start) < HOUR);
            }
            let w = windows.entry(account.to_owned()).or_insert(Window {
                start: now,
                failures: 0,
            });
            if now.saturating_duration_since(w.start) >= HOUR {
                *w = Window {
                    start: now,
                    failures: 0,
                };
            }
            w.failures = w.failures.saturating_add(1);
        }
        let mut map = self.keys.lock();
        if map.len() >= SWEEP_AT {
            map.retain(|_, e| now.saturating_duration_since(e.last) < FORGET);
        }
        for k in keys {
            let e = map.entry(k.clone()).or_insert(Entry {
                failures: 0,
                last: now,
            });
            if now.saturating_duration_since(e.last) >= FORGET {
                e.failures = 0;
            }
            e.failures = e.failures.saturating_add(1);
            e.last = now;
        }
    }

    /// A success clears the account from that address (not the address:
    /// one good password shouldn't let an address keep guessing others; nor
    /// the ceiling, which bounds guesses at the account from anywhere).
    pub(crate) fn succeeded(&self, account_client: &Key) {
        self.keys.lock().remove(account_client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_and_are_capped() {
        assert_eq!(delay(0), Duration::ZERO);
        assert_eq!(delay(FREE), Duration::ZERO);
        assert_eq!(delay(FREE + 1), Duration::from_secs(1));
        assert_eq!(delay(FREE + 2), Duration::from_secs(2));
        assert_eq!(delay(FREE + 5), Duration::from_secs(16));
        assert_eq!(delay(FREE + 40), MAX_DELAY);
        assert_eq!(delay(u32::MAX), MAX_DELAY);
    }

    fn client(ip: &str) -> ClientKey {
        ClientKey::of(ip.parse().unwrap())
    }

    #[test]
    fn failures_delay_the_account_from_that_address_and_the_address() {
        let t = Throttle::new(CEILING);
        let now = Instant::now();
        let ip = client("10.0.0.1");
        let acct = Key::AccountClient("aya".into(), ip);
        let addr = Key::Client(ip);
        let keys = [acct.clone(), addr.clone()];
        for _ in 0..FREE {
            t.failed("aya", &keys, now);
        }
        assert_eq!(t.wait(&keys, now), Duration::ZERO);
        t.failed("aya", &keys, now);
        assert_eq!(
            t.wait(std::slice::from_ref(&acct), now),
            Duration::from_secs(1)
        );
        assert_eq!(
            t.wait(std::slice::from_ref(&addr), now),
            Duration::from_secs(1)
        );
        assert_eq!(t.wait(&keys, now + Duration::from_secs(1)), Duration::ZERO);
        // Another account from the same address waits too...
        let bea = Key::AccountClient("bea".into(), ip);
        assert_eq!(t.wait(&[bea, addr.clone()], now), Duration::from_secs(1));
        // ...but the same account from another address doesn't.
        let other = client("10.0.0.2");
        let elsewhere = [Key::AccountClient("aya".into(), other), Key::Client(other)];
        assert_eq!(t.wait(&elsewhere, now), Duration::ZERO);
        t.succeeded(&acct);
        assert_eq!(t.wait(&[acct], now), Duration::ZERO);
        assert_eq!(t.wait(&[addr], now), Duration::from_secs(1));
    }

    #[test]
    fn the_ceiling_is_per_account_and_its_window_never_grows() {
        let t = Throttle::new(5);
        let now = Instant::now();
        for i in 0..5u8 {
            assert_eq!(t.ceiling_wait("aya", now), Duration::ZERO);
            let ip = client(&format!("10.0.0.{i}"));
            t.failed("aya", &[Key::AccountClient("aya".into(), ip)], now);
        }
        assert_eq!(t.ceiling_wait("aya", now), HOUR);
        assert_eq!(t.ceiling_wait("bea", now), Duration::ZERO);
        // Failures that still get through (known devices) don't extend it.
        let later = now + Duration::from_secs(600);
        t.failed("aya", &[], later);
        assert_eq!(
            t.ceiling_wait("aya", later),
            HOUR - Duration::from_secs(600)
        );
        assert_eq!(t.ceiling_wait("aya", now + HOUR), Duration::ZERO);
        // A new window starts with the next failure.
        t.failed("aya", &[], now + HOUR);
        assert_eq!(t.ceiling_wait("aya", now + HOUR), Duration::ZERO);
    }

    #[test]
    fn old_failures_are_forgotten() {
        let t = Throttle::new(CEILING);
        let now = Instant::now();
        let k = Key::Client(client("10.0.0.1"));
        for _ in 0..10 {
            t.failed("a", std::slice::from_ref(&k), now);
        }
        let later = now + FORGET;
        t.failed("a", std::slice::from_ref(&k), later);
        assert_eq!(t.wait(&[k], later), Duration::ZERO, "counting restarted");
    }
}
