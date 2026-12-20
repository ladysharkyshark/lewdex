//! Each user's preferences (#52), set from the account page.
//!
//! One small [`vaultfile::snapshot`] per user, `users/<user>/prefs`,
//! rewritten atomically on every change. A user with no file (or one that
//! is damaged or of an older version) has the defaults. Every file is read
//! at startup, so reading preferences never touches the disk.

use parking_lot::Mutex;
use std::{collections::HashMap, io};

use serde::{Deserialize, Serialize};
use statedir::StateDir;
use vaultfile::{Store, snapshot};

use super::{UserKey, user_dir, users_on_disk};

const FILE: &str = "prefs";
const STORE: Store = Store::new(*b"PVPREFS\0", 1);

/// What a user can set for themselves. Adding a field is a version bump of
/// [`STORE`]: the format is not self-describing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    /// Record what they watch (the history page, resume spots, and
    /// "watched" for For you).
    pub history: bool,
    /// Start a video where they left off. Needs `history`.
    pub resume: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            history: true,
            resume: true,
        }
    }
}

impl Prefs {
    /// Whether videos should start at their resume spot.
    pub fn resumes(self) -> bool {
        self.history && self.resume
    }
}

pub struct PrefStore {
    users: StateDir,
    /// Everyone who set anything; the rest have the defaults.
    known: Mutex<HashMap<UserKey, Prefs>>,
}

impl std::fmt::Debug for PrefStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefStore").finish_non_exhaustive()
    }
}

impl PrefStore {
    /// Reads every user's preferences from `users` (`STATE_DIR/users`). A
    /// file that can't be decoded is reported and means the defaults.
    /// Blocking.
    pub fn open(users: StateDir) -> io::Result<PrefStore> {
        let mut known = HashMap::new();
        for user in users_on_disk(&users)? {
            let Some(bytes) = user_dir(&users, &user)?.read(FILE)? else {
                continue;
            };
            match snapshot::decode(&STORE, &bytes) {
                Ok(prefs) => drop(known.insert(user, prefs)),
                Err(why) => {
                    tracing::warn!(%why, "a user's preferences file is damaged or old; using the defaults");
                }
            }
        }
        Ok(PrefStore {
            users,
            known: Mutex::new(known),
        })
    }

    /// `user`'s preferences.
    pub fn get(&self, user: &UserKey) -> Prefs {
        self.known.lock().get(user).copied().unwrap_or_default()
    }

    /// Saves `prefs` for `user`. The file is written before memory
    /// changes, so a failed write changes nothing. Blocking.
    pub fn set(&self, user: &UserKey, prefs: Prefs) -> io::Result<()> {
        let mut known = self.known.lock();
        user_dir(&self.users, user)?.write(FILE, &snapshot::encode(&STORE, &prefs)?)?;
        known.insert(user.clone(), prefs);
        Ok(())
    }

    /// Deletes `user`'s preferences. Blocking.
    pub fn forget(&self, user: &UserKey) -> io::Result<()> {
        let mut known = self.known.lock();
        known.remove(user);
        if self.users.path().join(user.as_str()).is_dir() {
            user_dir(&self.users, user)?.remove(FILE)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testutil::scratch, userdata::USERS};

    fn store(dir: &std::path::Path) -> PrefStore {
        let state = StateDir::open(dir.join("state")).unwrap();
        PrefStore::open(state.subdir(USERS).unwrap()).unwrap()
    }

    #[test]
    fn defaults_until_set_and_kept_across_restarts() {
        let dir = scratch();
        let a = UserKey::new("a").unwrap();
        let s = store(dir.path());
        assert_eq!(s.get(&a), Prefs::default());
        let off = Prefs {
            history: true,
            resume: false,
        };
        s.set(&a, off).unwrap();
        assert_eq!(s.get(&a), off);
        drop(s);
        let s = store(dir.path());
        assert_eq!(s.get(&a), off, "read back from disk");
        assert_eq!(
            s.get(&UserKey::new("b").unwrap()),
            Prefs::default(),
            "per user"
        );
    }

    #[test]
    fn resume_needs_history() {
        for (history, resume, resumes) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            assert_eq!(Prefs { history, resume }.resumes(), resumes);
        }
    }

    #[test]
    fn a_damaged_file_means_the_defaults_and_forget_removes_it() {
        let dir = scratch();
        let a = UserKey::new("a").unwrap();
        let off = Prefs {
            history: false,
            resume: false,
        };
        store(dir.path()).set(&a, off).unwrap();
        let file = dir.path().join("state").join(USERS).join("a").join(FILE);
        std::fs::write(&file, b"nonsense").unwrap();
        let s = store(dir.path());
        assert_eq!(s.get(&a), Prefs::default());
        s.set(&a, off).unwrap();
        s.forget(&a).unwrap();
        assert!(!file.exists());
        assert_eq!(s.get(&a), Prefs::default());
    }
}
