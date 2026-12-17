//! Low-level EBML plumbing for the Matroska backend: element headers, a header-only
//! scanner (media data is never read, only skipped), CRC-32 and the `Piece` model
//! the writer assembles output from.
//!
//! Positions are always absolute file offsets (`u64`) unless a name says `rel`
//! (relative to the first byte after the Segment header, as Matroska stores them).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::meta::MetaError;

pub type Res<T> = Result<T, MetaError>;

pub fn bad(msg: impl Into<String>) -> MetaError {
    MetaError::Parse(msg.into())
}

/// Element IDs, in their on-disk form (length marker included).
pub mod id {
    pub const VOID: u32 = 0xEC;
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEKHEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TITLE: u32 = 0x7BA9;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_REFERENCE: u32 = 0xDB;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_CODEC_STATE: u32 = 0xEA;
    pub const CUE_REF_CLUSTER: u32 = 0x97;
    pub const CUE_REF_CODEC_STATE: u32 = 0xEB;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const ATTACHED_FILE: u32 = 0x61A7;
    pub const FILE_NAME: u32 = 0x466E;
    pub const FILE_MEDIA_TYPE: u32 = 0x4660;
    pub const FILE_DATA: u32 = 0x465C;
    pub const FILE_UID: u32 = 0x46AE;
    pub const CHAPTERS: u32 = 0x1043_A770;
    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const TARGETS: u32 = 0x63C0;
    pub const TARGET_TYPE_VALUE: u32 = 0x68CA;
    pub const TAG_TRACK_UID: u32 = 0x63C5;
    pub const TAG_EDITION_UID: u32 = 0x63C9;
    pub const TAG_CHAPTER_UID: u32 = 0x63C4;
    pub const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_STRING: u32 = 0x4487;
    pub const TAG_BINARY: u32 = 0x4485;
    pub const CRC32: u32 = 0xBF;

    /// IDs that can only appear as direct children of the Segment: they end a
    /// Cluster of unknown size.
    pub fn is_segment_level(id: u32) -> bool {
        matches!(
            id,
            SEEKHEAD
                | INFO
                | TRACKS
                | CLUSTER
                | CUES
                | ATTACHMENTS
                | CHAPTERS
                | TAGS
                | SEGMENT
                | EBML
        )
    }
}

// ------------------------------------------------------------------ headers

/// One element located in a file or buffer.
#[derive(Clone, Copy, Debug)]
pub struct Elem {
    pub id: u32,
    /// Offset of the first header byte.
    pub start: u64,
    /// Header length (ID + size field).
    pub hdr: u64,
    /// Body length. For elements of unknown size this is the length found by
    /// scanning ahead.
    pub size: u64,
    /// The size field said "unknown".
    pub unknown_size: bool,
}

impl Elem {
    pub fn body(&self) -> u64 {
        self.start + self.hdr
    }
    pub fn end(&self) -> u64 {
        self.start + self.hdr + self.size
    }
    pub fn total(&self) -> u64 {
        self.hdr + self.size
    }
}

pub struct RawHeader {
    pub id: u32,
    pub hdr_len: u64,
    /// `None` = unknown size.
    pub size: Option<u64>,
}

fn read_byte<R: Read + ?Sized>(r: &mut R) -> io::Result<Option<u8>> {
    let mut b = [0u8; 1];
    loop {
        match r.read(&mut b) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(b[0])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Reads an element header. `Ok(None)` is a clean end of input.
pub fn read_header<R: Read + ?Sized>(r: &mut R) -> Res<Option<RawHeader>> {
    let Some(first) = read_byte(r)? else {
        return Ok(None);
    };
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err(bad("invalid element ID"));
    }
    let mut id = u32::from(first);
    for _ in 1..id_len {
        let b = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
        id = (id << 8) | u32::from(b);
    }
    let first = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
    if first == 0 {
        return Err(bad("invalid element size"));
    }
    let size_len = first.leading_zeros() as usize + 1;
    let mut v = u64::from(first) & ((1u64 << (8 - size_len)) - 1);
    for _ in 1..size_len {
        let b = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
        v = (v << 8) | u64::from(b);
    }
    let unknown = v == (1u64 << (7 * size_len)) - 1;
    Ok(Some(RawHeader {
        id,
        hdr_len: (id_len + size_len) as u64,
        size: (!unknown).then_some(v),
    }))
}

/// Big-endian ID bytes without leading zero bytes.
pub fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count().min(3);
    b[skip..].to_vec()
}

