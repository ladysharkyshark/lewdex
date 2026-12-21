//! A private directory for state that can't be derived from anything else:
//! accounts, guest passes, section visibility, ratings.
//!
//! * Directories are created with mode `0700`, and an existing one that is
//!   more open is tightened to it.
//! * Files are written atomically with mode `0600`: a temporary file in the
//!   same directory, `fsync`, rename over the old file, `fsync` the
//!   directory. A crash at any point leaves either the old file or the new
//!   one, never a torn one. It may also leave a `.tmp-*` file
//!   ([`vaultfile::TEMP_PREFIX`]), which the server removes at startup.
//! * The root holds an exclusive lock for as long as the [`StateDir`] lives,
//!   so a second server started on the same directory fails at startup
//!   instead of overwriting the first one's files.
//!
//! [`JsonDoc`] keeps one JSON file of the directory in memory and writes it
//! on every change.
//!
//! Callers name files with plain names (`users.json`) and use
//! [`StateDir::subdir`] for structure (`auth/`), so a name can never escape
//! the directory.

#![forbid(unsafe_code)]

mod json;

pub use json::JsonDoc;

use std::{
    fs::{self, File, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Mode of every directory.
pub const DIR_MODE: u32 = 0o700;
/// Name of the lock file in the root.
pub const LOCK_FILE: &str = ".lock";

/// A directory of lasting state. Cheap to clone; the root's lock is released
/// when the last clone of the root and of every subdirectory is dropped.
#[derive(Clone, Debug)]
pub struct StateDir {
    dir: PathBuf,
    _lock: Arc<File>,
}

impl StateDir {
    /// Creates (if needed) and locks `root`. Leftover temporary files from a
    /// crash are removed. Fails if another process holds the lock.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<StateDir> {
        let dir = root.into();
        private_dir(&dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        lock.set_permissions(Permissions::from_mode(vaultfile::PRIVATE))?;
        // A lock just released can still be held for a moment: a child that
        // another thread is starting shares the lock's open file until it
        // execs (close-on-exec only closes it then). So a busy lock is tried
        // again for up to 200 ms before it means another server.
        let mut tries = 20;
        let locked = loop {
            match lock.try_lock() {
                Err(fs::TryLockError::WouldBlock) if tries > 0 => {
                    tries -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => break other,
            }
        };
        locked.map_err(|e| match e {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!(
                    "{} is in use by another process (is a second server running?)",
                    dir.display()
                ),
            ),
            fs::TryLockError::Error(e) => e,
        })?;
        let state = StateDir {
            dir,
            _lock: Arc::new(lock),
        };
        Ok(state)
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The subdirectory `name`, created with mode `0700` if needed.
    pub fn subdir(&self, name: &str) -> io::Result<StateDir> {
        let dir = self.dir.join(checked(name)?);
        private_dir(&dir)?;
        let sub = StateDir {
            dir,
            _lock: Arc::clone(&self._lock),
        };
        Ok(sub)
    }

    /// The contents of the file `name`, or `None` if there is none.
    pub fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.dir.join(checked(name)?)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Replaces the file `name` with `bytes`, atomically, mode `0600`
    /// (see [`vaultfile::write_atomic`]). Blocking: it waits for the disk.
    pub fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        vaultfile::write_atomic(self.dir.join(checked(name)?), bytes, vaultfile::PRIVATE)
    }

    /// Removes the file `name`; a missing file is not an error.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.dir.join(checked(name)?)) {
            Ok(()) => File::open(&self.dir)?.sync_all(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// A single plain file or directory name: no separators, not empty, not
/// hidden (which also rules out `.` and `..`).
fn checked(name: &str) -> io::Result<&str> {
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a plain state file name: {name:?}"),
        ));
    }
    Ok(name)
}

/// Creates `dir` (and its parents) as `0700`, or tightens an existing one.
fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(dir)?;
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != DIR_MODE {
        tracing::warn!(path = %dir.display(), mode = format!("{mode:o}"), "state directory was readable by others; setting it to 0700");
        fs::set_permissions(dir, Permissions::from_mode(DIR_MODE))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_private_directories_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("a/state");
        let state = StateDir::open(&root).unwrap();
        assert_eq!(mode(&root), DIR_MODE);
        let auth = state.subdir("auth").unwrap();
        assert_eq!(mode(&root.join("auth")), DIR_MODE);
        auth.write("users.json", b"[]").unwrap();
        assert_eq!(mode(&root.join("auth/users.json")), vaultfile::PRIVATE);
        assert_eq!(
            auth.read("users.json").unwrap().as_deref(),
            Some(&b"[]"[..])
        );
        assert_eq!(auth.read("missing.json").unwrap(), None);
    }

    #[test]
    fn writes_replace_the_whole_file_and_leave_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::open(tmp.path()).unwrap();
        state.write("f", b"a long first version").unwrap();
        state.write("f", b"short").unwrap();
        assert_eq!(state.read("f").unwrap().as_deref(), Some(&b"short"[..]));
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|n| n == "f" || n == LOCK_FILE),
            "{names:?}"
        );
        state.remove("f").unwrap();
        state.remove("f").unwrap();
        assert_eq!(state.read("f").unwrap(), None);
    }

    #[test]
    fn an_open_directory_is_tightened() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, Permissions::from_mode(0o755)).unwrap();
        let _state = StateDir::open(&root).unwrap();
        assert_eq!(mode(&root), DIR_MODE);
    }

    #[test]
    fn names_cannot_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::open(tmp.path().join("s")).unwrap();
        for name in ["", ".", "..", "../x", "a/b", ".hidden", ".lock", "a\\b"] {
            assert_eq!(
                state.write(name, b"x").unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{name:?}"
            );
            assert!(state.read(name).is_err(), "{name:?}");
            assert!(state.subdir(name).is_err(), "{name:?}");
        }
        assert!(!tmp.path().join("x").exists());
    }

    #[test]
    fn a_second_open_is_refused_until_the_first_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let first = StateDir::open(tmp.path()).unwrap();
        let sub = first.subdir("auth").unwrap();
        drop(first);
        // A subdirectory keeps the root locked.
        let err = StateDir::open(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ResourceBusy, "{err}");
        drop(sub);
        StateDir::open(tmp.path()).unwrap();
    }

    #[test]
    fn a_file_in_the_way_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("state"), b"").unwrap();
        assert!(StateDir::open(tmp.path().join("state")).is_err());
    }
}
