//! Sessions: `tower-sessions` keeps the cookie and its data (in memory),
//! `axum-login` ties it to an account, and [`Logins`] is this crate's own
//! index of each account's sessions, because a session store can't be asked
//! for them.
//!
//! Every session holds a login ID besides the account. A request's session
//! counts only while its login ID is still in [`Logins`] and its account's
//! `session_key` is still the one it logged in with, so one session can be
//! ended by dropping its login ID, and all of an account's by changing its
//! key.

use std::{
    collections::HashMap,
    convert::Infallible,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use axum_login::{AuthUser, AuthnBackend};
use serde::{Deserialize, Serialize};

use crate::{UserId, config::Now, secret, users::Account, users::Users};

/// What a session stores through `axum-login`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionKey {
    pub user: UserId,
    pub login: String,
}

impl fmt::Display for SessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Logged by axum-login: the account only, never the login ID.
        write!(f, "{}", self.user)
    }
}

/// An account as seen through one session.
#[derive(Clone)]
pub struct SessionUser {
    pub account: Account,
    pub login: String,
}

impl fmt::Debug for SessionUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionUser")
            .field("user", &self.account.id)
            .finish_non_exhaustive()
    }
}

impl AuthUser for SessionUser {
    type Id = SessionKey;

    fn id(&self) -> SessionKey {
        SessionKey {
            user: self.account.id.clone(),
            login: self.login.clone(),
        }
    }

    fn session_auth_hash(&self) -> &[u8] {
        self.account.session_key().as_bytes()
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
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Login>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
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

    /// Whether `login` is a live session of `user`; marks it seen.
    fn touch(&self, login: &str, user: &UserId, now: SystemTime) -> bool {
        let mut map = self.map();
        match map.get_mut(login) {
            Some(l) if l.user == *user => {
                if now.duration_since(l.last_seen).unwrap_or_default() >= TOUCH_EVERY {
                    l.last_seen = now;
                }
                true
            }
            _ => false,
        }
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

/// The `axum-login` backend. Credentials are checked by the login handler
/// itself (it needs the throttle and the password policy first), so
/// [`AuthnBackend::authenticate`] can't be called.
#[derive(Clone)]
pub struct Backend {
    pub users: Users,
    pub logins: Arc<Logins>,
    pub now: Now,
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backend").finish_non_exhaustive()
    }
}

impl AuthnBackend for Backend {
    type User = SessionUser;
    type Credentials = Infallible;
    type Error = Infallible;

    async fn authenticate(&self, creds: Infallible) -> Result<Option<SessionUser>, Infallible> {
        match creds {}
    }

    async fn get_user(&self, key: &SessionKey) -> Result<Option<SessionUser>, Infallible> {
        if !self.logins.touch(&key.login, &key.user, (self.now)()) {
            return Ok(None);
        }
        Ok(self.users.get(&key.user).map(|account| SessionUser {
            account,
            login: key.login.clone(),
        }))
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
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let (a, b) = (UserId::random(), UserId::random());
        let a1 = l.start(a.clone(), "x".into(), t);
        let a2 = l.start(a.clone(), "y".into(), t);
        let b1 = l.start(b.clone(), "z".into(), t);
        assert!(l.touch(&a1, &a, t));
        assert!(!l.touch(&a1, &b, t), "a session belongs to one account");
        assert!(!l.end(&b1, &a), "nobody ends another account's session");
        assert!(l.end(&a1, &a));
        assert!(!l.touch(&a1, &a, t));
        assert_eq!(l.of(&a).len(), 1);
        l.end_all(&a);
        assert!(!l.touch(&a2, &a, t));
        assert!(l.touch(&b1, &b, t));

        let later = t + Duration::from_secs(120);
        assert!(l.touch(&b1, &b, later));
        assert_eq!(l.of(&b)[0].1.last_seen, later);
        l.prune(Duration::from_secs(60), later + Duration::from_secs(61));
        assert!(l.of(&b).is_empty());
    }
}
