//! Guest passes, stored in `STATE_DIR/auth/passes.json`: links an admin
//! hands out that let someone browse read-only without an account.
//!
//! A pass is an ID, a label, its creation and expiry times, and the SHA-256
//! of a 256-bit random secret. The link is `/pass/<id>/<secret>`. The secret
//! is shown once, when the pass is made, and never stored, so a leaked
//! `passes.json` can't be turned into working links. Nothing about who uses
//! a pass is kept.
//!
//! Revoking a pass deletes it, and every request checks the store, so it
//! ends at once for every browser that used it. Expired passes stop working
//! at their expiry and are dropped from the file at its next write.

use std::{
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use statedir::StateDir;
use subtle::ConstantTimeEq;

use crate::{PassId, secret};

/// File name in `STATE_DIR/auth`.
pub const FILE: &str = "passes.json";

/// One stored pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pass {
    pub id: PassId,
    /// What the admin wrote to remember who it's for.
    pub label: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
    /// Seconds since the Unix epoch; the pass stops working at this instant.
    pub expires: u64,
    /// SHA-256 of the secret, hex.
    digest: String,
}

/// A pass as just made: the only time its secret exists outside the link.
#[derive(Debug)]
pub struct Issued {
    pub pass: Pass,
    pub secret: String,
}

