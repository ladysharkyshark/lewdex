//! Sessions, the same way guests have them: the session cookie holds a
//! random login token, minted at login, and [`Logins`] is the table of live
//! tokens. A request is logged in only while its token is in the table and
//! has been used within the session lifetime, so a session ends by dropping
//! its token, and all of an account's by dropping theirs. A cookie a
//! browser had before logging in never becomes a session: the token is
//! always new.

use parking_lot::Mutex;
use std::{
    collections::HashMap,
    fmt,
    time::{Duration, SystemTime},
};

use axum::{extract::FromRequestParts, http::request::Parts};

use crate::{UserId, secret, users::Account};

/// An account as seen through one session.
#[derive(Clone)]
pub struct SessionUser {
    pub account: Account,
    /// The session's login token: as good as the session itself.
    pub login: String,
}

impl fmt::Debug for SessionUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionUser")
            .field("user", &self.account.id)
            .finish_non_exhaustive()
    }
}

/// The logged-in session of a request, if any, as `identify` found it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Session(pub Option<SessionUser>);

impl Session {
    pub(crate) fn user(&self) -> Option<SessionUser> {
        self.0.clone()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Session, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Session>()
            .cloned()
            .unwrap_or_default())
    }
}

/// One session, as listed on the account page. No IP address is kept.
#[derive(Clone, Debug)]
pub struct Login {
    pub user: UserId,
    /// "Firefox on Linux", from the User-Agent at login.
    pub device: String,
    pub created: SystemTime,
    pub last_seen: SystemTime,
}

/// Live sessions by login ID.
#[derive(Debug, Default)]
pub struct Logins(Mutex<HashMap<String, Login>>);

/// `last_seen` is only rewritten when it is older than this, so every
/// request doesn't take the write path.
const TOUCH_EVERY: Duration = Duration::from_secs(60);

impl Logins {
    fn map(&self) -> parking_lot::MutexGuard<'_, HashMap<String, Login>> {
        self.0.lock()
    }

    /// Registers a new session and returns its login ID.
    pub(crate) fn start(&self, user: UserId, device: String, now: SystemTime) -> String {
        let id = secret::token();
        self.map().insert(
            id.clone(),
            Login {
                user,
                device,
                created: now,
                last_seen: now,
            },
        );
        id
    }

    /// The account whose live session `login` is, and whether its
    /// `last_seen` moved on (so the cookie's lifetime should too). A
    /// session idle for longer than `ttl` is ended instead.
    pub(crate) fn touch(
        &self,
        login: &str,
        now: SystemTime,
        ttl: Duration,
    ) -> Option<(UserId, bool)> {
        let mut map = self.map();
        let l = map.get_mut(login)?;
        let idle = now.duration_since(l.last_seen).unwrap_or_default();
        if idle > ttl {
            map.remove(login);
            return None;
        }
        let moved = idle >= TOUCH_EVERY;
        if moved {
            l.last_seen = now;
        }
        Some((l.user.clone(), moved))
    }

    /// Whether `login` is still a live session.
    pub(crate) fn contains(&self, login: &str) -> bool {
        self.map().contains_key(login)
    }

    /// Ends one session of `user`. False if it wasn't theirs or is gone.
    pub(crate) fn end(&self, login: &str, user: &UserId) -> bool {
        let mut map = self.map();
        if map.get(login).is_some_and(|l| l.user == *user) {
            map.remove(login);
            true
        } else {
            false
        }
    }

    /// Ends every session of `user`.
    pub(crate) fn end_all(&self, user: &UserId) {
        self.map().retain(|_, l| l.user != *user);
    }

    /// The sessions of `user`, most recently seen first, with their IDs.
    pub(crate) fn of(&self, user: &UserId) -> Vec<(String, Login)> {
        let mut out: Vec<_> = self
            .map()
            .iter()
            .filter(|(_, l)| l.user == *user)
            .map(|(id, l)| (id.clone(), l.clone()))
            .collect();
        out.sort_by_key(|(_, l)| std::cmp::Reverse(l.last_seen));
        out
    }

    /// Drops sessions idle for longer than `ttl`: their cookies have
    /// expired too.
    pub(crate) fn prune(&self, ttl: Duration, now: SystemTime) {
        self.map()
            .retain(|_, l| now.duration_since(l.last_seen).unwrap_or_default() <= ttl);
    }
}

/// A short, coarse device label from a User-Agent: browser and OS family,
/// nothing that identifies a machine.
pub fn device_label(user_agent: Option<&str>) -> String {
    let ua = user_agent.unwrap_or("");
    let browser = [
        ("Firefox/", "Firefox"),
        ("Edg/", "Edge"),
        ("OPR/", "Opera"),
        ("Chrome/", "Chrome"),
        ("Chromium/", "Chromium"),
        ("Safari/", "Safari"),
        ("curl/", "curl"),
    ]
    .iter()
    .find(|(needle, _)| ua.contains(needle))
    .map_or("Unknown browser", |(_, name)| name);
    let os = [
        ("Android", "Android"),
        ("iPhone", "iOS"),
        ("iPad", "iPadOS"),
        ("Windows", "Windows"),
        ("Mac OS X", "macOS"),
        ("CrOS", "ChromeOS"),
        ("Linux", "Linux"),
        ("BSD", "BSD"),
    ]
    .iter()
    .find(|(needle, _)| ua.contains(needle))
    .map(|(_, name)| *name);
    match os {
        Some(os) => format!("{browser} on {os}"),
        None => browser.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_labels_are_coarse() {
        let ff = "Mozilla/5.0 (X11; Linux x86_64; rv:146.0) Gecko/20100101 Firefox/146.0";
        assert_eq!(device_label(Some(ff)), "Firefox on Linux");
        let chrome_android = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0 Mobile Safari/537.36";
        assert_eq!(device_label(Some(chrome_android)), "Chrome on Android");
        let safari = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
        assert_eq!(device_label(Some(safari)), "Safari on iOS");
        assert_eq!(device_label(None), "Unknown browser");
    }

    #[test]
    fn logins_are_per_user() {
        let l = Logins::default();
        let t = vaultclock::from_unix_secs(1_000_000);
        let (a, b) = (UserId::random(), UserId::random());
        let a1 = l.start(a.clone(), "x".into(), t);
        let a2 = l.start(a.clone(), "y".into(), t);
        let b1 = l.start(b.clone(), "z".into(), t);
        let ttl = Duration::from_secs(3600);
        assert_eq!(l.touch(&a1, t, ttl), Some((a.clone(), false)));
        assert!(!l.end(&b1, &a), "nobody ends another account's session");
        assert!(l.end(&a1, &a));
        assert_eq!(l.touch(&a1, t, ttl), None);
        assert_eq!(l.of(&a).len(), 1);
        l.end_all(&a);
        assert_eq!(l.touch(&a2, t, ttl), None);
        assert_eq!(l.touch(&b1, t, ttl), Some((b.clone(), false)));
        assert_eq!(l.touch("made up", t, ttl), None);

        let later = t + Duration::from_secs(120);
        assert_eq!(l.touch(&b1, later, ttl), Some((b.clone(), true)));
        assert_eq!(l.of(&b)[0].1.last_seen, later);
        assert_eq!(
            l.touch(&b1, later + ttl + Duration::from_secs(1), ttl),
            None,
            "idle too long"
        );
        assert!(l.of(&b).is_empty());

        let c1 = l.start(b.clone(), "z".into(), t);
        l.prune(Duration::from_secs(60), t + Duration::from_secs(61));
        assert!(!l.contains(&c1));
    }
}
