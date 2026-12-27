//! Result order and cursors, in the catalogue's terms.
//!
//! Search pages with the same [`Cursor`](crate::index::Cursor) as folder listings: every result
//! gets a [`Position`] whose key plus the file id give a total order, so a
//! cursor ("everything after this position") pages without duplicates or
//! gaps even when files change between requests.
//!
//! Unlike a folder listing, a search key is built in the requested
//! direction already and compared with [`COMPARE`] (ascending): that keeps
//! the name tiebreak A to Z whichever way the primary attribute runs.

use std::time::Duration;

use crate::index::{Direction, FileId, FolderPlacement, Order, Position, SortBy, Tie};
use crate::index::{newest_first, ordered_i64};

/// What a position is built from; see [`position`].
#[derive(Clone, Copy, Debug)]
pub struct KeyParts<'a> {
    pub score: f32,
    /// Title else file name: the name sort and every tiebreak.
    pub name_key: &'a [u8],
    pub filename_key: &'a [u8],
    pub added: i64,
    pub size: u64,
    pub duration: Option<Duration>,
    /// Start of the release period (`YYYYMMDD`).
    pub released: Option<u32>,
    pub id: FileId,
}

/// How positions built by [`position`] are compared.
pub const COMPARE: Order = Order {
    sort: SortBy::Relevance,
    dir: Direction::Asc,
    folders: FolderPlacement::First,
};

/// The order a search cursor is made for: it is only accepted by a search
/// with the same sort and direction.
pub fn order(sort: SortBy, dir: Direction) -> Order {
    Order {
        sort,
        dir,
        folders: FolderPlacement::First,
    }
}

/// Where a result sits for `sort` and `dir`, compared with [`COMPARE`].
///
/// The primary attribute runs in `dir`, then the name A to Z, then the id.
/// Files without the attribute (undated, or of no known duration) are in
/// group 1, after the others whichever the direction, newest added first.
pub fn position(sort: SortBy, dir: Direction, p: &KeyParts<'_>) -> Position {
    let desc = dir == Direction::Desc;
    let directed = |bytes: &[u8]| -> Vec<u8> {
        if desc {
            bytes.iter().map(|b| !b).collect()
        } else {
            bytes.to_vec()
        }
    };
    let (group, mut key) = match sort {
        // Scores are finite and non-negative, so their bits order like them.
        SortBy::Relevance => (0, directed(&p.score.max(0.0).to_bits().to_be_bytes())),
        SortBy::Name if desc => (0, descending(p.name_key)),
        SortBy::Name => (0, p.name_key.to_vec()),
        SortBy::Filename if desc => (0, descending(p.filename_key)),
        SortBy::Filename => (0, p.filename_key.to_vec()),
        SortBy::Added => (0, directed(&ordered_i64(p.added))),
        SortBy::Size => (0, directed(&p.size.to_be_bytes())),
        SortBy::Released => match p.released {
            Some(d) => (0, directed(&d.to_be_bytes())),
            None => (1, newest_first(p.added).to_vec()),
        },
        SortBy::Duration => match p.duration {
            Some(d) => (0, directed(&d.as_nanos().to_be_bytes())),
            None => (1, newest_first(p.added).to_vec()),
        },
    };
    if sort != SortBy::Name {
        key.extend_from_slice(p.name_key);
    }
    Position {
        group,
        key,
        tie: Tie::File(p.id),
    }
}

/// Bytes whose ascending order is the descending order of `bytes`, for any
/// bytes: escape zeros and terminate (so no key is a prefix of another),
/// then complement.
fn descending(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &b in bytes {
        if b == 0 {
            out.extend_from_slice(&[0xff, 0x00]);
        } else {
            out.push(!b);
        }
    }
    out.extend_from_slice(&[0xff, 0xff]);
    out
}
