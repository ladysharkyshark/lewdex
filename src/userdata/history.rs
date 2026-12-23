//! Watch history and resume spots (#52): which videos a user played, when
//! last, whether they finished, and where to pick up.
//!
//! Private to its owner, like the orgasm log: not shown to other users or
//! admins, never traced, and `Debug` prints no entry.
//!
//! The player reports its position now and then ([`History::report`]); the
//! [`Bounds`] (Jellyfin's) decide what that means:
//!
//! - before `min_pct` of the video, nothing is recorded, and an earlier
//!   resume spot is dropped (the viewer started over);
//! - at or past `max_pct`, the video is *watched* and its resume spot
//!   cleared;
//! - in between, the position is the resume spot, unless the video is
//!   shorter than `min_secs`.
//!
//! "Watched" stays once set, until the entry is deleted.
//!
//! Each user's history is a [`vaultfile::journal`], `users/<user>/history`
//! plus `history.log`: a report appends one frame, and the two are folded
//! when the log outgrows the snapshot.

use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet},
    io,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use statedir::StateDir;
use vaultfile::{Store, journal};

use crate::{
    clock::{from_unix_ns, unix_ns},
    mediaid::MediaId,
    settings::{BadSetting, Vars},
};

use super::{Revisions, UserKey, user_dir};

const SNAPSHOT: &str = "history";
const LOG: &str = "history.log";
const STORE: Store = Store::new(*b"PVWATCH\0", 1);

/// When a position counts as started, and when as finished. Jellyfin's
/// defaults, read from `RESUME_MIN_PCT`, `RESUME_MAX_PCT` and
/// `RESUME_MIN_SECS`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    /// Below this share of the video (percent), nothing is recorded.
    pub min_pct: f64,
    /// At or past this share (percent), the video is watched.
    pub max_pct: f64,
    /// Videos shorter than this (seconds) get no resume spot.
    pub min_secs: f64,
}

impl Default for Bounds {
    fn default() -> Self {
        Bounds {
            min_pct: 5.0,
            max_pct: 90.0,
            min_secs: 300.0,
        }
    }
}

impl Bounds {
    pub fn from_vars(vars: &Vars<'_>) -> Result<Bounds, BadSetting> {
        let d = Bounds::default();
        let pct = |var, default| {
            vars.get(var, default, |v| match v.parse::<f64>() {
                Ok(n) if (0.0..=100.0).contains(&n) => Ok(n),
                _ => Err("expected a percentage from 0 to 100".to_owned()),
            })
        };
        let bounds = Bounds {
            min_pct: pct("RESUME_MIN_PCT", d.min_pct)?,
            max_pct: pct("RESUME_MAX_PCT", d.max_pct)?,
            min_secs: vars.get("RESUME_MIN_SECS", d.min_secs, |v| match v.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => Ok(n),
                _ => Err("expected a number of seconds of at least 0".to_owned()),
            })?,
        };
        if bounds.min_pct > bounds.max_pct {
            return Err(BadSetting {
                var: "RESUME_MIN_PCT",
                value: bounds.min_pct.to_string(),
                why: format!("is above RESUME_MAX_PCT ({})", bounds.max_pct),
            });
        }
        Ok(bounds)
    }
}

/// One video in a user's history.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Watch {
    pub id: MediaId,
    /// When it was last played.
    pub at: SystemTime,
    /// Where to resume, if anywhere.
    pub resume: Option<Duration>,
    /// Played to the end (past [`Bounds::max_pct`]) at least once.
    pub watched: bool,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Tests only compare entries; nothing else should print one.
        f.write_str("Watch(..)")
    }
}

/// One frame of the journal; replaying one twice changes nothing.
#[derive(Clone, Serialize, Deserialize)]
enum Change {
    /// The whole entry: ID, when in Unix ns, resume spot in ms (0 for
    /// none), watched.
    Put(MediaId, i64, u32, bool),
    Gone(MediaId),
}

impl Change {
    fn put(w: &Watch) -> Change {
        let ms = w
            .resume
            .map_or(0, |d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX));
        Change::Put(w.id, unix_ns(w.at), ms, w.watched)
    }
}

struct Loaded {
    journal: journal::Journal<Change>,
    entries: HashMap<MediaId, Watch>,
}

impl Loaded {
    fn write(&mut self, change: &Change) -> io::Result<()> {
        if self.journal.should_fold() {
            self.fold()
        } else {
            self.journal.append([change]).map(drop).map_err(Into::into)
        }
    }

