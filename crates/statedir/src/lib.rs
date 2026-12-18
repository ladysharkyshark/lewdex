//! A private directory for state that can't be derived from anything else:
//! accounts, guest passes, section visibility, ratings.
//!
//! * Directories are created with mode `0700`, and an existing one that is
//!   more open is tightened to it.
//! * Files are written atomically with mode `0600`: a temporary file in the
//!   same directory, `fsync`, rename over the old file, `fsync` the
//!   directory. A crash at any point leaves either the old file or the new
//!   one, never a torn one.
//! * The root holds an exclusive lock for as long as the [`StateDir`] lives,
//!   so a second server started on the same directory fails at startup
//!   instead of overwriting the first one's files.
//!
//! Callers name files with plain names (`users.json`) and use
//! [`StateDir::subdir`] for structure (`auth/`), so a name can never escape
//! the directory.

#![forbid(unsafe_code)]

use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Mode of every directory.
pub const DIR_MODE: u32 = 0o700;
/// Mode of every file.
pub const FILE_MODE: u32 = 0o600;
/// Name of the lock file in the root.
pub const LOCK_FILE: &str = ".lock";
/// Prefix of the temporary files [`StateDir::write`] renames into place.
const TEMP_PREFIX: &str = ".tmp-";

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
        lock.set_permissions(Permissions::from_mode(FILE_MODE))?;
        lock.try_lock().map_err(|e| match e {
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
        state.remove_leftovers();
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
        sub.remove_leftovers();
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

    /// Replaces the file `name` with `bytes`, atomically, mode `0600`.
    /// Blocking: it waits for the disk.
    pub fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let target = self.dir.join(checked(name)?);
        let mut tmp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .permissions(Permissions::from_mode(FILE_MODE))
            .tempfile_in(&self.dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&target).map_err(|e| e.error)?;
        // The rename itself is only durable once the directory is.
        File::open(&self.dir)?.sync_all()
    }

    /// Removes the file `name`; a missing file is not an error.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.dir.join(checked(name)?)) {
            Ok(()) => File::open(&self.dir)?.sync_all(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Temp files left by a crash mid-write. Only this process writes here
    /// (it holds the lock), and none of its writes have started yet.
    fn remove_leftovers(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(TEMP_PREFIX))
            {
                let path = entry.path();
                match fs::remove_file(&path) {
                    Ok(()) => {
                        tracing::info!(path = %path.display(), "removed a half-written state file")
                    }
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "cannot remove a half-written state file")
                    }
                }
            }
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
        assert_eq!(mode(&root.join("auth/users.json")), FILE_MODE);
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
    fn leftovers_from_a_crash_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("auth")).unwrap();
        fs::write(tmp.path().join(".tmp-abc"), b"torn").unwrap();
        fs::write(tmp.path().join("auth/.tmp-def"), b"torn").unwrap();
        fs::write(tmp.path().join("auth/users.json"), b"[]").unwrap();
        let state = StateDir::open(tmp.path()).unwrap();
        assert!(!tmp.path().join(".tmp-abc").exists());
        state.subdir("auth").unwrap();
        assert!(!tmp.path().join("auth/.tmp-def").exists());
        assert!(tmp.path().join("auth/users.json").exists());
    }

    #[test]
    fn a_file_in_the_way_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("state"), b"").unwrap();
        assert!(StateDir::open(tmp.path().join("state")).is_err());
    }
}
