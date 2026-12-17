//! Sorted, cursor-paged folder listings.
//!
//! Every item of a listing (a folder or a file) has a [`Position`]: a group,
//! a key whose byte order is the ascending order of the sort attribute, and a
//! [`Tie`] that makes it unique. An [`Order`] turns positions into one total
//! order, and a page is "the next `limit` items after this position". A
//! cursor is a position, not an offset, so pages never repeat or skip items
//! that exist throughout, however the folder changes in between.
//!
//! Folders and files are two sorted streams merged by that order: folder
//! placement only changes which stream comes first, so `first`, `last` and
//! `mixed` are the same code.

use std::cmp::Ordering;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use super::{Catalogue, FileId, FileRecord, Node, last_segment};
use crate::library::{DirEntry, FileEntry, Kind};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortBy {
    /// Title, else file name.
    #[default]
    Name,
    /// File name only.
    Filename,
    Added,
    Released,
    Size,
    /// Search only. Browsing treats it as [`SortBy::Name`].
    Relevance,
}

impl SortBy {
    pub const BROWSE: [SortBy; 5] = [
        SortBy::Name,
        SortBy::Filename,
        SortBy::Added,
        SortBy::Released,
        SortBy::Size,
    ];
    /// Search offers relevance too, first.
    pub const ALL: [SortBy; 6] = [
        SortBy::Relevance,
        SortBy::Name,
        SortBy::Filename,
        SortBy::Added,
        SortBy::Released,
        SortBy::Size,
    ];