    /// Writes every entry as the new snapshot and empties the log.
    fn fold(&mut self) -> io::Result<()> {
        let all: Vec<Change> = self.entries.values().map(Change::put).collect();
        self.journal.fold(&all).map(drop).map_err(Into::into)
    }
}

pub struct History {
    users: StateDir,
    bounds: Bounds,
    /// Each user's journal, opened on first use. One lock: writes are
    /// short appends, and there are few users.
    open: Mutex<HashMap<UserKey, Loaded>>,
    /// Bumped when what counts as watched changes, for For you.
    revisions: Revisions,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

/// What a report changed, for the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reported {
    /// Before the start bound: nothing new recorded.
    NotStarted,
    /// Recorded, with this resume spot.
    Resume(Option<Duration>),
    /// Recorded as watched.
    Watched,
}

impl History {
    /// `users` is `STATE_DIR/users`. Nothing is read until asked for.
    pub fn new(users: StateDir, bounds: Bounds) -> History {
        History {
            users,
            bounds,
            open: Mutex::default(),
            revisions: Revisions::default(),
        }
    }

    pub fn bounds(&self) -> Bounds {
        self.bounds
    }

    /// Changes whenever the set of videos `user` watched does.
    pub fn revision(&self, user: &UserKey) -> u64 {
        self.revisions.of(user)
    }

    /// Runs `f` on `user`'s journal, opening it if needed. Blocking.
    fn with<R>(
        &self,
        user: &UserKey,
        f: impl FnOnce(&mut Loaded) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut open = self.open.lock();
        if !open.contains_key(user) {
            let dir = user_dir(&self.users, user)?;
            let opened = journal::open::<Change>(
                dir.path().join(SNAPSHOT),
                dir.path().join(LOG),
                &STORE,
                vaultfile::PRIVATE,
            )?;
            if !opened.ignored.is_empty() {
                tracing::warn!(
                    files = opened.ignored.len(),
                    "a user's watch history was damaged or old; what it held is lost"
                );
            }
            let mut entries = HashMap::new();
            for change in opened.entries {
                match change {
                    Change::Put(id, at, ms, watched) => {
                        entries.insert(
                            id,
                            Watch {
                                id,
                                at: from_unix_ns(at),
                                resume: (ms > 0).then(|| Duration::from_millis(ms.into())),
                                watched,
                            },
                        );
                    }
                    Change::Gone(id) => {
                        entries.remove(&id);
                    }
                }
            }
            open.insert(
                user.clone(),
                Loaded {
                    journal: opened.journal,
                    entries,
                },
            );
        }
        f(open.get_mut(user).expect("opened above"))
    }

    /// Records that `user` is at `position` in the video `id`, which is
    /// `duration` long. Blocking.
    pub fn report(
        &self,
        user: &UserKey,
        id: MediaId,
        position: Duration,
        duration: Duration,
        now: SystemTime,
    ) -> io::Result<Reported> {
        if duration.is_zero() {
            return Ok(Reported::NotStarted);
        }
        let b = self.bounds;
        let position = position.min(duration);
        let pct = position.as_secs_f64() / duration.as_secs_f64() * 100.0;
        let mut newly_watched = false;
        let done = self.with(user, |h| {
            let old = h.entries.get(&id).copied();
            let started = pct >= b.min_pct;
            let finished = pct >= b.max_pct;
            let next = match old {
                None if !started => return Ok(Reported::NotStarted),
                // Started over: drop the resume spot, keep the rest.
                Some(o) if !started => {
                    if o.resume.is_none() {
                        return Ok(Reported::NotStarted);
                    }
                    Watch { resume: None, ..o }
                }
                _ => Watch {
                    id,
                    at: now,
                    resume: (!finished && duration.as_secs_f64() >= b.min_secs).then_some(position),
                    watched: finished || old.is_some_and(|o| o.watched),
                },
            };
            newly_watched = next.watched && !old.is_some_and(|o| o.watched);
            // Memory first: a failed write leaves the log poisoned, and the
            // next write folds what memory holds.
            h.entries.insert(id, next);
            h.write(&Change::put(&next))?;
            Ok(if !started {
                Reported::NotStarted
            } else if finished {
                Reported::Watched
            } else {
                Reported::Resume(next.resume)
            })
        });
        if newly_watched {
            self.revisions.bump(user);
        }
        done
    }

    /// Where `user` left off in `id`, if anywhere. Blocking.
    pub fn resume_at(&self, user: &UserKey, id: MediaId) -> io::Result<Option<Duration>> {
        if !self.has_dir(user) {
            return Ok(None);
        }
        self.with(user, |h| Ok(h.entries.get(&id).and_then(|w| w.resume)))
    }

