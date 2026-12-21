//! Sessions, the same way guests have them: the session cookie holds a
//! random login token, minted at login, and [`Logins`] is the table of live
//! tokens. A request is logged in only while its token is in the table, has
//! been used within the idle lifetime (`SESSION_TTL`) and was minted within
//! the absolute one (`ABSOLUTE_SESSION_TTL`), so a session ends by dropping
//! its token, and all of an account's by dropping theirs. A cookie a
//! browser had before logging in never becomes a session: the token is
//! always new.
//!
//! The table is kept in `STATE_DIR/auth` by token hash (see [`Logins`]), so
//! a restart logs nobody out.

use parking_lot::{Mutex, MutexGuard};
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, SystemTime},
};

use axum::{extract::FromRequestParts, http::request::Parts};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use statedir::StateDir;
use vaultclock::{from_unix_secs, unix_secs};
use vaultfile::{
    Store,
    journal::{self, Journal},
    log,
};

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

/// What a session is known by in the table and on disk: the SHA-256 of
/// its login token, so a leaked file holds no working cookie.
pub(crate) type Key = [u8; 32];

pub(crate) fn key(login: &str) -> Key {
    Sha256::digest(login.as_bytes()).into()
}

/// File names in `STATE_DIR/auth`: a snapshot of the live sessions, and a
/// log of every change since.
const SNAPSHOT_FILE: &str = "sessions.bin";
const LOG_FILE: &str = "sessions.log";
const STORE: Store = Store::new(*b"PVSESS\0\0", 1);

/// One record of the sessions journal. Replaying one twice changes nothing.
#[derive(Debug, Serialize, Deserialize)]
enum Entry {
    /// A session began (in the log), or is live (in the snapshot).
    Live {
        key: Key,
        user: UserId,
        device: String,
        /// Unix seconds.
        created: u64,
        last_seen: u64,
    },
    /// A request came in on a session; Unix seconds.
    Seen {
        key: Key,
        at: u64,
    },
    Ended {
        key: Key,
    },
}

impl Entry {
    fn live(key: Key, l: &Login) -> Entry {
        Entry::Live {
            key,
            user: l.user.clone(),
            device: l.device.clone(),
            created: unix_secs(l.created),
            last_seen: unix_secs(l.last_seen),
        }
    }

    fn apply(self, map: &mut HashMap<Key, Login>) {
        match self {
            Entry::Live {
                key,
                user,
                device,
                created,
                last_seen,
            } => {
                let (created, last_seen) = (from_unix_secs(created), from_unix_secs(last_seen));
                map.insert(
                    key,
                    Login {
                        user,
                        device,
                        created,
                        last_seen,
                    },
                );
            }
            Entry::Seen { key, at } => {
                if let Some(l) = map.get_mut(&key) {
                    l.last_seen = l.last_seen.max(from_unix_secs(at));
                }
            }
            Entry::Ended { key } => drop(map.remove(&key)),
        }
    }
}

type Map = Arc<Mutex<HashMap<Key, Login>>>;

/// Live sessions, kept in memory and in `STATE_DIR/auth` so they survive a
/// restart.
///
/// Every change is made in memory at once and queued for a writer thread,
/// which appends it to `sessions.log` (one write and `fsync` for whatever
/// queued meanwhile), so no request waits on the disk. When the log has
/// outgrown the snapshot, or an append failed, the writer folds the table
/// into a new `sessions.bin` instead. [`Logins::open`] replays both files,
/// drops sessions that went idle for too long, and folds. Dropping a
/// `Logins` waits for the writer to finish what is queued.
pub struct Logins {
    map: Map,
    /// `SESSION_TTL`: the longest a session may go unused.
    idle: Duration,
    /// `ABSOLUTE_SESSION_TTL`: the longest a session lasts, however used.
    absolute: Duration,
    /// Queues changes for the writer. Sent while `map` is locked, so the
    /// log has them in the order they were made.
    queue: Option<mpsc::Sender<Entry>>,
    writer: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for Logins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logins")
            .field("live", &self.map.lock().len())
            .finish_non_exhaustive()
    }
}

/// `last_seen` is only rewritten when it is older than this, so every
/// request doesn't take the write path.
const TOUCH_EVERY: Duration = Duration::from_secs(60);

