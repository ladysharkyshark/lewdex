//! Result order and cursors.
//!
//! Every result gets a [`RankKey`]; keys plus the id give a total order, so
//! a cursor ("everything after this key") pages without duplicates or gaps
//! even when files are added between requests.

use std::cmp::Ordering;

/// Mirrors the catalogue's `SortBy` from the plan; becomes a re-export once
/// browse paging lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortBy {
    Relevance,
    Name,
    Added,
    Released,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dir {
    Asc,
    Desc,
}

impl SortBy {
    pub const ALL: [SortBy; 5] = [
        SortBy::Relevance,
        SortBy::Name,
        SortBy::Added,
        SortBy::Released,
        SortBy::Size,
    ];

    pub fn param(self) -> &'static str {
        match self {
            SortBy::Relevance => "relevance",
            SortBy::Name => "name",
            SortBy::Added => "added",
            SortBy::Released => "released",
            SortBy::Size => "size",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortBy::Relevance => "Relevance",
            SortBy::Name => "Name",
            SortBy::Added => "Date added",
            SortBy::Released => "Release date",
            SortBy::Size => "Size",
        }
    }

    pub fn from_param(s: &str) -> Option<SortBy> {
        SortBy::ALL.into_iter().find(|v| v.param() == s)
    }

    /// Names go A to Z; everything else starts with the most (relevant,
    /// recent, large).
    pub fn default_dir(self) -> Dir {
        match self {
            SortBy::Name => Dir::Asc,
            _ => Dir::Desc,
        }
    }

    fn code(self) -> u8 {
        match self {
            SortBy::Relevance => 0,
            SortBy::Name => 1,
            SortBy::Added => 2,
            SortBy::Released => 3,
            SortBy::Size => 4,
        }
    }
}

impl Dir {
    pub fn param(self) -> &'static str {
        match self {
            Dir::Asc => "asc",
            Dir::Desc => "desc",
        }
    }

    pub fn from_param(s: &str) -> Option<Dir> {
        match s {
            "asc" => Some(Dir::Asc),
            "desc" => Some(Dir::Desc),
            _ => None,
        }
    }
}

/// Where a result sits in one sort order.
///
/// Compared as: `group` ascending, `primary` in the chosen direction,
/// `secondary` (the name key) ascending, then the id. Release-date sort puts
/// undated files in group 1, after the dated ones whichever the direction,
/// and orders them by date added, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankKey {
    pub group: u8,
    pub primary: Box<[u8]>,
    pub secondary: Box<[u8]>,
    pub id: u64,
}

/// What a key is built from; see [`RankKey::new`].
#[derive(Clone, Copy, Debug)]
pub struct KeyParts<'a> {
    pub score: f32,
    pub name_key: &'a [u8],
    pub added: i64,
    pub size: u64,
    /// Start of the release period (`YYYYMMDD`).
    pub released: Option<u32>,
    pub id: u64,
}

impl RankKey {
    pub fn new(sort: SortBy, p: &KeyParts<'_>) -> RankKey {
        let name: Box<[u8]> = p.name_key.into();
        let added = (p.added.cast_unsigned() ^ (1 << 63)).to_be_bytes();
        let (group, primary, secondary): (u8, Box<[u8]>, Box<[u8]>) = match sort {
            // Scores are finite and non-negative, so their bits order like them.
            SortBy::Relevance => (0, p.score.max(0.0).to_bits().to_be_bytes().into(), name),
            SortBy::Name => (0, name, Box::default()),
            SortBy::Added => (0, added.into(), name),
            SortBy::Size => (0, p.size.to_be_bytes().into(), name),
            SortBy::Released => match p.released {
                Some(d) => (0, d.to_be_bytes().into(), name),
                None => (1, added.into(), name),
            },
        };
        RankKey {
            group,
            primary,
            secondary,
            id: p.id,
        }
    }

    pub fn cmp_in(&self, other: &RankKey, sort: SortBy, dir: Dir) -> Ordering {
        self.group.cmp(&other.group).then_with(|| {
            let o = self.primary.cmp(&other.primary);
            // Undated files always run newest-added first.
            let reversed = if sort == SortBy::Released && self.group == 1 {
                true
            } else {
                dir == Dir::Desc
            };
            let o = if reversed { o.reverse() } else { o };
            o.then_with(|| self.secondary.cmp(&other.secondary))
                .then(self.id.cmp(&other.id))
        })
    }
}

/// "Continue after this result", for one sort and direction. Opaque to the
/// client: lowercase hex of a small binary record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub sort: SortBy,
    pub dir: Dir,
    pub key: RankKey,
}

/// Longest cursor accepted, in hex characters.
const MAX_CURSOR_HEX: usize = 4096;

impl Cursor {
    pub fn encode(&self) -> String {
        let mut b = vec![
            self.sort.code(),
            u8::from(self.dir == Dir::Desc),
            self.key.group,
        ];
        for part in [&self.key.primary, &self.key.secondary] {
            let len = u16::try_from(part.len()).unwrap_or(u16::MAX);
            b.extend(len.to_be_bytes());
            b.extend(part.iter().take(usize::from(len)));
        }
        b.extend(self.key.id.to_be_bytes());
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// `None` for anything malformed or made for another order; the caller
    /// then starts from the top.
    pub fn decode(s: &str, sort: SortBy, dir: Dir) -> Option<Cursor> {
        if s.len() > MAX_CURSOR_HEX || !s.len().is_multiple_of(2) {
            return None;
        }
        let bytes: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
            .collect::<Option<_>>()?;
        let mut r = Reader(bytes.as_slice());
        let head = r.take(3)?;
        if head[0] != sort.code() || head[1] != u8::from(dir == Dir::Desc) || head[2] > 1 {
            return None;
        }
        let group = head[2];
        let primary = r.part()?;
        let secondary = r.part()?;
        let id = u64::from_be_bytes(r.take(8)?.try_into().ok()?);
        if !r.0.is_empty() {
            return None;
        }
        Some(Cursor {
            sort,
            dir,
            key: RankKey {
                group,
                primary,
                secondary,
                id,
            },
        })
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    fn part(&mut self) -> Option<Box<[u8]>> {
        let len = u16::from_be_bytes(self.take(2)?.try_into().ok()?);
        Some(self.take(usize::from(len))?.into())
    }
}
