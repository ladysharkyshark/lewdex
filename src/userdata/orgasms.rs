//! The orgasm log (#49): which video or photo, and when, per user.
//!
//! Private to its owner: not shown to other users or to admins, and never
//! written to the terminal or the logs (nothing here traces an entry, and
//! `Debug` prints none).
//!
//! One append-only [`vaultfile::log`] per user, `users/<user>/orgasms`, of
//! `(media ID, when in Unix ns)` frames. Adding an entry appends a frame and
//! `fsync`s; deleting entries rewrites the file atomically. Every frame
//! carries its own check, so a crash mid-append loses at most that entry and
//! never the ones before it. A damaged frame hides itself and every frame
//! after it, and the next append cuts them off.

use parking_lot::Mutex;
use std::{collections::HashMap, io, time::SystemTime};

use statedir::StateDir;
use vaultfile::{Store, log};

use crate::mediaid::MediaId;

use crate::clock::{from_unix_ns, unix_ns};

use super::{Revisions, UserKey, user_dir};

const FILE: &str = "orgasms";
const STORE: Store = Store::new(*b"PVOLOG\0\0", 2);
/// One frame: the media ID and when, in Unix ns.
type Record = (MediaId, i64);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: MediaId,
    pub at: SystemTime,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Tests only compare entries; nothing else should print one.
        f.write_str("Entry(..)")
    }
}

/// One video or photo in the user's private playlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logged {
    pub id: MediaId,
    pub count: u32,
    pub last: SystemTime,
}

pub struct OrgasmLog {
    users: StateDir,
    /// One writer at a time; reads may run alongside.
    writing: Mutex<()>,
    revisions: Revisions,
}

impl std::fmt::Debug for OrgasmLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrgasmLog").finish_non_exhaustive()
    }
}

impl OrgasmLog {
    /// `users` is `STATE_DIR/users`. Nothing is read until asked for.
    pub fn new(users: StateDir) -> OrgasmLog {
        OrgasmLog {
            users,
            writing: Mutex::new(()),
            revisions: Revisions::default(),
        }
    }

    /// Adds an entry. Blocking.
    pub fn append(&self, user: &UserKey, id: MediaId, at: SystemTime) -> io::Result<()> {
        let _one = self.lock();
        // Even a failed write may have changed the file.
        let done = self.append_locked(user, id, at);
        self.revisions.bump(user);
        done
    }

    /// Changes whenever `user`'s log does (through this value).
    pub fn revision(&self, user: &UserKey) -> u64 {
        self.revisions.of(user)
    }

    fn append_locked(&self, user: &UserKey, id: MediaId, at: SystemTime) -> io::Result<()> {
        let path = user_dir(&self.users, user)?.path().join(FILE);
        let record = (id, unix_ns(at));
        match log::open::<Record>(&path, &STORE, vaultfile::PRIVATE) {
            Ok(mut opened) => opened.appender.push(&record)?,
            Err(vaultfile::Error::Io(e)) => return Err(e),
            // Not a log of this version: start a new one.
            Err(_) => drop(log::rewrite(&path, &STORE, vaultfile::PRIVATE, [&record])?),
        }
        Ok(())
    }

    /// Every entry, oldest first. Blocking.
    pub fn entries(&self, user: &UserKey) -> io::Result<Vec<Entry>> {
        if !self.users.path().join(user.as_str()).is_dir() {
            return Ok(Vec::new());
        }
        self.read(&user_dir(&self.users, user)?)
    }