    /// The videos `user` has watched to the end. Blocking.
    pub fn watched(&self, user: &UserKey) -> io::Result<HashSet<MediaId>> {
        if !self.has_dir(user) {
            return Ok(HashSet::new());
        }
        self.with(user, |h| {
            Ok(h.entries
                .values()
                .filter(|w| w.watched)
                .map(|w| w.id)
                .collect())
        })
    }

    /// Every entry, most recently played first. Blocking.
    pub fn entries(&self, user: &UserKey) -> io::Result<Vec<Watch>> {
        if !self.has_dir(user) {
            return Ok(Vec::new());
        }
        let mut out = self.with(user, |h| {
            Ok(h.entries.values().copied().collect::<Vec<_>>())
        })?;
        out.sort_by(|a, b| b.at.cmp(&a.at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    /// Deletes the entry for `id`; says whether there was one. Blocking.
    pub fn delete(&self, user: &UserKey, id: MediaId) -> io::Result<bool> {
        if !self.has_dir(user) {
            return Ok(false);
        }
        let had = self.with(user, |h| {
            let Some(old) = h.entries.remove(&id) else {
                return Ok(None);
            };
            h.write(&Change::Gone(id))?;
            Ok(Some(old))
        })?;
        if had.is_some_and(|w| w.watched) {
            self.revisions.bump(user);
        }
        Ok(had.is_some())
    }

    /// Deletes every entry. Blocking.
    pub fn clear(&self, user: &UserKey) -> io::Result<()> {
        if !self.has_dir(user) {
            return Ok(());
        }
        let done = self.with(user, |h| {
            h.entries.clear();
            h.fold()
        });
        self.revisions.bump(user);
        done
    }

    /// Deletes `user`'s history files, for account removal. Blocking.
    pub fn forget(&self, user: &UserKey) -> io::Result<()> {
        let mut open = self.open.lock();
        open.remove(user);
        self.revisions.bump(user);
        if self.has_dir(user) {
            let dir = user_dir(&self.users, user)?;
            dir.remove(SNAPSHOT)?;
            dir.remove(LOG)?;
        }
        Ok(())
    }

    fn has_dir(&self, user: &UserKey) -> bool {
        self.users.path().join(user.as_str()).is_dir()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        testutil::scratch,
        userdata::{USERS, at, id},
    };

    const MIN: Duration = Duration::from_secs(60);

    fn open(dir: &std::path::Path) -> History {
        let state = StateDir::open(dir.join("state")).unwrap();
        History::new(state.subdir(USERS).unwrap(), Bounds::default())
    }

    fn user(name: &str) -> UserKey {
        UserKey::new(name).unwrap()
    }

    #[test]
    fn jellyfin_bounds_decide_what_is_kept() {
        let dir = scratch();
        let h = open(dir.path());
        let a = user("a");
        let long = 20 * MIN;
        // 4% in: not started.
        let r = h.report(&a, id(1), long * 4 / 100, long, at(1)).unwrap();
        assert_eq!(r, Reported::NotStarted);
        assert!(h.entries(&a).unwrap().is_empty());
        // 50%: a resume spot.
        let r = h.report(&a, id(1), long / 2, long, at(2)).unwrap();
        assert_eq!(r, Reported::Resume(Some(long / 2)));
        assert_eq!(h.resume_at(&a, id(1)).unwrap(), Some(long / 2));
        // 90%: watched, no spot.
        let r = h.report(&a, id(1), long * 9 / 10, long, at(3)).unwrap();
        assert_eq!(r, Reported::Watched);
        assert_eq!(h.resume_at(&a, id(1)).unwrap(), None);
        // Watching again partway keeps "watched".
        h.report(&a, id(1), long / 3, long, at(4)).unwrap();
        let e = h.entries(&a).unwrap();
        assert_eq!(e.len(), 1);
        assert!(e[0].watched);
        assert_eq!(e[0].resume, Some(long / 3));
        assert_eq!(h.watched(&a).unwrap(), HashSet::from([id(1)]));
        assert_eq!(e[0].at, at(4));
        // Starting over (back under 5%) drops the spot, keeps the entry.
        h.report(&a, id(1), Duration::ZERO, long, at(5)).unwrap();
        let e = h.entries(&a).unwrap();
        assert_eq!((e[0].resume, e[0].watched), (None, true));
    }

    #[test]
    fn short_videos_get_history_but_no_resume_spot() {
        let dir = scratch();
        let h = open(dir.path());
        let a = user("a");
        let short = 4 * MIN;
        let r = h.report(&a, id(1), short / 2, short, at(1)).unwrap();
        assert_eq!(r, Reported::Resume(None));
        assert_eq!(h.entries(&a).unwrap().len(), 1);
        assert_eq!(h.resume_at(&a, id(1)).unwrap(), None);
    }

    #[test]
    fn positions_past_the_end_and_empty_videos() {
        let dir = scratch();
        let h = open(dir.path());
        let a = user("a");
        let r = h.report(&a, id(1), 99 * MIN, 10 * MIN, at(1)).unwrap();
        assert_eq!(r, Reported::Watched);
        let r = h.report(&a, id(2), MIN, Duration::ZERO, at(1)).unwrap();
        assert_eq!(r, Reported::NotStarted);
    }

    #[test]
    fn kept_across_restarts_newest_first_and_per_user() {
        let dir = scratch();
        let (a, b) = (user("a"), user("b"));
        {
            let h = open(dir.path());
            h.report(&a, id(1), 10 * MIN, 20 * MIN, at(1)).unwrap();
            h.report(&a, id(2), 19 * MIN, 20 * MIN, at(2)).unwrap();
            h.report(&a, id(3), 10 * MIN, 20 * MIN, at(3)).unwrap();
            assert!(h.delete(&a, id(3)).unwrap());
            assert!(!h.delete(&a, id(3)).unwrap());
        }
        let h = open(dir.path());
        let e = h.entries(&a).unwrap();
        assert_eq!(
            e.iter().map(|w| (w.id, w.watched)).collect::<Vec<_>>(),
            [(id(2), true), (id(1), false)]
        );
        assert_eq!(h.resume_at(&a, id(1)).unwrap(), Some(10 * MIN));
        assert!(h.entries(&b).unwrap().is_empty());
        assert!(
            !dir.path().join("state").join(USERS).join("b").exists(),
            "reading makes no directory"
        );
    }

    #[test]
    fn clear_and_forget() {
        let dir = scratch();
        let a = user("a");
        let h = open(dir.path());
        h.report(&a, id(1), 10 * MIN, 20 * MIN, at(1)).unwrap();
        h.clear(&a).unwrap();
        assert!(h.entries(&a).unwrap().is_empty());
        drop(h);
        let h = open(dir.path());
        assert!(h.entries(&a).unwrap().is_empty(), "cleared on disk too");
        h.report(&a, id(1), 10 * MIN, 20 * MIN, at(2)).unwrap();
        h.forget(&a).unwrap();
        let user_dir = dir.path().join("state").join(USERS).join("a");
        assert!(!user_dir.join(SNAPSHOT).exists());
        assert!(!user_dir.join(LOG).exists());
        assert!(h.entries(&a).unwrap().is_empty());
    }

    #[test]
    fn the_revision_moves_only_when_watched_changes() {
        let dir = scratch();
        let a = user("a");
        let h = open(dir.path());
        let r0 = h.revision(&a);
        h.report(&a, id(1), 10 * MIN, 20 * MIN, at(1)).unwrap();
        assert_eq!(h.revision(&a), r0, "a resume spot is not a signal");
        h.report(&a, id(1), 19 * MIN, 20 * MIN, at(2)).unwrap();
        let r1 = h.revision(&a);
        assert_ne!(r1, r0);
        h.report(&a, id(1), 19 * MIN, 20 * MIN, at(3)).unwrap();
        assert_eq!(h.revision(&a), r1, "already watched");
        h.delete(&a, id(1)).unwrap();
        assert_ne!(h.revision(&a), r1);
    }

    #[test]
    fn bounds_from_the_environment() {
        let vars = Vars::from_pairs(&[
            ("RESUME_MIN_PCT", "10"),
            ("RESUME_MAX_PCT", "95"),
            ("RESUME_MIN_SECS", "60"),
        ]);
        assert_eq!(
            Bounds::from_vars(&vars).unwrap(),
            Bounds {
                min_pct: 10.0,
                max_pct: 95.0,
                min_secs: 60.0
            }
        );
        assert_eq!(
            Bounds::from_vars(&Vars::from_pairs(&[])).unwrap(),
            Bounds::default()
        );
        for bad in [
            [("RESUME_MIN_PCT", "101")],
            [("RESUME_MAX_PCT", "-1")],
            [("RESUME_MIN_SECS", "nan")],
            [("RESUME_MIN_PCT", "95")],
        ] {
            assert!(
                Bounds::from_vars(&Vars::from_pairs(&bad)).is_err(),
                "{bad:?}"
            );
        }
    }
}
