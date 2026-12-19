//! The 16-byte header both containers start with.

use std::fmt;

use crate::{Error, REVISION, Store, len64};

/// Length of the header in bytes.
pub const HEADER_LEN: usize = 16;

/// Which container a file is: the header's `type` byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// One value, written whole ([`crate::snapshot`]).
    Snapshot,
    /// A sequence of appended frames ([`crate::log`]).
    Log,
}

impl Kind {
    /// The `type` byte for this kind.
    pub const fn byte(self) -> u8 {
        match self {
            Kind::Snapshot => 1,
            Kind::Log => 2,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Snapshot => f.write_str("1 (snapshot)"),
            Kind::Log => f.write_str("2 (log)"),
        }
    }
}

/// The header for `store` and `kind`.
pub(crate) fn encode(store: &Store, kind: Kind) -> [u8; HEADER_LEN] {
    let mut h = [0; HEADER_LEN];
    let (magic, rest) = h.split_at_mut(8);
    magic.copy_from_slice(&store.magic);
    let (rev, rest) = rest.split_at_mut(2);
    rev.copy_from_slice(&REVISION.to_le_bytes());
    let (ty, rest) = rest.split_at_mut(1);
    ty.copy_from_slice(&[kind.byte()]);
    let (_reserved, version) = rest.split_at_mut(1);
    version.copy_from_slice(&store.version.to_le_bytes());
    h
}

/// Checks the header at the start of `file`, field by field.
///
/// # Errors
///
/// The first field that doesn't match, or [`Error::TooShort`].
pub(crate) fn verify(store: &Store, kind: Kind, file: &[u8]) -> Result<(), Error> {
    let Some((h, _)) = file.split_first_chunk::<HEADER_LEN>() else {
        return Err(Error::TooShort {
            len: len64(file.len()),
        });
    };
    let [
        m0,
        m1,
        m2,
        m3,
        m4,
        m5,
        m6,
        m7,
        r0,
        r1,
        ty,
        reserved,
        v0,
        v1,
        v2,
        v3,
    ] = *h;
    let magic = [m0, m1, m2, m3, m4, m5, m6, m7];
    if magic != store.magic {
        return Err(Error::Magic { found: magic });
    }
    let rev = u16::from_le_bytes([r0, r1]);
    if rev != REVISION {
        return Err(Error::Revision { found: rev });
    }
    if ty != kind.byte() {
        return Err(Error::Kind {
            found: ty,
            want: kind,
        });
    }
    if reserved != 0 {
        return Err(Error::Reserved { found: reserved });
    }
    let version = u32::from_le_bytes([v0, v1, v2, v3]);
    if version != store.version {
        return Err(Error::Version {
            found: version,
            want: store.version,
        });
    }
    Ok(())
}