/// Number of bytes of the shortest size field that can hold `v` (the all-ones
/// pattern is "unknown", so it is not usable as a value).
pub fn size_len(v: u64) -> usize {
    (1..=8).find(|n| v < (1u64 << (7 * n)) - 1).unwrap_or(8)
}

pub fn put_size(out: &mut Vec<u8>, v: u64, len: usize) {
    debug_assert!(v < (1u64 << (7 * len)) - 1);
    let mut bytes = v.to_be_bytes();
    let marker = 1u8 << (8 - len);
    let first = 8 - len;
    bytes[first] |= marker;
    out.extend_from_slice(&bytes[first..]);
}

/// A Void element that is exactly `total` bytes long (`total >= 2`).
pub fn void_bytes(total: u64) -> Vec<u8> {
    assert!(total >= 2, "a Void element needs at least 2 bytes");
    let sl = (1..=8u64)
        .find(|sl| total > *sl && total - 1 - sl < (1u64 << (7 * sl)) - 1)
        .expect("size fits in 8 bytes");
    let mut out = id_bytes(id::VOID);
    put_size(&mut out, total - 1 - sl, sl as usize);
    out.resize(total as usize, 0);
    out
}

/// Element header with the shortest size field.
pub fn header_bytes(id: u32, size: u64) -> Vec<u8> {
    let mut out = id_bytes(id);
    put_size(&mut out, size, size_len(size));
    out
}

/// A complete element from an ID and an already encoded body.
pub fn element_bytes(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = header_bytes(id, body.len() as u64);
    out.extend_from_slice(body);
    out
}

/// Unsigned integer element with a fixed 8-byte payload (keeps sizes independent
/// of the value, which is what lets the layout be computed in one pass).
pub fn uint8_element(id: u32, v: u64) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.push(0x88);
    out.extend_from_slice(&v.to_be_bytes());
    out
}

pub fn read_uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0u64, |a, x| (a << 8) | u64::from(*x))
}