impl Logins {
    /// Loads the sessions kept in `dir` that are still live at `now` (see
    /// [`Logins::touch`]), and starts the writer. Files that can't be read
    /// (damaged, or from another version) are ignored with a warning: their
    /// sessions have to log in again. Blocking.
    pub(crate) fn open(
        dir: &StateDir,
        idle: Duration,
        absolute: Duration,
        now: SystemTime,
    ) -> io::Result<Logins> {
        let journal::Opened {
            mut journal,
            entries,
            logged,
            ignored,
            tail,
        } = journal::open::<Entry>(
            dir.path().join(SNAPSHOT_FILE),
            dir.path().join(LOG_FILE),
            &STORE,
            vaultfile::PRIVATE,
        )
        .map_err(io::Error::other)?;
        for (path, why) in ignored {
            tracing::warn!(path = %path.display(), %why, "ignoring stored sessions; those browsers must log in again");
        }
        if tail != log::Tail::Clean {
            tracing::warn!(?tail, "session log had a damaged tail; cut back");
        }
        let mut map = HashMap::new();
        entries.into_iter().for_each(|e| e.apply(&mut map));
        let before = map.len();
        map.retain(|_, l| live(l, idle, absolute, now));
        if logged > 0 || before != map.len() || journal.should_fold() {
            journal.fold(&snapshot(&map)).map_err(io::Error::other)?;
        }
        tracing::info!(sessions = map.len(), "sessions loaded");
        let map: Map = Arc::new(Mutex::new(map));
        let (queue, changes) = mpsc::channel();
        let writer = thread::Builder::new().name("sessions".into()).spawn({
            let map = Arc::clone(&map);
            move || write(journal, &changes, &map)
        })?;
        Ok(Logins {
            map,
            idle,
            absolute,
            queue: Some(queue),
            writer: Some(writer),
        })
    }

    /// The table, for a change that is then [`queue`](Self::queue)d while
    /// the guard is still held.
    fn map(&self) -> MutexGuard<'_, HashMap<Key, Login>> {
        self.map.lock()
    }

    fn queue(&self, entry: Entry) {
        if let Some(queue) = &self.queue {
            // The writer only stops once `queue` is dropped, in `drop`.
            let _ = queue.send(entry);
        }
    }

    /// Registers a new session and returns its login token.
    pub(crate) fn start(&self, user: UserId, device: String, now: SystemTime) -> String {
        let token = secret::token();
        let key = key(&token);
        let login = Login {
            user,
            device,
            created: now,
            last_seen: now,
        };
        let mut map = self.map();
        self.queue(Entry::live(key, &login));
        map.insert(key, login);
        token
    }

    /// The account whose live session `login` is, and, when its
    /// `last_seen` moved on, the cookie's new lifetime. A session idle for
    /// longer than the idle lifetime, or older than the absolute one, is
    /// ended instead.
    pub(crate) fn touch(&self, login: &str, now: SystemTime) -> Option<(UserId, Option<Duration>)> {
        let key = key(login);
        let mut map = self.map();
        let l = map.get_mut(&key)?;
        if !live(l, self.idle, self.absolute, now) {
            map.remove(&key);
            self.queue(Entry::Ended { key });
            return None;
        }
        let moved = now.duration_since(l.last_seen).unwrap_or_default() >= TOUCH_EVERY;
        if moved {
            l.last_seen = now;
            self.queue(Entry::Seen {
                key,
                at: unix_secs(now),
            });
        }
        let renew = moved.then(|| {
            let age = now.duration_since(l.created).unwrap_or_default();
            self.idle.min(self.absolute.saturating_sub(age))
        });
        Some((l.user.clone(), renew))
    }

    /// The cookie lifetime of a session starting now.
    pub(crate) fn first_max_age(&self) -> Duration {
        self.idle.min(self.absolute)
    }

    /// Whether `login` is still a live session.
    pub(crate) fn contains(&self, login: &str) -> bool {
        self.map().contains_key(&key(login))
    }

    /// Ends one session of `user`. False if it wasn't theirs or is gone.
    pub(crate) fn end(&self, key: &Key, user: &UserId) -> bool {
        let mut map = self.map();
        if map.get(key).is_some_and(|l| l.user == *user) {
            map.remove(key);
            self.queue(Entry::Ended { key: *key });
            true
        } else {
            false
        }
    }

    /// Ends every session of `user`.
    pub(crate) fn end_all(&self, user: &UserId) {
        self.end_where(|l| l.user == *user);
    }

    /// The sessions of `user`, most recently seen first, with their keys.
    pub(crate) fn of(&self, user: &UserId) -> Vec<(Key, Login)> {
        let mut out: Vec<_> = self
            .map()
            .iter()
            .filter(|(_, l)| l.user == *user)
            .map(|(key, l)| (*key, l.clone()))
            .collect();
        out.sort_by_key(|(_, l)| std::cmp::Reverse(l.last_seen));
        out
    }

    /// Ends sessions that are no longer live: their cookies have expired
    /// too.
    pub(crate) fn prune(&self, now: SystemTime) {
        self.end_where(|l| !live(l, self.idle, self.absolute, now));
    }

    fn end_where(&self, end: impl Fn(&Login) -> bool) {
        let mut map = self.map();
        map.retain(|key, l| {
            let ending = end(l);
            if ending {
                self.queue(Entry::Ended { key: *key });
            }
            !ending
        });
    }
}

