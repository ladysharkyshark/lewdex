//! Growing delays after failed logins, per account and per client address,
//! in memory only. There is no lockout: a delay always runs out, and a
//! success clears the account's count.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Account(String),
    Client(IpAddr),
}

impl Key {
    /// IPv6 clients are counted per /64: one host usually has a whole one.
    pub(crate) fn client(ip: IpAddr) -> Key {
        Key::Client(match ip.to_canonical() {
            IpAddr::V6(v6) => {
                let mut o = v6.octets();
                o[8..].fill(0);
                IpAddr::V6(o.into())
            }
            v4 => v4,
        })
    }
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

#[derive(Debug, Default)]
pub(crate) struct Throttle {
    keys: Mutex<HashMap<Key, Entry>>,
}

impl Throttle {
    /// How long until an attempt for all of `keys` may be made.
    pub(crate) fn wait(&self, keys: &[Key], now: Instant) -> Duration {
        let map = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        keys.iter()
            .filter_map(|k| map.get(k))
            .map(|e| e.open_at().saturating_duration_since(now))
            .max()
            .unwrap_or_default()
    }

    pub(crate) fn failed(&self, keys: &[Key], now: Instant) {
        let mut map = self.keys.lock().unwrap_or_else(|e| e.into_inner());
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

    /// A success clears the account (not the address: one good password
    /// shouldn't let an address keep guessing others).
    pub(crate) fn succeeded(&self, account: &Key) {
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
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

    #[test]
    fn failures_delay_the_account_and_the_address() {
        let t = Throttle::default();
        let now = Instant::now();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let (acct, client) = (Key::Account("aya".into()), Key::client(ip));
        for _ in 0..FREE {
            t.failed(&[acct.clone(), client.clone()], now);
        }
        assert_eq!(t.wait(std::slice::from_ref(&acct), now), Duration::ZERO);
        t.failed(&[acct.clone(), client.clone()], now);
        assert_eq!(
            t.wait(std::slice::from_ref(&acct), now),
            Duration::from_secs(1)
        );
        assert_eq!(
            t.wait(std::slice::from_ref(&client), now),
            Duration::from_secs(1)
        );
        assert_eq!(
            t.wait(std::slice::from_ref(&acct), now + Duration::from_secs(1)),
            Duration::ZERO
        );
        // Another account from the same address waits too.
        assert_eq!(
            t.wait(&[Key::Account("bea".into()), client.clone()], now),
            Duration::from_secs(1)
        );
        t.succeeded(&acct);
        assert_eq!(t.wait(&[acct], now), Duration::ZERO);
        assert_eq!(t.wait(&[client], now), Duration::from_secs(1));
    }

    #[test]
    fn ipv6_is_counted_per_64() {
        let a = Key::client("2001:db8:1:2:aaaa::1".parse().unwrap());
        let b = Key::client("2001:db8:1:2:bbbb::2".parse().unwrap());
        let c = Key::client("2001:db8:1:3::1".parse().unwrap());
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            Key::client("::ffff:10.0.0.1".parse().unwrap()),
            Key::client("10.0.0.1".parse().unwrap())
        );
    }

    #[test]
    fn old_failures_are_forgotten() {
        let t = Throttle::default();
        let now = Instant::now();
        let k = Key::Account("a".into());
        for _ in 0..10 {
            t.failed(std::slice::from_ref(&k), now);
        }
        let later = now + FORGET;
        t.failed(std::slice::from_ref(&k), later);
        assert_eq!(t.wait(&[k], later), Duration::ZERO, "counting restarted");
    }
}
