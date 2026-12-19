//! Replacing a file atomically.

use std::{
    fs::{File, Permissions},
    io::{self, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

/// Prefix of the temporary files [`write_atomic`] renames into place. A file
/// with this prefix that is still there after a restart was left by a crash
/// and can be deleted.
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
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let mut tmp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .permissions(Permissions::from_mode(mode))
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // The rename itself is only durable once the directory is.
    File::open(dir)?.sync_all()
}