impl Issued {
    /// The path that redeems it: `/pass/<id>/<secret>`.
    pub fn link(&self) -> String {
        format!("/pass/{}/{}", self.pass.id, self.secret)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    passes: Vec<Pass>,
}

/// The pass store. Cheap to clone. Reads are in memory; every change is
/// written to disk before it takes effect, and a failed write changes
/// nothing.
#[derive(Clone)]
pub struct Passes {
    data: Arc<RwLock<Data>>,
    dir: StateDir,
    now: crate::config::Now,
}

impl std::fmt::Debug for Passes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Passes")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

pub(crate) fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A label as stored: trimmed, control characters dropped, at most 80
/// characters.
pub fn clean_label(label: &str) -> String {
    label
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

impl Passes {
    /// Loads `passes.json` from `dir` (none yet: no passes). A file that
    /// can't be parsed is an error rather than an empty store, so a damaged
    /// file is noticed.
    pub fn open(dir: StateDir, now: crate::config::Now) -> std::io::Result<Passes> {
        let data = match dir.read(FILE)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}/{FILE}: {e}", dir.path().display()),
                )
            })?,
            None => Data::default(),
        };
        Ok(Passes {
            data: Arc::new(RwLock::new(data)),
            dir,
            now,
        })
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Data> {
        self.data.read().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> u64 {
        unix((self.now)())
    }

    /// Applies `change` to a copy without the expired passes, writes the
    /// copy, then makes it current. Blocking (it writes the file).
    fn change<T>(&self, change: impl FnOnce(&mut Vec<Pass>) -> T) -> std::io::Result<T> {
        let mut data = self.data.write().unwrap_or_else(|e| e.into_inner());
        let now = self.now();
        let mut next: Vec<Pass> = data
            .passes
            .iter()
            .filter(|p| p.expires > now)
            .cloned()
            .collect();
        let out = change(&mut next);
        let next = Data { passes: next };
        let bytes = serde_json::to_vec_pretty(&next).map_err(std::io::Error::other)?;
        self.dir.write(FILE, &bytes).inspect_err(|e| {
            tracing::error!(error = %e, "cannot write the guest pass store");
        })?;
        *data = next;
        Ok(out)
    }

    /// Makes a pass that works for `lifetime` from now (the caller clamps
    /// it), and saves it. Blocking.
    pub fn issue(&self, label: &str, lifetime: Duration) -> std::io::Result<Issued> {
        let secret = secret::token();
        let now = self.now();
        let pass = Pass {
            id: PassId::new(secret::token16()),
            label: clean_label(label),
            created: now,
            expires: now.saturating_add(lifetime.as_secs()),
            digest: secret::digest(&secret),
        };
        self.change(|passes| passes.push(pass.clone()))?;
        Ok(Issued { pass, secret })
    }

    /// Ends the pass `id`. False when there was no such pass (or it had
    /// expired). Blocking.
    pub fn revoke(&self, id: &str) -> std::io::Result<bool> {
        self.change(|passes| {
            let before = passes.len();
            passes.retain(|p| p.id.as_str() != id);
            passes.len() != before
        })
    }

    /// The passes that still work, soonest to expire first.
    pub fn live(&self) -> Vec<Pass> {
        let now = self.now();
        let mut out: Vec<Pass> = self
            .read()
            .passes
            .iter()
            .filter(|p| p.expires > now)
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.expires, a.id.as_str()).cmp(&(b.expires, b.id.as_str())));
        out
    }

    /// The pass `id`, if `secret` is its secret and it hasn't expired.
    pub fn check(&self, id: &str, secret: &str) -> Option<Pass> {
        let presented = secret::digest(secret);
        let now = self.now();
        self.read()
            .passes
            .iter()
            .find(|p| p.id.as_str() == id)
            .filter(|p| p.expires > now)
            .filter(|p| bool::from(p.digest.as_bytes().ct_eq(presented.as_bytes())))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::tests::clock;
    use std::sync::Mutex;

    const HOUR: Duration = Duration::from_secs(3600);

    fn passes() -> (tempfile::TempDir, Passes, Arc<Mutex<SystemTime>>) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, t) = clock();
        (tmp, Passes::open(dir, now).unwrap(), t)
    }

    fn advance(t: &Mutex<SystemTime>, by: Duration) {
        *t.lock().unwrap() += by;
    }

    #[test]
    fn a_pass_works_with_its_secret_until_it_expires() {
        let (_tmp, p, t) = passes();
        let issued = p.issue(" friend\n ", HOUR).unwrap();
        let id = issued.pass.id.as_str().to_owned();
        assert_eq!(issued.pass.label, "friend");
        assert_eq!(issued.pass.expires - issued.pass.created, 3600);
        assert_eq!(issued.link(), format!("/pass/{id}/{}", issued.secret));
        assert_eq!(p.check(&id, &issued.secret), Some(issued.pass.clone()));
        assert_eq!(p.check(&id, "wrong"), None);
        assert_eq!(p.check(&id, ""), None);
        assert_eq!(p.check("other", &issued.secret), None);
        advance(&t, HOUR - Duration::from_secs(1));
        assert!(p.check(&id, &issued.secret).is_some());
        advance(&t, Duration::from_secs(1));
        assert_eq!(p.check(&id, &issued.secret), None, "expired");
        assert!(p.live().is_empty());
    }

    #[test]
    fn ids_and_secrets_are_random_and_url_safe() {
        let (_tmp, p, _t) = passes();
        let a = p.issue("a", HOUR).unwrap();
        let b = p.issue("b", HOUR).unwrap();
        assert_ne!(a.pass.id, b.pass.id);
        assert_ne!(a.secret, b.secret);
        assert_eq!(a.pass.id.as_str().len(), 22);
        assert_eq!(a.secret.len(), 43);
        let safe = |s: &str| {
            s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        };
        assert!(safe(a.pass.id.as_str()) && safe(&a.secret));
        assert_eq!(p.check(b.pass.id.as_str(), &a.secret), None);
    }

    #[test]
    fn only_a_hash_of_the_secret_is_saved() {
        let (tmp, p, _t) = passes();
        let issued = p.issue("x", HOUR).unwrap();
        let file = std::fs::read_to_string(tmp.path().join(FILE)).unwrap();
        assert!(!file.contains(&issued.secret), "{file}");
        assert!(file.contains(issued.pass.id.as_str()));
        assert!(file.contains(&secret::digest(&issued.secret)));
    }

    #[test]
    fn passes_survive_a_restart_and_revoking_ends_them() {
        let (tmp, p, t) = passes();
        let a = p.issue("a", HOUR).unwrap();
        let b = p.issue("b", 2 * HOUR).unwrap();
        drop(p);
        let dir = StateDir::open(tmp.path()).unwrap();
        let read = Arc::clone(&t);
        let p = Passes::open(dir, Arc::new(move || *read.lock().unwrap())).unwrap();
        assert!(p.check(a.pass.id.as_str(), &a.secret).is_some());
        assert!(p.revoke(a.pass.id.as_str()).unwrap());
        assert!(!p.revoke(a.pass.id.as_str()).unwrap());
        assert_eq!(p.check(a.pass.id.as_str(), &a.secret), None);
        assert!(p.check(b.pass.id.as_str(), &b.secret).is_some());
        assert_eq!(p.live(), vec![b.pass]);
    }

    #[test]
    fn live_lists_soonest_first_and_expired_ones_leave_the_file() {
        let (tmp, p, t) = passes();
        let long = p.issue("long", 2 * HOUR).unwrap();
        let short = p.issue("short", HOUR).unwrap();
        assert_eq!(p.live(), vec![short.pass.clone(), long.pass.clone()]);
        advance(&t, HOUR);
        assert_eq!(p.live(), vec![long.pass.clone()]);
        p.issue("later", HOUR).unwrap();
        let file = std::fs::read_to_string(tmp.path().join(FILE)).unwrap();
        assert!(!file.contains(short.pass.id.as_str()), "{file}");
        assert!(file.contains(long.pass.id.as_str()));
    }

    #[test]
    fn a_damaged_file_is_an_error_not_an_empty_store() {
        let (tmp, p, t) = passes();
        p.issue("x", HOUR).unwrap();
        drop(p);
        std::fs::write(tmp.path().join(FILE), b"{not json").unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let read = Arc::clone(&t);
        let err = Passes::open(dir, Arc::new(move || *read.lock().unwrap())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn labels_are_trimmed_and_bounded() {
        assert_eq!(clean_label("  a\tb\u{7}c "), "abc");
        assert_eq!(clean_label(&"é".repeat(100)).chars().count(), 80);
    }
}
