//! What each user keeps for themselves: likes and dislikes (#48), the
//! orgasm log (#49), watch history and preferences (#52). Both are keyed by content ([`MediaId`](crate::mediaid::MediaId)), never by path,
//! so they stay with a video or photo through renames, moves and tag edits.
//!
//! Everything lives under `STATE_DIR/users/<user>/`, one directory per
//! account, so deleting an account is deleting its directory
//! ([`forget_user`]). Files use small checksummed binary formats (#37).
//!
//! Nothing here logs what a user rated or logged, or for which file: the
//! log is private to its owner, and a rating is only ever shown as a total.

pub mod history;
pub mod http;
pub mod orgasms;
pub mod prefs;
pub mod ratings;

use parking_lot::Mutex;
use std::{collections::HashMap, fmt, fs, io, time::SystemTime};

use statedir::StateDir;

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

/// A counter per user, bumped on every change to what they keep, so that
/// things derived from it (their For you list) know when to rebuild.
#[derive(Default)]
struct Revisions(Mutex<HashMap<UserKey, u64>>);

impl Revisions {
    fn bump(&self, user: &UserKey) {
        let mut m = self.0.lock();
        let r = m.entry(user.clone()).or_default();
        *r = r.wrapping_add(1);
    }

    fn of(&self, user: &UserKey) -> u64 {
        let m = self.0.lock();
        m.get(user).copied().unwrap_or(0)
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
/// totals), their orgasm log, their watch history and their preferences.
/// For account deletion. Blocking.
pub fn forget_user(data: &http::UserData, user: &UserKey) -> io::Result<()> {
    data.ratings.forget(user)?;
    data.log.forget(user)?;
    data.history.forget(user)?;
    data.prefs.forget(user)?;
    let dir = data.ratings.users().path().join(user.as_str());
    match fs::remove_dir(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        // Something else is in there; leave it rather than guess.
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(e) => Err(e),
    }
}

/// Deletes every user's like or dislike of `id` and their watch history
/// entry for it, for a file deleted for good (#214). Orgasm log entries
/// stay: the log shows the file as deleted. Blocking.
pub fn forget_media(data: &http::UserData, id: MediaId) -> io::Result<()> {
    for user in users_on_disk(data.ratings.users())? {
        data.ratings.vote(&user, id, None, SystemTime::UNIX_EPOCH)?;
        data.history.delete(&user, id)?;
    }
    Ok(())
}

/// Every store over `STATE_DIR/users`, with the default bounds, for tests.
#[cfg(test)]
pub fn open_for_test(state: &StateDir, min_votes: u32) -> http::UserData {
    let users = state.subdir(USERS).unwrap();
    http::UserData {
        ratings: ratings::Ratings::open(users.clone(), min_votes).unwrap(),
        log: orgasms::OrgasmLog::new(users.clone()),
        history: history::History::new(users.clone(), history::Bounds::default()),
        prefs: prefs::PrefStore::open(users).unwrap(),
    }
}

#[cfg(test)]
fn id(n: u8) -> MediaId {
    MediaId([n; 16])
}

#[cfg(test)]
use crate::clock::from_unix_secs as at;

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
        let data = open_for_test(&state, 1);
        let (a, b) = (UserKey::new("a").unwrap(), UserKey::new("b").unwrap());
        let r = &data.ratings;
        r.vote(&a, id(1), Some(ratings::Vote::Like), at(1)).unwrap();
        r.vote(&b, id(1), Some(ratings::Vote::Like), at(2)).unwrap();
        data.log.append(&a, id(1), at(3)).unwrap();
        let min = std::time::Duration::from_secs(60);
        data.history
            .report(&a, id(1), 10 * min, 20 * min, at(4))
            .unwrap();
        data.prefs
            .set(
                &a,
                prefs::Prefs {
                    history: false,
                    resume: false,
                },
            )
            .unwrap();
        forget_user(&data, &a).unwrap();
        assert!(!users.path().join("a").exists());
        assert!(users.path().join("b").exists());
        assert_eq!(r.totals(id(1), true).map(|t| t.likes), Some(1));
        assert_eq!(data.log.entries(&a).unwrap(), []);
        assert_eq!(data.history.entries(&a).unwrap(), []);
        assert_eq!(data.prefs.get(&a), prefs::Prefs::default());
        // Nothing to forget is fine too.
        forget_user(&data, &a).unwrap();
    }

    #[test]
    fn every_change_moves_the_revision_and_shows_in_the_signals() {
        use crate::recommend::{Event, Signal};
        let dir = scratch();
        let state = StateDir::open(dir.path().join("state")).unwrap();
        let data = open_for_test(&state, 1);
        let (a, b) = (UserKey::new("a").unwrap(), UserKey::new("b").unwrap());
        let mut seen = vec![data.revision(&a)];
        let mut moved = |what: &str| {
            let r = data.revision(&a);
            assert!(!seen.contains(&r), "{what} kept the revision");
            seen.push(r);
        };
        data.ratings
            .vote(&a, id(1), Some(ratings::Vote::Like), at(1))
            .unwrap();
        moved("a like");
        data.ratings
            .vote(&a, id(2), Some(ratings::Vote::Dislike), at(2))
            .unwrap();
        moved("a dislike");
        data.log.append(&a, id(3), at(3)).unwrap();
        moved("a log entry");
        let mut got = data.signals(&a);
        got.sort_by_key(|e| e.at);
        assert_eq!(
            got,
            [
                Event {
                    id: id(1),
                    signal: Signal::Like,
                    at: at(1)
                },
                Event {
                    id: id(2),
                    signal: Signal::Dislike,
                    at: at(2)
                },
                Event {
                    id: id(3),
                    signal: Signal::Log,
                    at: at(3)
                },
            ]
        );
        assert!(data.signals(&b).is_empty(), "signals are per user");
        let b_before = data.revision(&b);
        data.log.delete(&a, id(3), at(3)).unwrap();
        moved("deleting an entry");
        data.ratings.vote(&a, id(1), None, at(4)).unwrap();
        moved("taking a vote back");
        data.log.clear(&a).unwrap();
        moved("clearing the log");
        data.ratings
            .vote(&a, id(5), Some(ratings::Vote::Like), at(5))
            .unwrap();
        moved("another like");
        forget_user(&data, &a).unwrap();
        moved("deleting the account");
        assert_eq!(data.revision(&b), b_before, "other users keep theirs");
    }
}