    pub fn parse(s: &str) -> Option<SortBy> {
        Some(match s {
            "name" => SortBy::Name,
            "filename" => SortBy::Filename,
            "added" => SortBy::Added,
            "released" => SortBy::Released,
            "size" => SortBy::Size,
            "relevance" => SortBy::Relevance,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SortBy::Name => "name",
            SortBy::Filename => "filename",
            SortBy::Added => "added",
            SortBy::Released => "released",
            SortBy::Size => "size",
            SortBy::Relevance => "relevance",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortBy::Name => "Name",
            SortBy::Filename => "Filename",
            SortBy::Added => "Date added",
            SortBy::Released => "Release date",
            SortBy::Size => "Size",
            SortBy::Relevance => "Relevance",
        }
    }

    /// Names read A to Z; everything else reads newest or largest first.
    pub fn default_direction(self) -> Direction {
        match self {
            SortBy::Name | SortBy::Filename => Direction::Asc,
            SortBy::Added | SortBy::Released | SortBy::Size | SortBy::Relevance => Direction::Desc,
        }
    }

    fn tag(self) -> u8 {
        match self {
            SortBy::Name => 0,
            SortBy::Added => 1,
            SortBy::Released => 2,
            SortBy::Size => 3,
            SortBy::Relevance => 4,
            SortBy::Filename => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Direction {
    #[default]
    Asc,
    Desc,
}

impl Direction {
    pub fn parse(s: &str) -> Option<Direction> {
        match s {
            "asc" => Some(Direction::Asc),
            "desc" => Some(Direction::Desc),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Asc => "asc",
            Direction::Desc => "desc",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FolderPlacement {
    #[default]
    First,
    Last,
    Mixed,
}

impl FolderPlacement {
    pub const ALL: [FolderPlacement; 3] = [
        FolderPlacement::First,
        FolderPlacement::Last,
        FolderPlacement::Mixed,
    ];

    pub fn parse(s: &str) -> Option<FolderPlacement> {
        match s {
            "first" => Some(FolderPlacement::First),
            "last" => Some(FolderPlacement::Last),
            "mixed" => Some(FolderPlacement::Mixed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FolderPlacement::First => "first",
            FolderPlacement::Last => "last",
            FolderPlacement::Mixed => "mixed",
        }
    }
}

/// Everything that decides the order of a listing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Order {
    pub sort: SortBy,
    pub dir: Direction,
    pub folders: FolderPlacement,
}

/// What makes two items with equal keys distinct.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tie {
    /// A folder, by its name (unique among its siblings).
    Dir(Box<str>),
    File(FileId),
}

/// Where an item sits in a listing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Position {
    /// Groups always come in ascending order, whatever the direction; the
    /// direction applies only within group 0. (Release-date sort puts undated
    /// items in group 1, newest added first.)
    pub group: u8,
    /// Sort attribute, encoded so byte order is ascending attribute order.
    pub key: Vec<u8>,
    pub tie: Tie,
}

impl Order {
    /// The total order of a listing.
    pub fn cmp(&self, a: &Position, b: &Position) -> Ordering {
        let phase = |p: &Position| match (self.folders, &p.tie) {
            (FolderPlacement::First, Tie::File(_)) | (FolderPlacement::Last, Tie::Dir(_)) => 1,
            _ => 0,
        };
        phase(a)
            .cmp(&phase(b))
            .then(a.group.cmp(&b.group))
            .then_with(|| {
                let within = a.key.cmp(&b.key).then_with(|| a.tie.cmp(&b.tie));
                if a.group == 0 && self.dir == Direction::Desc {
                    within.reverse()
                } else {
                    within
                }
            })
    }
}

/// Big-endian with the sign bit flipped: byte order is numeric order.
pub(crate) fn ordered_i64(v: i64) -> [u8; 8] {
    (v.cast_unsigned() ^ (1 << 63)).to_be_bytes()
}

/// Ascending byte order for "newest first".
pub(crate) fn newest_first(v: i64) -> [u8; 8] {
    (!(v.cast_unsigned() ^ (1 << 63))).to_be_bytes()
}

pub(super) fn file_position(sort: SortBy, id: FileId, r: &FileRecord) -> Position {
    let (group, key) = match sort {
        SortBy::Name | SortBy::Relevance => (0, r.display_key().as_bytes().to_vec()),
        SortBy::Filename => (0, r.name_key.as_bytes().to_vec()),
        SortBy::Added => (0, ordered_i64(r.added).to_vec()),
        SortBy::Size => (0, r.size.to_be_bytes().to_vec()),
        SortBy::Released => match r.released() {
            Some(date) => (0, date.as_bytes().to_vec()),
            None => (1, undated_key(r.added, r.display_key().as_bytes())),
        },
    };
    Position {
        group,
        key,
        tie: Tie::File(id),
    }
}

/// Undated items: newest added first, then by name.
fn undated_key(added: i64, name_key: &[u8]) -> Vec<u8> {
    let mut key = newest_first(added).to_vec();
    key.extend_from_slice(name_key);
    key
}

/// Folders sort by their name, newest date added and total size. They have
/// no release date, so for that sort they sit with the undated files.
pub(super) fn dir_position(sort: SortBy, name: &str, n: &Node) -> Position {
    let newest = n.newest.unwrap_or(i64::MIN);
    let (group, key) = match sort {
        SortBy::Name | SortBy::Filename | SortBy::Relevance => (0, n.name_key.as_bytes().to_vec()),
        SortBy::Added => (0, ordered_i64(newest).to_vec()),
        SortBy::Size => (0, n.total.to_be_bytes().to_vec()),
        SortBy::Released => (1, undated_key(newest, n.name_key.as_bytes())),
    };
    Position {
        group,
        key,
        tie: Tie::Dir(name.into()),
    }
}

/// An opaque, URL-safe resume point for one [`Order`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub order: Order,
    pub position: Position,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BadCursor;

impl std::fmt::Display for BadCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid or outdated cursor")
    }
}

impl std::error::Error for BadCursor {}

/// 2: the name sort uses titles (file names moved to [`SortBy::Filename`]).
const CURSOR_VERSION: u8 = 2;
/// Longest encoded cursor accepted; real ones are a few hundred bytes.
pub const MAX_CURSOR_LEN: usize = 2048;

/// Version and order, so a cursor is only accepted by the listing it came from.
fn header(order: Order) -> [u8; 4] {
    [
        CURSOR_VERSION,
        order.sort.tag(),
        u8::from(order.dir == Direction::Desc),
        match order.folders {
            FolderPlacement::First => 0,
            FolderPlacement::Last => 1,
            FolderPlacement::Mixed => 2,
        },
    ]
}

impl Cursor {
    /// `version, sort, dir, folders, group, tie tag, tie, key`.
    pub fn encode(&self) -> String {
        let mut b = header(self.order).to_vec();
        b.push(self.position.group);
        match &self.position.tie {
            Tie::Dir(name) => {
                b.push(0);
                let len = u16::try_from(name.len()).unwrap_or(u16::MAX);
                b.extend_from_slice(&len.to_be_bytes());
                b.extend_from_slice(&name.as_bytes()[..usize::from(len)]);
            }
            Tie::File(id) => {
                b.push(1);
                b.extend_from_slice(&id.0.to_be_bytes());
            }
        }
        b.extend_from_slice(&self.position.key);
        URL_SAFE_NO_PAD.encode(b)
    }

    /// Decodes a cursor made by [`Cursor::encode`] for the same `order`.
    pub fn decode(s: &str, order: Order) -> Result<Cursor, BadCursor> {
        if s.len() > MAX_CURSOR_LEN {
            return Err(BadCursor);
        }
        let b = URL_SAFE_NO_PAD.decode(s).map_err(|_| BadCursor)?;
        let (head, rest) = b.split_first_chunk::<6>().ok_or(BadCursor)?;
        let [version, sort, dir, folders, group, tag] = *head;
        if [version, sort, dir, folders] != header(order) || group > 1 {
            return Err(BadCursor);
        }
        let (tie, key) = match tag {
            0 => {
                let (len, rest) = rest.split_first_chunk::<2>().ok_or(BadCursor)?;
                let len = usize::from(u16::from_be_bytes(*len));
                let name = rest.get(..len).ok_or(BadCursor)?;
                let name = std::str::from_utf8(name).map_err(|_| BadCursor)?;
                (Tie::Dir(name.into()), &rest[len..])
            }
            1 => {
                let (id, rest) = rest.split_first_chunk::<4>().ok_or(BadCursor)?;
                (Tie::File(FileId(u32::from_be_bytes(*id))), rest)
            }
            _ => return Err(BadCursor),
        };
        Ok(Cursor {
            order,
            position: Position {
                group,
                key: key.to_vec(),
                tie,
            },
        })
    }
}

pub struct PageRequest {
    pub order: Order,
    /// Only files of this kind (folders are always listed).
    pub kind: Option<Kind>,
    pub after: Option<Position>,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub enum Item {
    Dir(DirEntry),
    File(FileEntry),
}

pub struct Page {
    pub items: Vec<Item>,
    /// Where the next page starts; `None` on the last page.
    pub next: Option<Cursor>,
    /// Direct files of the folder by kind, and its non-empty subfolders.
    pub videos: usize,
    pub photos: usize,
    pub dirs: usize,
}

/// First index `i` in `0..len` for which `before(i)` is false, where
/// `before` is true for a prefix of the range.
fn seek(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if before(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

impl Catalogue {
    pub(super) fn page(&self, rel: &str, req: &PageRequest) -> Option<Page> {
        let node = self.nodes.get(rel)?;
        let order = req.order;
        let after = req.after.as_ref();
        let past = |p: &Position| after.is_none_or(|c| order.cmp(p, c) == Ordering::Greater);

        let mut dirs: Vec<(Position, &str)> = node
            .children
            .iter()
            .filter_map(|c| {
                let n = self.nodes.get(c).filter(|n| n.count > 0)?;
                Some((dir_position(order.sort, last_segment(c), n), c.as_str()))
            })
            .collect();
        let n_dirs = dirs.len();
        dirs.sort_by(|a, b| order.cmp(&a.0, &b.0));
        let mut dirs = dirs.into_iter().filter(|(p, _)| past(p)).peekable();
        let mut files = self.files_after(node, req).peekable();

        let mut items = Vec::new();
        let mut last = None;
        while items.len() < req.limit.max(1) {
            let take_dir = match (dirs.peek(), files.peek()) {
                (Some(d), Some(f)) => order.cmp(&d.0, &f.0) == Ordering::Less,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            let (position, item) = if take_dir {
                let (p, rel) = dirs.next().expect("peeked");
                let Some(entry) = self.dir_entry(rel) else {
                    continue;
                };
                (p, Item::Dir(entry))
            } else {
                let (p, r) = files.next().expect("peeked");
                (p, Item::File(r.entry()))
            };
            items.push(item);
            last = Some(position);
        }
        let more = dirs.peek().is_some() || files.peek().is_some();
        Some(Page {
            items,
            next: last
                .filter(|_| more)
                .map(|position| Cursor { order, position }),
            videos: node.videos,
            photos: node.by_name.len() - node.videos,
            dirs: n_dirs,
        })
    }

    /// A node's files of the requested kind, in display order, after the cursor.
    fn files_after<'a>(
        &'a self,
        node: &'a Node,
        req: &'a PageRequest,
    ) -> Box<dyn Iterator<Item = (Position, &'a FileRecord)> + 'a> {
        let order = req.order;
        let sort = order.sort;
        let wanted = move |r: &FileRecord| req.kind.is_none_or(|k| r.kind == k);
        let list = match sort {
            SortBy::Name | SortBy::Relevance => &node.by_title,
            SortBy::Filename => &node.by_name,
            SortBy::Added => &node.by_added,
            SortBy::Size => &node.by_size,
            SortBy::Released => {
                // Depends on metadata, so it is sorted per request.
                let mut all: Vec<_> = node
                    .by_name
                    .iter()
                    .filter_map(|id| Some((*id, self.files.get(*id)?)))
                    .filter(|(_, r)| wanted(r))
                    .map(|(id, r)| (file_position(sort, id, r), r))
                    .collect();
                all.sort_by(|a, b| order.cmp(&a.0, &b.0));
                let start = req
                    .after
                    .as_ref()
                    .map_or(0, |c| seek(all.len(), |i| order.cmp(&all[i].0, c).is_le()));
                return Box::new(all.into_iter().skip(start));
            }
        };
        // The list ascends by (key, id), which is this order's ascending
        // order for files; descending reads it backwards.
        let len = list.len();
        let at = move |i: usize| match order.dir {
            Direction::Asc => list[i],
            Direction::Desc => list[len - 1 - i],
        };
        let position = move |id: FileId| {
            let r = self.files.get(id)?;
            Some((file_position(sort, id, r), r))
        };
        let start = req.after.as_ref().map_or(0, |c| {
            seek(len, |i| {
                position(at(i)).is_none_or(|(p, _)| order.cmp(&p, c).is_le())
            })
        });
        Box::new(
            (start..len)
                .filter_map(move |i| position(at(i)))
                .filter(move |(_, r)| wanted(r)),
        )
    }
}