impl Drop for Logins {
    fn drop(&mut self) {
        drop(self.queue.take());
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::error!("the session writer panicked");
        }
    }
}

/// Whether `l` was used within `idle` before `now` and started within
/// `absolute` before it.
fn live(l: &Login, idle: Duration, absolute: Duration, now: SystemTime) -> bool {
    now.duration_since(l.last_seen).unwrap_or_default() <= idle
        && now.duration_since(l.created).unwrap_or_default() <= absolute
}

fn snapshot(map: &HashMap<Key, Login>) -> Vec<Entry> {
    map.iter().map(|(key, l)| Entry::live(*key, l)).collect()
}

/// The writer thread: appends what is queued until the queue closes.
fn write(mut journal: Journal<Entry>, changes: &mpsc::Receiver<Entry>, map: &Map) {
    // Warn when writing starts failing, not on every failure after.
    let mut failing = false;
    while let Ok(first) = changes.recv() {
        let mut batch = vec![first];
        batch.extend(changes.try_iter());
        let appended = journal.append(&batch);
        if let Err(error) = &appended
            && !failing
        {
            tracing::warn!(%error, "cannot append to the session log; folding instead");
        }
        if appended.is_err() || journal.should_fold() {
            // The table already has every change queued so far, so the
            // snapshot does too; entries still queued are replayed on top,
            // which changes nothing.
            let all = snapshot(&map.lock());
            match journal.fold(&all) {
                Ok(_) => failing = false,
                Err(error) => {
                    if !failing {
                        tracing::error!(%error, "cannot write the sessions; changes are kept in memory only");
                    }
                    failing = true;
                }
            }
        }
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

    /// Long enough never to matter.
    const FOREVER: Duration = Duration::from_secs(1 << 32);

    fn open(dir: &tempfile::TempDir, ttl: Duration, now: SystemTime) -> Logins {
        Logins::open(&StateDir::open(dir.path()).unwrap(), ttl, FOREVER, now).unwrap()
    }

    #[test]
    fn logins_are_per_user() {
        let dir = tempfile::tempdir().unwrap();
        let t = vaultclock::from_unix_secs(1_000_000);
        let ttl = Duration::from_secs(3600);
        let l = open(&dir, ttl, t);
        let (a, b) = (UserId::random(), UserId::random());
        let a1 = l.start(a.clone(), "x".into(), t);
        let a2 = l.start(a.clone(), "y".into(), t);
        let b1 = l.start(b.clone(), "z".into(), t);
        assert_eq!(l.touch(&a1, t), Some((a.clone(), None)));
        assert!(
            !l.end(&key(&b1), &a),
            "nobody ends another account's session"
        );
        assert!(l.end(&key(&a1), &a));
        assert_eq!(l.touch(&a1, t), None);
        assert_eq!(l.of(&a).len(), 1);
        l.end_all(&a);
        assert_eq!(l.touch(&a2, t), None);
        assert_eq!(l.touch(&b1, t), Some((b.clone(), None)));
        assert_eq!(l.touch("made up", t), None);

        let later = t + Duration::from_secs(120);
        assert_eq!(
            l.touch(&b1, later),
            Some((b.clone(), Some(ttl))),
            "renewed for another idle lifetime"
        );
        assert_eq!(l.of(&b)[0].1.last_seen, later);
        assert_eq!(
            l.touch(&b1, later + ttl + Duration::from_secs(1)),
            None,
            "idle too long"
        );
        assert!(l.of(&b).is_empty());

        let c1 = l.start(b.clone(), "z".into(), t);
        l.prune(t + ttl + Duration::from_secs(1));
        assert!(!l.contains(&c1));
    }

    #[test]
    fn sessions_end_at_the_absolute_lifetime_however_used() {
        let dir = tempfile::tempdir().unwrap();
        let t = vaultclock::from_unix_secs(1_000_000);
        let (idle, absolute) = (Duration::from_secs(3600), Duration::from_secs(4 * 3600));
        let l = Logins::open(&StateDir::open(dir.path()).unwrap(), idle, absolute, t).unwrap();
        let a = UserId::random();
        let s = l.start(a.clone(), "x".into(), t);
        assert_eq!(l.first_max_age(), idle);
        let mut now = t;
        for _ in 0..4 {
            now += Duration::from_secs(3000);
            assert!(l.touch(&s, now).is_some(), "used, so not idle");
        }
        // Less than the idle lifetime left: the cookie may only last until
        // the absolute end.
        let left = absolute - now.duration_since(t).unwrap();
        now += Duration::from_secs(60);
        assert_eq!(
            l.touch(&s, now),
            Some((a, Some(left - Duration::from_secs(60))))
        );
        assert_eq!(l.touch(&s, t + absolute + Duration::from_secs(1)), None);
        assert!(!l.contains(&s));
        drop(l);
        // Nor does a restart bring it back.
        let s2 = {
            let l = Logins::open(&StateDir::open(dir.path()).unwrap(), idle, absolute, t).unwrap();
            l.start(UserId::random(), "y".into(), t)
        };
        let l = Logins::open(
            &StateDir::open(dir.path()).unwrap(),
            FOREVER,
            absolute,
            t + absolute + Duration::from_secs(1),
        )
        .unwrap();
        assert!(!l.contains(&s2));
    }

    #[test]
    fn sessions_and_their_ends_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let t = vaultclock::from_unix_secs(1_000_000);
        let ttl = Duration::from_secs(3600);
        let (a, b) = (UserId::random(), UserId::random());
        let l = open(&dir, ttl, t);
        let kept = l.start(a.clone(), "Firefox on Linux".into(), t);
        let ended = l.start(a.clone(), "x".into(), t);
        let b1 = l.start(b.clone(), "y".into(), t);
        let idle = l.start(b.clone(), "z".into(), t);
        assert!(l.end(&key(&ended), &a));
        l.end_all(&b);
        let b2 = l.start(b.clone(), "y".into(), t);
        let seen = t + Duration::from_secs(1800);
        assert_eq!(l.touch(&kept, seen), Some((a.clone(), Some(ttl))));
        assert_eq!(l.touch(&b2, seen), Some((b.clone(), Some(ttl))));
        drop(l);

        // Only hashes are stored, never a token. (No snapshot yet: the
        // first open had nothing to fold.)
        assert!(!dir.path().join(SNAPSHOT_FILE).exists());
        {
            let bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
            assert!(bytes.windows(16).any(|w| w == b"Firefox on Linux"));
            for token in [&kept, &ended, &b1, &idle, &b2] {
                assert!(!bytes.windows(token.len()).any(|w| w == token.as_bytes()));
            }
        }

        let l = open(&dir, ttl, seen);
        assert_eq!(l.touch(&kept, seen), Some((a.clone(), None)));
        let mine = l.of(&a);
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].1.device, "Firefox on Linux");
        assert_eq!((mine[0].1.created, mine[0].1.last_seen), (t, seen));
        for gone in [&ended, &b1, &idle] {
            assert!(!l.contains(gone));
        }
        assert!(l.contains(&b2));
        drop(l);

        // Opened after the lifetime: nothing is live, and nothing comes back.
        let late = seen + ttl + Duration::from_secs(1);
        drop(open(&dir, ttl, late));
        let l = open(&dir, FOREVER, late);
        assert!(!l.contains(&kept) && !l.contains(&b2));
    }

    #[test]
    fn unreadable_files_only_lose_the_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let t = vaultclock::from_unix_secs(1_000_000);
        let ttl = Duration::from_secs(3600);
        std::fs::write(dir.path().join(SNAPSHOT_FILE), b"not a snapshot").unwrap();
        std::fs::write(dir.path().join(LOG_FILE), b"not a log").unwrap();
        let l = open(&dir, ttl, t);
        let s = l.start(UserId::random(), "x".into(), t);
        drop(l);
        assert!(open(&dir, ttl, t).contains(&s));
    }
}