    /// Every video or photo logged, with how often and when last, most recent first.
    pub fn playlist(&self, user: &UserKey) -> io::Result<Vec<Logged>> {
        let mut by_id: HashMap<MediaId, Logged> = HashMap::new();
        for e in self.entries(user)? {
            let l = by_id.entry(e.id).or_insert(Logged {
                id: e.id,
                count: 0,
                last: e.at,
            });
            l.count = l.count.saturating_add(1);
            l.last = l.last.max(e.at);
        }
        let mut out: Vec<_> = by_id.into_values().collect();
        out.sort_by(|a, b| b.last.cmp(&a.last).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    /// Deletes the one entry for `id` at `at` (the first, if somehow there
    /// are two); says whether there was one. Blocking.
    pub fn delete(&self, user: &UserKey, id: MediaId, at: SystemTime) -> io::Result<bool> {
        let _one = self.lock();
        let mut entries = self.entries(user)?;
        let Some(i) = entries
            .iter()
            .position(|e| e.id == id && unix_ns(e.at) == unix_ns(at))
        else {
            return Ok(false);
        };
        entries.remove(i);
        let records: Vec<Record> = entries.iter().map(|e| (e.id, unix_ns(e.at))).collect();
        let written = user_dir(&self.users, user).and_then(|d| {
            log::rewrite(d.path().join(FILE), &STORE, vaultfile::PRIVATE, &records)?;
            Ok(())
        });
        self.revisions.bump(user);
        written.map(|()| true)
    }

    /// Deletes the whole log. Blocking.
    pub fn clear(&self, user: &UserKey) -> io::Result<()> {
        self.forget(user)
    }

    /// Deletes the log file (account deletion, or clearing it). Blocking.
    pub fn forget(&self, user: &UserKey) -> io::Result<()> {
        let _one = self.lock();
        self.revisions.bump(user);
        if self.users.path().join(user.as_str()).is_dir() {
            user_dir(&self.users, user)?.remove(FILE)?;
        }
        Ok(())
    }

    /// Every intact entry. A file that isn't a log of this version reads as
    /// empty. Nothing about the entries is logged: they are private.
    fn read(&self, dir: &StateDir) -> io::Result<Vec<Entry>> {
        let Some(bytes) = dir.read(FILE)? else {
            return Ok(Vec::new());
        };
        let records = match log::decode::<Record>(&STORE, &bytes) {
            Ok(decoded) => {
                if decoded.tail != log::Tail::Clean {
                    tracing::warn!(tail = ?decoded.tail, "an orgasm log has a damaged tail");
                }
                decoded.entries
            }
            Err(why) => {
                tracing::error!(%why, "an orgasm log is not in a known format; showing it as empty");
                Vec::new()
            }
        };
        Ok(records
            .into_iter()
            .map(|(id, at)| Entry {
                id,
                at: from_unix_ns(at),
            })
            .collect())
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.writing.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        testutil::scratch,
        userdata::{USERS, at, id},
    };

    fn key(s: &str) -> UserKey {
        UserKey::new(s).unwrap()
    }

    fn log(dir: &std::path::Path) -> OrgasmLog {
        let state = StateDir::open(dir.join("state")).unwrap();
        OrgasmLog::new(state.subdir(USERS).unwrap())
    }

    fn file(dir: &std::path::Path, user: &str) -> std::path::PathBuf {
        dir.join("state/users").join(user).join(FILE)
    }

    #[test]
    fn entries_append_and_are_private_per_user() {
        let dir = scratch();
        let l = log(dir.path());
        let a = key("a");
        assert_eq!(l.entries(&a).unwrap(), []);
        l.append(&a, id(1), at(10)).unwrap();
        l.append(&a, id(2), at(20)).unwrap();
        l.append(&a, id(1), at(30)).unwrap();
        l.append(&key("b"), id(1), at(40)).unwrap();
        assert_eq!(
            l.entries(&a).unwrap(),
            [
                Entry {
                    id: id(1),
                    at: at(10)
                },
                Entry {
                    id: id(2),
                    at: at(20)
                },
                Entry {
                    id: id(1),
                    at: at(30)
                },
            ]
        );
        assert_eq!(
            l.playlist(&a).unwrap(),
            [
                Logged {
                    id: id(1),
                    count: 2,
                    last: at(30)
                },
                Logged {
                    id: id(2),
                    count: 1,
                    last: at(20)
                },
            ]
        );
        let f = file(dir.path(), "a");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Survives a restart.
        drop(l);
        assert_eq!(log(dir.path()).entries(&a).unwrap().len(), 3);
    }

    #[test]
    fn single_entries_and_the_whole_log_can_be_deleted() {
        let dir = scratch();
        let l = log(dir.path());
        let a = key("a");
        for t in [1, 2, 3] {
            l.append(&a, id(1), at(t)).unwrap();
        }
        assert!(l.delete(&a, id(1), at(2)).unwrap());
        assert!(!l.delete(&a, id(1), at(2)).unwrap());
        assert!(!l.delete(&a, id(9), at(1)).unwrap());
        assert_eq!(
            l.entries(&a).unwrap(),
            [
                Entry {
                    id: id(1),
                    at: at(1)
                },
                Entry {
                    id: id(1),
                    at: at(3)
                }
            ]
        );
        l.append(&a, id(2), at(4)).unwrap(); // appends after a rewrite
        assert_eq!(l.entries(&a).unwrap().len(), 3);
        l.clear(&a).unwrap();
        assert_eq!(l.entries(&a).unwrap(), []);
        assert!(!file(dir.path(), "a").exists());
        l.clear(&key("never")).unwrap();
    }

    #[test]
    fn a_torn_append_loses_only_that_entry() {
        let dir = scratch();
        let l = log(dir.path());
        let a = key("a");
        l.append(&a, id(1), at(1)).unwrap();
        l.append(&a, id(2), at(2)).unwrap();
        let f = file(dir.path(), "a");
        let full = std::fs::read(&f).unwrap();
        // The second frame half written.
        std::fs::write(&f, &full[..full.len() - 10]).unwrap();
        assert_eq!(
            l.entries(&a).unwrap(),
            [Entry {
                id: id(1),
                at: at(1)
            }]
        );
        // The next append repairs the file.
        l.append(&a, id(3), at(3)).unwrap();
        assert_eq!(
            l.entries(&a).unwrap(),
            [
                Entry {
                    id: id(1),
                    at: at(1)
                },
                Entry {
                    id: id(3),
                    at: at(3)
                }
            ]
        );
        // A flipped bit in the last frame costs that frame.
        let mut bytes = std::fs::read(&f).unwrap();
        let last = bytes.len() - 3;
        bytes[last] ^= 1;
        std::fs::write(&f, &bytes).unwrap();
        assert_eq!(
            l.entries(&a).unwrap(),
            [Entry {
                id: id(1),
                at: at(1)
            }]
        );
    }

    #[test]
    fn an_older_version_is_ignored_and_replaced() {
        let dir = scratch();
        let l = log(dir.path());
        let a = key("a");
        l.append(&a, id(1), at(1)).unwrap();
        let older = log::encode(&Store::new(*b"PVOLOG\0\0", 1), [&(id(1), 1i64)]).unwrap();
        std::fs::write(file(dir.path(), "a"), older).unwrap();
        assert_eq!(l.entries(&a).unwrap(), []);
        l.append(&a, id(2), at(2)).unwrap();
        assert_eq!(
            l.entries(&a).unwrap(),
            [Entry {
                id: id(2),
                at: at(2)
            }]
        );
    }

    #[test]
    fn entries_never_print() {
        let e = Entry {
            id: id(7),
            at: at(5),
        };
        assert_eq!(format!("{e:?}"), "Entry(..)");
        assert!(!format!("{:?}", log(scratch().path())).contains("07"));
    }
}
