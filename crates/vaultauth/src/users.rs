//! Accounts, stored in `STATE_DIR/auth/users.json`: an ID, a username, a
//! role, a password hash and a linked single sign-on subject. Nothing else
//! about a person is kept.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use statedir::StateDir;

use crate::{UserId, secret};

/// File name in `STATE_DIR/auth`.
pub const FILE: &str = "users.json";

/// What an account may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Edits metadata, manages tasks, accounts and sections.
    Admin,
    /// Browses, rates and keeps their own log.
    User,
}

/// One account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub id: UserId,
    pub username: String,
    pub role: Role,
    /// Argon2id PHC string; `None` until the person has used a setup link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    /// The single sign-on subject linked to this account (#46).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_sub: Option<String>,
    /// Random; every session carries it, so changing it ends them all
    /// (password change, "log out everywhere", removal).
    session_key: String,
}

impl Account {
    /// What every session of this account carries.
    pub(crate) fn session_key(&self) -> &str {
        &self.session_key
    }

    pub fn is_admin(&self) -> bool {
        self.role == Role::Admin
    }
}

/// A one-time setup link: only the SHA-256 of its secret is stored.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SetupLink {
    digest: String,
    user: UserId,
    /// Seconds since the Unix epoch.
    expires: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    users: Vec<Account>,
    #[serde(default)]
    setup_links: Vec<SetupLink>,
}

/// Why a change to the accounts was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The username is taken (case-insensitively).
    Taken,
    /// Not 1 to 32 of `a-z 0-9 . _ -`.
    BadName,
    /// No such account.
    NoSuchUser,
    /// The last admin can't be removed or demoted.
    LastAdmin,
    /// The state file couldn't be written; nothing changed.
    Io(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Taken => "That username is taken.",
            Refused::BadName => {
                "Usernames are 1 to 32 characters: lowercase letters, digits, '.', '_' and '-'."
            }
            Refused::NoSuchUser => "There is no such account.",
            Refused::LastAdmin => "The last admin can't be removed or demoted.",
            Refused::Io(_) => "The change couldn't be saved.",
        })
    }
}

/// The account store. Cheap to clone. Reads are in memory; every change is
/// written to disk before it takes effect, and a failed write changes
/// nothing.
#[derive(Clone)]
pub struct Users {
    data: Arc<RwLock<Data>>,
    dir: StateDir,
    now: crate::config::Now,
}

