//! Snapshots: one value per file, written whole.
//!
//! ```text
//!  ┌──────────┬───────────────────────────────┬──────────┐
//!  │ header   │ body: postcard(value)         │ check    │
//!  └──────────┴───────────────────────────────┴──────────┘
//!    16 B                                       u64 XXH3-64(header ‖ body)
//! ```
//!
//! See the [crate documentation](crate#snapshot) for the exact rules.

use std::{fs, io, path::Path};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Error, HEADER_LEN, Kind, Store, check, header, len64, write_atomic};

/// Bytes a snapshot adds around its body: the header and the check.
pub const OVERHEAD: usize = HEADER_LEN + 8;

/// Encodes `value` as a snapshot file of `store`.
///
/// # Errors
///
/// [`Error::Encode`] if postcard cannot encode the value.
pub fn encode<T: Serialize + ?Sized>(store: &Store, value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    out.extend_from_slice(&header::encode(store, Kind::Snapshot));
    let mut out = postcard::to_extend(value, out).map_err(Error::Encode)?;
    let check = check::snapshot(&out);
    out.extend_from_slice(&check.to_le_bytes());
    Ok(out)
}

/// Decodes a snapshot file of `store`.
///
/// # Errors
///
/// A header error ([`Error::Magic`], [`Error::Version`], ...),
/// [`Error::TooShort`], [`Error::Check`], [`Error::Decode`] or
/// [`Error::TrailingBytes`].
pub fn decode<'a, T: Deserialize<'a>>(store: &Store, file: &'a [u8]) -> Result<T, Error> {
    header::verify(store, Kind::Snapshot, file)?;
    let too_short = || Error::TooShort {
        len: len64(file.len()),
    };
    let (covered, check) = file.split_last_chunk::<8>().ok_or_else(too_short)?;
    let body = covered.get(HEADER_LEN..).ok_or_else(too_short)?;
    if check::snapshot(covered) != u64::from_le_bytes(*check) {
        return Err(Error::Check);
    }
    let (value, rest) = postcard::take_from_bytes(body).map_err(Error::Decode)?;
    if !rest.is_empty() {
        return Err(Error::TrailingBytes { count: rest.len() });
    }
    Ok(value)
}

/// Encodes `value` and replaces the file at `path` with it, atomically, with
/// permissions `mode` (see [`write_atomic`]). Returns the file's length.
///
/// # Errors
///
/// [`Error::Encode`] or [`Error::Io`].
pub fn write<T: Serialize + ?Sized>(
    path: impl AsRef<Path>,
    store: &Store,
    value: &T,
    mode: u32,
) -> Result<usize, Error> {
    let bytes = encode(store, value)?;
    write_atomic(path, &bytes, mode)?;
    Ok(bytes.len())
}

/// Reads and decodes the snapshot at `path`; `None` if there is no file.
///
/// # Errors
///
/// [`Error::Io`] for anything but a missing file, else as [`decode`].
pub fn read<T: DeserializeOwned>(
    path: impl AsRef<Path>,
    store: &Store,
) -> Result<Option<T>, Error> {
    match fs::read(path) {
        Ok(bytes) => decode(store, &bytes).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Io(e)),
    }
}
