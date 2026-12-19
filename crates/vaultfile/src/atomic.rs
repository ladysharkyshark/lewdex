//! Replacing a file atomically, and the temporary files that takes.

use std::{
    fs::{self, File, Permissions},
    io::{self, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

use tempfile::{Builder, TempPath};

/// Prefix of every temporary file: those [`write_atomic`] renames into place
/// and every [`scratch`] file. One that is still there after a restart was
/// left by a crash; [`remove_temps`] deletes them.
pub const TEMP_PREFIX: &str = ".tmp-";

/// Replaces the file at `path` with `bytes`, atomically, with permissions
/// `mode` (such as [`crate::PRIVATE`]).
///
/// Writes a temporary file in the same directory, `fsync`s it, renames it
/// over `path` and `fsync`s the directory. A crash at any point leaves the
/// old file or the new one, never a torn one; a temporary file may be left
/// behind (see [`TEMP_PREFIX`]). Blocking: it waits for the disk.
///
/// # Errors
///
/// Any I/O error. The temporary file is removed when a step fails.
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8], mode: u32) -> io::Result<()> {
    let path = path.as_ref();
    let mut tmp = Builder::new()
        .prefix(TEMP_PREFIX)
        .permissions(Permissions::from_mode(mode))
        .tempfile_in(parent(path))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    persist(tmp.into_temp_path(), path)
}

/// A fresh name in `dir`, [`TEMP_PREFIX`]`*suffix` (some writers go by the
/// extension), for a file something else will write, such as ffmpeg.
/// Nothing is created; whatever is at that path is deleted when the
/// returned path is dropped, unless [`persist`] moved it into place first.
///
/// # Errors
///
/// Any I/O error looking for a free name.
pub fn scratch(dir: impl AsRef<Path>, suffix: &str) -> io::Result<TempPath> {
    Ok(Builder::new()
        .prefix(TEMP_PREFIX)
        .suffix(suffix)
        .make_in(dir, |_| Ok(()))?
        .into_temp_path())
}

/// Renames the finished temporary file `tmp` over `path` (which must be on
/// the same filesystem) and `fsync`s the directory, so the rename is
/// durable. Syncing the file's own contents first is the caller's business.
///
/// # Errors
///
/// Any I/O error; `tmp` is then deleted.
pub fn persist(tmp: TempPath, path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    tmp.persist(path)?;
    File::open(parent(path))?.sync_all()
}

/// Deletes every [`TEMP_PREFIX`] file under `dir`, at any depth, and says
/// how many went. Only for startup, before anything writes there: it can't
/// tell a crash's leftovers from a write in progress. Symbolic links are
/// not followed; a missing `dir` is not an error.
///
/// # Errors
///
/// Reading a directory or deleting a file fails.
pub fn remove_temps(dir: impl AsRef<Path>) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0usize;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            removed = removed.saturating_add(remove_temps(entry.path())?);
        } else if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(TEMP_PREFIX))
        {
            fs::remove_file(entry.path())?;
            removed = removed.saturating_add(1);
        }
    }
    Ok(removed)
}

/// The directory `path` is in.
fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    }
}