pub fn read_float(b: &[u8]) -> Option<f64> {
    match b.len() {
        4 => Some(f64::from(f32::from_be_bytes(b.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(b.try_into().ok()?)),
        _ => None,
    }
}

/// UTF-8 element text: up to the first NUL.
pub fn read_text(b: &[u8]) -> String {
    let end = b.iter().position(|x| *x == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

// ------------------------------------------------------------------ scanning

/// Children of a master element whose extent is known. Reads headers only.
pub fn scan_known<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> Res<Vec<Elem>> {
    let mut out = Vec::new();
    let mut pos = start;
    r.seek(SeekFrom::Start(pos))?;
    while pos < end {
        let h = read_header(r)?.ok_or_else(|| bad("unexpected end of data"))?;
        let size = h
            .size
            .ok_or_else(|| bad("element of unknown size inside a known-size element"))?;
        let e = Elem {
            id: h.id,
            start: pos,
            hdr: h.hdr_len,
            size,
            unknown_size: false,
        };
        if e.end() > end {
            return Err(bad("element overruns its parent"));
        }
        out.push(e);
        pos = e.end();
        r.seek(SeekFrom::Start(pos))?;
    }
    Ok(out)
}

/// Children of an in-memory body, with offsets relative to the slice.
pub fn scan_slice(body: &[u8]) -> Res<Vec<Elem>> {
    scan_known(&mut io::Cursor::new(body), 0, body.len() as u64)
}

/// The slice holding one scanned element's body.
pub fn body_of<'a>(buf: &'a [u8], e: &Elem) -> &'a [u8] {
    &buf[e.body() as usize..e.end() as usize]
}

/// First child with this ID in an in-memory body.
pub fn find_child(body: &[u8], want: u32) -> Option<&[u8]> {
    let kids = scan_slice(body).ok()?;
    kids.iter().find(|e| e.id == want).map(|e| body_of(body, e))
}

/// Reads one element body from a file (refusing absurd sizes).
pub fn read_body<R: Read + Seek>(r: &mut R, e: &Elem, limit: u64) -> Res<Vec<u8>> {
    if e.size > limit {
        return Err(bad(format!(
            "element 0x{:X} is too large ({} bytes)",
            e.id, e.size
        )));
    }
    r.seek(SeekFrom::Start(e.body()))?;
    let mut buf = vec![0u8; e.size as usize];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Where an element of unknown size ends: at the next Segment-level element.
fn unknown_cluster_end<R: Read + Seek>(r: &mut R, body_start: u64, limit: u64) -> Res<u64> {
    let mut pos = body_start;
    r.seek(SeekFrom::Start(pos))?;
    loop {
        if pos >= limit {
            return Ok(limit);
        }
        let h = match read_header(r) {
            Ok(Some(h)) => h,
            Ok(None) | Err(_) => return Ok(limit),
        };
        if id::is_segment_level(h.id) {
            return Ok(pos);
        }
        let size = h
            .size
            .ok_or_else(|| bad("nested element of unknown size"))?;
        pos += h.hdr_len + size;
        if pos > limit {
            return Ok(limit);
        }
        r.seek(SeekFrom::Start(pos))?;
    }
}

/// Everything we need to know about the file's structure.
pub struct Layout {
    /// Offset of the Segment header.
    pub seg_start: u64,
    /// Offset of the first byte after the Segment header: the origin of every
    /// stored position.
    pub data_start: u64,
    /// End of the Segment (clamped to the file).
    pub data_end: u64,
    pub children: Vec<Elem>,
    /// The file ends early or has junk inside the Segment: fine to read from,
    /// not safe to rewrite.
    pub damaged: Option<String>,
    pub file_len: u64,
}

/// Locates the (single) Segment and lists its children without reading any media.
pub fn scan_file<R: Read + Seek>(r: &mut R, file_len: u64) -> Res<Layout> {
    r.seek(SeekFrom::Start(0))?;
    let mut pos = 0u64;
    let mut first = true;
    let (seg_start, data_start, seg_size) = loop {
        let h = read_header(r)?.ok_or_else(|| bad("no Segment found"))?;
        if first && h.id != id::EBML {
            return Err(bad("not a Matroska file (no EBML header)"));
        }
        first = false;
        if h.id == id::SEGMENT {
            break (pos, pos + h.hdr_len, h.size);
        }
        let size = h
            .size
            .ok_or_else(|| bad("element of unknown size before the Segment"))?;
        pos += h.hdr_len + size;
        if pos > file_len {
            return Err(bad("file is truncated before the Segment"));
        }
        r.seek(SeekFrom::Start(pos))?;
    };

    let mut damaged = None;
    let declared_end = seg_size.map(|s| data_start + s);
    let data_end = match declared_end {
        Some(e) if e > file_len => {
            damaged = Some("the Segment is longer than the file (truncated file)".to_owned());
            file_len
        }
        Some(e) => e,
        None => file_len,
    };

    let mut children = Vec::new();
    let mut p = data_start;
    r.seek(SeekFrom::Start(p))?;
    while p < data_end {
        let h = match read_header(r) {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(e) => {
                damaged.get_or_insert_with(|| format!("{e}"));
                break;
            }
        };
        let (size, unknown) = match h.size {
            Some(s) => (s, false),
            None if h.id == id::CLUSTER => {
                let body = p + h.hdr_len;
                (unknown_cluster_end(r, body, data_end)? - body, true)
            }
            None => {
                return Err(bad(
                    "unsupported: element of unknown size inside the Segment",
                ));
            }
        };
        let e = Elem {
            id: h.id,
            start: p,
            hdr: h.hdr_len,
            size,
            unknown_size: unknown,
        };
        if e.end() > data_end {
            damaged.get_or_insert_with(|| "an element runs past the end of the data".to_owned());
            break;
        }
        children.push(e);
        p = e.end();
        r.seek(SeekFrom::Start(p))?;
    }
    if damaged.is_none() && declared_end.is_some() && p < data_end {
        damaged = Some("unparsable bytes at the end of the Segment".to_owned());
    }

    // A known-size Segment may be followed by other top-level elements, but not
    // by another Segment (chained / multi-segment files are not handled).
    if declared_end.is_some() && data_end < file_len {
        r.seek(SeekFrom::Start(data_end))?;
        let mut q = data_end;
        while let Ok(Some(h)) = read_header(r) {
            if h.id == id::SEGMENT {
                return Err(bad("unsupported: file contains more than one Segment"));
            }
            let Some(size) = h.size else { break };
            q += h.hdr_len + size;
            if q >= file_len || r.seek(SeekFrom::Start(q)).is_err() {
                break;
            }
        }
    }

    Ok(Layout {
        seg_start,
        data_start,
        data_end,
        children,
        damaged,
        file_len,
    })
}

// ------------------------------------------------------------------ CRC-32

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u32; 256] = crc_table();

/// IEEE CRC-32 as used by Matroska's CRC-32 element.
pub struct Crc(u32);

impl Crc {
    pub fn new() -> Self {
        Crc(0xFFFF_FFFF)
    }
    pub fn update(&mut self, data: &[u8]) {
        for b in data {
            self.0 = CRC_TABLE[((self.0 ^ u32::from(*b)) & 0xFF) as usize] ^ (self.0 >> 8);
        }
    }
    pub fn finish(&self) -> u32 {
        !self.0
    }
}

/// `BF 84 xx xx xx xx`
pub fn crc_element(crc: u32) -> Vec<u8> {
    let mut v = vec![id::CRC32 as u8, 0x84];
    v.extend_from_slice(&crc.to_le_bytes());
    v
}

/// Splits a leading CRC-32 child off a master body: `(had_crc, rest)`.
pub fn strip_crc(body: &[u8]) -> (bool, &[u8]) {
    if body.len() >= 6 && body[0] == id::CRC32 as u8 && body[1] == 0x84 {
        (true, &body[6..])
    } else {
        (false, body)
    }
}

/// A master element from encoded children, with a fresh CRC-32 when asked.
pub fn master_bytes(id: u32, children: &[u8], with_crc: bool) -> Vec<u8> {
    if with_crc {
        let mut c = Crc::new();
        c.update(children);
        let mut body = crc_element(c.finish());
        body.extend_from_slice(children);
        element_bytes(id, &body)
    } else {
        element_bytes(id, children)
    }
}

// ------------------------------------------------------------------ pieces

/// A run of output bytes: either literal or copied verbatim from the source file.
#[derive(Debug)]
pub enum Piece {
    Bytes(Vec<u8>),
    Src { start: u64, len: u64 },
}

impl Piece {
    pub fn len(&self) -> u64 {
        match self {
            Piece::Bytes(b) => b.len() as u64,
            Piece::Src { len, .. } => *len,
        }
    }
    pub fn whole(e: &Elem) -> Piece {
        Piece::Src {
            start: e.start,
            len: e.total(),
        }
    }
}

pub fn pieces_len(p: &[Piece]) -> u64 {
    p.iter().map(Piece::len).sum()
}

const COPY_BUF: usize = 1 << 20;

fn for_each_chunk(
    src: &mut File,
    start: u64,
    len: u64,
    f: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    src.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; COPY_BUF.min(len.max(1) as usize)];
    let mut left = len;
    while left > 0 {
        let n = buf.len().min(left as usize);
        src.read_exact(&mut buf[..n])?;
        f(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

pub fn write_pieces<W: Write>(src: &mut File, pieces: &[Piece], w: &mut W) -> io::Result<()> {
    for p in pieces {
        match p {
            Piece::Bytes(b) => w.write_all(b)?,
            Piece::Src { start, len } => {
                for_each_chunk(src, *start, *len, &mut |c| w.write_all(c))?
            }
        }
    }
    Ok(())
}

pub fn crc_pieces(src: &mut File, pieces: &[Piece]) -> io::Result<u32> {
    let mut crc = Crc::new();
    for p in pieces {
        match p {
            Piece::Bytes(b) => crc.update(b),
            Piece::Src { start, len } => for_each_chunk(src, *start, *len, &mut |c| {
                crc.update(c);
                Ok(())
            })?,
        }
    }
    Ok(crc.finish())
}

/// A master element whose children are `children`; the header (and CRC) are new.
pub fn assemble_master(
    src: &mut File,
    id: u32,
    children: Vec<Piece>,
    with_crc: bool,
) -> io::Result<Vec<Piece>> {
    let mut head;
    let body_len = pieces_len(&children) + if with_crc { 6 } else { 0 };
    head = header_bytes(id, body_len);
    if with_crc {
        head.extend_from_slice(&crc_element(crc_pieces(src, &children)?));
    }
    let mut out = Vec::with_capacity(children.len() + 1);
    out.push(Piece::Bytes(head));
    out.extend(children);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vint_roundtrip() {
        for v in [0u64, 1, 126, 127, 128, 16382, 16383, 1 << 20, (1 << 56) - 2] {
            let mut out = Vec::new();
            put_size(&mut out, v, size_len(v));
            let mut hdr = vec![0xEC];
            hdr.extend_from_slice(&out);
            let h = read_header(&mut io::Cursor::new(hdr)).unwrap().unwrap();
            assert_eq!(h.size, Some(v), "value {v}");
        }
        let h = read_header(&mut io::Cursor::new(vec![0xEC, 0xFF]))
            .unwrap()
            .unwrap();
        assert_eq!(h.size, None);
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        let mut c = Crc::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
    }

    #[test]
    fn fixed_width_uint() {
        let e = uint8_element(id::CUE_CLUSTER_POSITION, 0x0102);
        assert_eq!(e, [0xF1, 0x88, 0, 0, 0, 0, 0, 0, 1, 2]);
        assert_eq!(id_bytes(id::SEGMENT), [0x18, 0x53, 0x80, 0x67]);
        assert_eq!(id_bytes(id::CRC32), [0xBF]);
    }
}
