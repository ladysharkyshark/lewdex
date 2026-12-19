//! What each user keeps for themselves: likes and dislikes (#48) and the
//! orgasm log (#49). Both are keyed by content ([`MediaId`]), never by path,
//! so they stay with a video or photo through renames, moves and tag edits.
//!
//! Everything lives under `STATE_DIR/users/<user>/`, one directory per
//! account, so deleting an account is deleting its directory
//! ([`forget_user`]). Files use small checksummed binary formats (#37).
//!
//! Nothing here logs what a user rated or logged, or for which file: the
//! log is private to its owner, and a rating is only ever shown as a total.

pub mod http;
pub mod orgasms;
pub mod ratings;

use std::{
    fmt, fs, io,
    time::{Duration, SystemTime},
};

use statedir::StateDir;

#[cfg(test)]
use crate::mediaid::MediaId;

/// Name of the directory under `STATE_DIR` that holds one directory per user.
pub const USERS: &str = "users";

/// A user, as a file-name-safe string: the opaque account ID, never the
/// username. 1 to 64 ASCII letters, digits, `-` or `_`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserKey(String);

impl UserKey {
    pub fn new(id: impl Into<String>) -> Option<UserKey> {
        let id = id.into();
        let ok = (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        ok.then_some(UserKey(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for UserKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UserKey({})", self.0)
    }
}

/// The directory of `user`, created if needed.
fn user_dir(users: &StateDir, user: &UserKey) -> io::Result<StateDir> {
    users.subdir(user.as_str())
}

/// Every user that has a directory.
fn users_on_disk(users: &StateDir) -> io::Result<Vec<UserKey>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(users.path())? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(key) = entry.file_name().to_str().and_then(UserKey::new)
        {
            out.push(key);
        }
    }
    out.sort();
    Ok(out)
}

/// Deletes everything `user` kept: their ratings (and their share of the
/// totals) and their orgasm log. For account deletion. Blocking.
pub fn forget_user(
    ratings: &ratings::Ratings,
    log: &orgasms::OrgasmLog,
    user: &UserKey,
) -> io::Result<()> {
    ratings.forget(user)?;
    log.forget(user)?;
    let dir = ratings.users().path().join(user.as_str());
    match fs::remove_dir(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        // Something else is in there; leave it rather than guess.
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(e) => Err(e),
    }
}

/// Nanoseconds since the Unix epoch (negative before it).
fn to_ns(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

fn from_ns(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        SystemTime::UNIX_EPOCH + d
    } else {
        SystemTime::UNIX_EPOCH - d
    }
}

#[cfg(test)]
fn id(n: u8) -> MediaId {
    MediaId([n; 16])
}

#[cfg(test)]
fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    #[test]
    fn user_keys_are_plain_names() {
        for good in ["1", "u_01H8-abc", &"a".repeat(64)] {
            assert!(UserKey::new(good).is_some(), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a b", "é", &"a".repeat(65), ".hidden"] {
            assert!(UserKey::new(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn forgetting_a_user_removes_their_directory_and_totals() {
        let dir = scratch();
        let state = StateDir::open(dir.path().join("state")).unwrap();
        let users = state.subdir(USERS).unwrap();
        let r = ratings::Ratings::open(users.clone(), 1).unwrap();
        let log = orgasms::OrgasmLog::new(users.clone());
        let (a, b) = (UserKey::new("a").unwrap(), UserKey::new("b").unwrap());
        r.vote(&a, id(1), Some(ratings::Vote::Like), at(1)).unwrap();
        r.vote(&b, id(1), Some(ratings::Vote::Like), at(2)).unwrap();
        log.append(&a, id(1), at(3)).unwrap();
        forget_user(&r, &log, &a).unwrap();
        assert!(!users.path().join("a").exists());
        assert!(users.path().join("b").exists());
        assert_eq!(r.totals(id(1), true).map(|t| t.likes), Some(1));
        assert_eq!(log.entries(&a).unwrap(), []);
        // Nothing to forget is fine too.
        forget_user(&r, &log, &a).unwrap();
    }

    #[test]
    fn times_round_trip() {
        for t in [
            at(0),
            at(1_700_000_000),
            SystemTime::UNIX_EPOCH - Duration::from_secs(5),
        ] {
            assert_eq!(from_ns(to_ns(t)), t);
        }
    }
}