impl std::fmt::Debug for Users {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Users")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// Lowercased, if it is a valid username.
pub fn valid_username(name: &str) -> Option<String> {
    let name = name.trim().to_ascii_lowercase();
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'));
    ok.then_some(name)
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Users {
    /// Loads `users.json` from `dir` (none yet: no accounts). A file that
    /// can't be parsed is an error: starting with no accounts would hand
    /// the first-admin link to whoever is local.
    pub fn open(dir: StateDir, now: crate::config::Now) -> std::io::Result<Users> {
        let data = match dir.read(FILE)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}/{FILE}: {e}", dir.path().display()),
                )
            })?,
            None => Data::default(),
        };
        Ok(Users {
            data: Arc::new(RwLock::new(data)),
            dir,
            now,
        })
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Data> {
        self.data.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies `change` to a copy, writes the copy, then makes it current.
    /// Blocking (it writes the file).
    fn change<T>(
        &self,
        change: impl FnOnce(&mut Data) -> Result<T, Refused>,
    ) -> Result<T, Refused> {
        let mut data = self.data.write().unwrap_or_else(|e| e.into_inner());
        let mut next = Data {
            users: data.users.clone(),
            setup_links: data.setup_links.clone(),
        };
        let now = unix((self.now)());
        next.setup_links.retain(|l| l.expires > now);
        let out = change(&mut next)?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|e| Refused::Io(e.to_string()))?;
        self.dir.write(FILE, &bytes).map_err(|e| {
            tracing::error!(error = %e, "cannot write the account store");
            Refused::Io(e.to_string())
        })?;
        *data = next;
        Ok(out)
    }

    /// No accounts at all: the first admin still has to be made.
    pub fn is_empty(&self) -> bool {
        self.read().users.is_empty()
    }

    /// Every account, admins first, then by username.
    pub fn list(&self) -> Vec<Account> {
        let mut all = self.read().users.clone();
        all.sort_by(|a, b| (!a.is_admin(), &a.username).cmp(&(!b.is_admin(), &b.username)));
        all
    }

    pub fn get(&self, id: &UserId) -> Option<Account> {
        self.read().users.iter().find(|a| a.id == *id).cloned()
    }

    /// Whether the account still exists.
    pub fn exists(&self, id: &UserId) -> bool {
        self.read().users.iter().any(|a| a.id == *id)
    }

    pub fn by_name(&self, username: &str) -> Option<Account> {
        let name = valid_username(username)?;
        self.read()
            .users
            .iter()
            .find(|a| a.username == name)
            .cloned()
    }

    /// Makes an account with no password and returns it with a setup link
    /// token for it.
    pub fn create(
        &self,
        username: &str,
        role: Role,
        ttl: Duration,
    ) -> Result<(UserId, String), Refused> {
        let name = valid_username(username).ok_or(Refused::BadName)?;
        let expires = unix((self.now)()) + ttl.as_secs();
        self.change(|d| {
            if d.users.iter().any(|a| a.username == name) {
                return Err(Refused::Taken);
            }
            let id = UserId::random();
            d.users.push(Account {
                id: id.clone(),
                username: name,
                role,
                password_hash: None,
                oidc_sub: None,
                session_key: secret::token(),
            });
            let token = secret::token();
            d.setup_links.push(SetupLink {
                digest: secret::digest(&token),
                user: id.clone(),
                expires,
            });
            Ok((id, token))
        })
    }

    /// The first admin, made through the local bootstrap link, with a
    /// password already chosen. Refused once any account exists.
    pub fn create_first_admin(
        &self,
        username: &str,
        password_hash: String,
    ) -> Result<UserId, Refused> {
        let name = valid_username(username).ok_or(Refused::BadName)?;
        self.change(|d| {
            if !d.users.is_empty() {
                return Err(Refused::Taken);
            }
            let id = UserId::random();
            d.users.push(Account {
                id: id.clone(),
                username: name,
                role: Role::Admin,
                password_hash: Some(password_hash),
                oidc_sub: None,
                session_key: secret::token(),
            });
            Ok(id)
        })
    }

    /// A new setup link for an existing account. Its password and sessions
    /// stay as they are until the link is used; older links for it stop
    /// working.
    pub fn reset(&self, id: &UserId, ttl: Duration) -> Result<String, Refused> {
        let expires = unix((self.now)()) + ttl.as_secs();
        self.change(|d| {
            if !d.users.iter().any(|a| a.id == *id) {
                return Err(Refused::NoSuchUser);
            }
            d.setup_links.retain(|l| l.user != *id);
            let token = secret::token();
            d.setup_links.push(SetupLink {
                digest: secret::digest(&token),
                user: id.clone(),
                expires,
            });
            Ok(token)
        })
    }

    /// The account a live setup link is for, without using it up.
    pub fn setup_link(&self, token: &str) -> Option<Account> {
        let digest = secret::digest(token);
        let now = unix((self.now)());
        let d = self.read();
        let link = d
            .setup_links
            .iter()
            .find(|l| l.digest == digest && l.expires > now)?;
        d.users.iter().find(|a| a.id == link.user).cloned()
    }

    /// Uses up a setup link: sets the password and ends every session of
    /// the account.
    pub fn redeem(&self, token: &str, password_hash: String) -> Result<Account, Refused> {
        let digest = secret::digest(token);
        let now = unix((self.now)());
        self.change(|d| {
            let i = d
                .setup_links
                .iter()
                .position(|l| l.digest == digest && l.expires > now)
                .ok_or(Refused::NoSuchUser)?;
            let link = d.setup_links.remove(i);
            let account = d
                .users
                .iter_mut()
                .find(|a| a.id == link.user)
                .ok_or(Refused::NoSuchUser)?;
            account.password_hash = Some(password_hash);
            account.session_key = secret::token();
            Ok(account.clone())
        })
    }

    /// Sets a new password and ends every other session (the caller logs
    /// the current one in again).
    pub fn set_password(&self, id: &UserId, password_hash: String) -> Result<Account, Refused> {
        self.change(|d| {
            let a = d
                .users
                .iter_mut()
                .find(|a| a.id == *id)
                .ok_or(Refused::NoSuchUser)?;
            a.password_hash = Some(password_hash);
            a.session_key = secret::token();
            Ok(a.clone())
        })
    }

    /// Ends every session of the account.
    pub fn end_sessions(&self, id: &UserId) -> Result<(), Refused> {
        self.change(|d| {
            let a = d
                .users
                .iter_mut()
                .find(|a| a.id == *id)
                .ok_or(Refused::NoSuchUser)?;
            a.session_key = secret::token();
            Ok(())
        })
    }

    pub fn set_role(&self, id: &UserId, role: Role) -> Result<(), Refused> {
        self.change(|d| {
            let admins = d.users.iter().filter(|a| a.is_admin()).count();
            let a = d
                .users
                .iter_mut()
                .find(|a| a.id == *id)
                .ok_or(Refused::NoSuchUser)?;
            if a.is_admin() && role != Role::Admin && admins == 1 {
                return Err(Refused::LastAdmin);
            }
            a.role = role;
            Ok(())
        })
    }

    pub fn remove(&self, id: &UserId) -> Result<(), Refused> {
        self.change(|d| {
            let admins = d.users.iter().filter(|a| a.is_admin()).count();
            let a = d
                .users
                .iter()
                .find(|a| a.id == *id)
                .ok_or(Refused::NoSuchUser)?;
            if a.is_admin() && admins == 1 {
                return Err(Refused::LastAdmin);
            }
            d.users.retain(|a| a.id != *id);
            d.setup_links.retain(|l| l.user != *id);
            Ok(())
        })
    }

    /// Accounts with an unused, unexpired setup link.
    pub fn pending_setup(&self) -> Vec<UserId> {
        let now = unix((self.now)());
        self.read()
            .setup_links
            .iter()
            .filter(|l| l.expires > now)
            .map(|l| l.user.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Usernames by ID, for display.
    pub fn names(&self) -> BTreeMap<UserId, String> {
        self.read()
            .users
            .iter()
            .map(|a| (a.id.clone(), a.username.clone()))
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A clock tests can move.
    pub(crate) fn clock() -> (crate::config::Now, Arc<Mutex<SystemTime>>) {
        let t = Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_800_000_000)));
        let read = Arc::clone(&t);
        (Arc::new(move || *read.lock().unwrap()), t)
    }

    fn users() -> (tempfile::TempDir, Users, Arc<Mutex<SystemTime>>) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, t) = clock();
        (tmp, Users::open(dir, now).unwrap(), t)
    }

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn usernames() {
        assert_eq!(valid_username(" Aya "), Some("aya".into()));
        assert_eq!(valid_username("a.b_c-9"), Some("a.b_c-9".into()));
        for bad in ["", "a b", "ä", &"a".repeat(33), "a/b", "<x>"] {
            assert_eq!(valid_username(bad), None, "{bad}");
        }
    }

    #[test]
    fn accounts_survive_a_reload_and_hold_no_secrets_in_clear() {
        let (tmp, u, _) = users();
        let (id, token) = u.create("Aya", Role::Admin, HOUR).unwrap();
        assert_eq!(
            u.create("aya", Role::User, HOUR).unwrap_err(),
            Refused::Taken
        );
        let stored = std::fs::read_to_string(tmp.path().join(FILE)).unwrap();
        assert!(
            !stored.contains(&token),
            "only a digest of the link is stored"
        );
        assert!(stored.contains(&secret::digest(&token)));
        drop(u);
        let dir = StateDir::open(tmp.path()).unwrap();
        let u = Users::open(dir, clock().0).unwrap();
        assert_eq!(u.get(&id).unwrap().username, "aya");
        assert_eq!(u.by_name("AYA").unwrap().id, id);
        assert!(u.setup_link(&token).is_some());
    }

    #[test]
    fn a_setup_link_works_once_and_expires() {
        let (_tmp, u, t) = users();
        let (id, token) = u.create("bea", Role::User, HOUR).unwrap();
        let key = u.get(&id).unwrap().session_key;
        assert_eq!(u.setup_link(&token).unwrap().id, id);
        let a = u.redeem(&token, "hash".into()).unwrap();
        assert_eq!(a.password_hash.as_deref(), Some("hash"));
        assert_ne!(a.session_key, key, "sessions end");
        assert!(u.setup_link(&token).is_none());
        assert!(u.redeem(&token, "again".into()).is_err());

        let late = u.reset(&id, HOUR).unwrap();
        *t.lock().unwrap() += HOUR * 2;
        assert!(u.setup_link(&late).is_none());
        assert!(u.redeem(&late, "x".into()).is_err());
        assert_eq!(u.get(&id).unwrap().password_hash.as_deref(), Some("hash"));
    }

    #[test]
    fn a_reset_replaces_older_links() {
        let (_tmp, u, _) = users();
        let (id, first) = u.create("cy", Role::User, HOUR).unwrap();
        let second = u.reset(&id, HOUR).unwrap();
        assert!(u.setup_link(&first).is_none());
        assert!(u.setup_link(&second).is_some());
        assert_eq!(u.pending_setup(), vec![id]);
    }

    #[test]
    fn the_last_admin_stays() {
        let (_tmp, u, _) = users();
        let (a, _) = u.create("a", Role::Admin, HOUR).unwrap();
        let (b, _) = u.create("b", Role::User, HOUR).unwrap();
        assert_eq!(u.set_role(&a, Role::User), Err(Refused::LastAdmin));
        assert_eq!(u.remove(&a), Err(Refused::LastAdmin));
        u.set_role(&b, Role::Admin).unwrap();
        u.set_role(&a, Role::User).unwrap();
        u.remove(&a).unwrap();
        assert!(!u.exists(&a));
        assert_eq!(u.remove(&a), Err(Refused::NoSuchUser));
        assert_eq!(u.list().len(), 1);
    }

    #[test]
    fn the_first_admin_only_while_there_are_no_accounts() {
        let (_tmp, u, _) = users();
        assert!(u.is_empty());
        let id = u.create_first_admin("root", "h".into()).unwrap();
        assert!(u.get(&id).unwrap().is_admin());
        assert_eq!(
            u.create_first_admin("other", "h".into()).unwrap_err(),
            Refused::Taken
        );
    }

    #[test]
    fn a_corrupt_store_is_an_error_not_an_empty_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        dir.write(FILE, b"{not json").unwrap();
        assert!(Users::open(dir, clock().0).is_err());
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, u, _) = users();
        let (id, _) = u.create("a", Role::Admin, HOUR).unwrap();
        // Root ignores permissions; the test can't be made to fail there.
        if is_root() {
            return;
        }
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = u.create("b", Role::User, HOUR);
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(Refused::Io(_))), "{result:?}");
        assert_eq!(u.list().len(), 1);
        assert!(u.exists(&id));
    }

    fn is_root() -> bool {
        std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0)
    }
}
