//! Low-level EBML plumbing: element headers, a header-only scanner (media data is
//! never read, only skipped), CRC-32 and helpers to encode elements.
//!
//! Positions are always absolute file offsets (`u64`) unless a name says `rel`
//! (relative to the first byte after the Segment header, as Matroska stores them).

use std::io::{self, Read, Seek, SeekFrom};

use crate::plan::{Piece, for_each_chunk, pieces_len};
use crate::{Error, MAX_CHILDREN, Result as Res, add, range, unsupported, zeroed};

pub(crate) fn bad(msg: impl Into<String>) -> Error {
    Error::Malformed(msg.into())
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

// Saturating: an element that would end past u64::MAX ends at u64::MAX, which
// lies outside every file and buffer and so fails the bounds checks that follow.
impl Elem {
    pub fn body(&self) -> u64 {
        self.start.saturating_add(self.hdr)
    }
    pub fn end(&self) -> u64 {
        self.body().saturating_add(self.size)
    }
    pub fn total(&self) -> u64 {
        self.hdr.saturating_add(self.size)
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
            Ok(_) => return Ok(Some(u8::from_be_bytes(b))),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The largest value of a `len`-byte size field (1..=8 bytes, 7 value bits
/// each); the all-ones pattern means "unknown size".
fn all_ones(len: usize) -> u64 {
    let bits = u32::try_from(len).unwrap_or(8).min(8).saturating_mul(7);
    u64::MAX
        .checked_shr(64u32.saturating_sub(bits))
        .unwrap_or(0)
}

/// Reads an element header. `Ok(None)` is a clean end of input.
pub fn read_header<R: Read + ?Sized>(r: &mut R) -> Res<Option<RawHeader>> {
    let Some(first) = read_byte(r)? else {
        return Ok(None);
    };
    // The number of leading zero bits is the number of bytes that follow.
    let id_extra = first.leading_zeros();
    if id_extra > 3 {
        return Err(bad("invalid element ID"));
    }
    let mut id = u32::from(first);
    for _ in 0..id_extra {
        let b = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
        id = (id << 8) | u32::from(b);
    }
    let first = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
    if first == 0 {
        return Err(bad("invalid element size"));
    }
    let size_extra = first.leading_zeros(); // 0..=7
    let mut v = u64::from(first & 0x7Fu8.checked_shr(size_extra).unwrap_or(0));
    for _ in 0..size_extra {
        let b = read_byte(r)?.ok_or_else(|| bad("truncated element header"))?;
        v = (v << 8) | u64::from(b);
    }
    let size_len = usize::try_from(size_extra).unwrap_or(7).saturating_add(1);
    let id_len = u64::from(id_extra).saturating_add(1);
    Ok(Some(RawHeader {
        id,
        hdr_len: id_len.saturating_add(size_len as u64),
        size: (v != all_ones(size_len)).then_some(v),
    }))
}

/// Big-endian ID bytes without leading zero bytes.
pub fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count().min(3);
    b.iter().skip(skip).copied().collect()
}

/// Number of bytes of the shortest size field that can hold `v` (the all-ones
/// pattern is "unknown", so it is not usable as a value).
pub fn size_len(v: u64) -> usize {
    (1..=8).find(|n| v < all_ones(*n)).unwrap_or(8)
}

/// Appends `v` as a size field of exactly `len` bytes. Fails if `len` is not
/// 1..=8 or `v` does not fit in it.
pub fn put_size(out: &mut Vec<u8>, v: u64, len: usize) -> Res<()> {
    if !(1..=8).contains(&len) || v >= all_ones(len) {
        return Err(unsupported(format!(
            "{v} does not fit a {len}-byte size field"
        )));
    }
    let mut field: Vec<u8> = v
        .to_be_bytes()
        .into_iter()
        .skip(8usize.saturating_sub(len))
        .collect();
    if let Some(b) = field.first_mut() {
        // the length marker: bit `8 - len` of the first byte
        *b |= 0x80u8
            .checked_shr(u32::try_from(len.saturating_sub(1)).unwrap_or(0))
            .unwrap_or(0);
    }
    out.extend_from_slice(&field);
    Ok(())
}

/// A Void element that is exactly `total` bytes long (`total >= 2`).
pub fn void_bytes(total: u64) -> Res<Vec<u8>> {
    let fits = |sl: usize| {
        total
            .checked_sub(1)
            .and_then(|t| t.checked_sub(sl as u64))
            .filter(|body| *body < all_ones(sl))
            .map(|body| (sl, body))
    };
    let (sl, body) = (1..=8)
        .find_map(fits)
        .ok_or_else(|| unsupported(format!("cannot make a {total}-byte Void element")))?;
    let total = usize::try_from(total).map_err(|_| unsupported("Void element too large"))?;
    let mut out = zeroed(total)?;
    let mut head = id_bytes(id::VOID);
    put_size(&mut head, body, sl)?;
    out.get_mut(..head.len())
        .ok_or_else(|| unsupported("Void element too small"))?
        .copy_from_slice(&head);
    Ok(out)
}

/// Element header with the shortest size field.
pub fn header_bytes(id: u32, size: u64) -> Res<Vec<u8>> {
    let mut out = id_bytes(id);
    put_size(&mut out, size, size_len(size))?;
    Ok(out)
}

/// A complete element from an ID and an already encoded body.
pub fn element_bytes(id: u32, body: &[u8]) -> Res<Vec<u8>> {
    let mut out = header_bytes(id, body.len() as u64)?;
    out.extend_from_slice(body);
    Ok(out)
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
    let text = b.split(|x| *x == 0).next().unwrap_or(b);
    String::from_utf8_lossy(text).into_owned()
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
        if out.len() == MAX_CHILDREN {
            return Err(Error::Unsupported("too many child elements".into()));
        }
        out.push(e);
        pos = e.end();
        skip(r, size)?;
    }
    Ok(out)
}

/// Children of an in-memory body, with offsets relative to the slice.
pub fn scan_slice(body: &[u8]) -> Res<Vec<Elem>> {
    scan_known(&mut io::Cursor::new(body), 0, body.len() as u64)
}

/// The slice holding one scanned element's body (an error if `e` does not
/// lie inside `buf`).
pub fn body_of<'a>(buf: &'a [u8], e: &Elem) -> Res<&'a [u8]> {
    range(buf, e.body(), e.end())
}

/// The slice holding one scanned element, header included.
pub fn whole_of<'a>(buf: &'a [u8], e: &Elem) -> Res<&'a [u8]> {
    range(buf, e.start, e.end())
}

/// First child with this ID in an in-memory body.
pub fn find_child(body: &[u8], want: u32) -> Option<&[u8]> {
    let kids = scan_slice(body).ok()?;
    let e = kids.iter().find(|e| e.id == want)?;
    body_of(body, e).ok()
}

/// Reads one element body from a file (refusing absurd sizes).
pub fn read_body<R: Read + Seek>(r: &mut R, e: &Elem, limit: u64) -> Res<Vec<u8>> {
    if e.size > limit {
        return Err(bad(format!(
            "element 0x{:X} is too large ({} bytes)",
            e.id, e.size
        )));
    }
    let n = usize::try_from(e.size).map_err(|_| bad("element too large for memory"))?;
    r.seek(SeekFrom::Start(e.body()))?;
    let mut buf = zeroed(n)?;
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Skips `n` bytes forward from the current position (just after a header).
/// `seek_relative` lets a buffered reader keep what it has already read, so
/// walking many small elements costs no system call per element.
fn skip<R: Seek + ?Sized>(r: &mut R, n: u64) -> io::Result<()> {
    match i64::try_from(n) {
        Ok(d) => r.seek_relative(d),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "element size out of range",
        )),
    }
}

/// Where an element of unknown size ends: at the next Segment-level element.
fn unknown_cluster_end<R: Read + Seek>(r: &mut R, body_start: u64, limit: u64) -> Res<u64> {
    let mut pos = body_start;
    r.seek(SeekFrom::Start(pos))?;
    loop {
        if pos >= limit {
            return Ok(limit);
        }
        let Ok(Some(h)) = read_header(r) else {
            return Ok(limit);
        };
        if id::is_segment_level(h.id) {
            return Ok(pos);
        }
        let size = h
            .size
            .ok_or_else(|| bad("nested element of unknown size"))?;
        pos = pos.saturating_add(h.hdr_len).saturating_add(size);
        if pos > limit {
            return Ok(limit);
        }
        skip(r, size)?;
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
            break (pos, add(pos, h.hdr_len)?, h.size);
        }
        let size = h
            .size
            .ok_or_else(|| bad("element of unknown size before the Segment"))?;
        pos = pos.saturating_add(h.hdr_len).saturating_add(size);
        if pos > file_len {
            return Err(bad("file is truncated before the Segment"));
        }
        skip(r, size)?;
    };

    let mut damaged = None;
    let declared_end = seg_size.map(|s| data_start.saturating_add(s));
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
                let body = p.saturating_add(h.hdr_len);
                match unknown_cluster_end(r, body, data_end)?.checked_sub(body) {
                    Some(size) => (size, true),
                    None => {
                        // the header itself runs past the end of the Segment
                        damaged.get_or_insert_with(|| "a Cluster header is cut off".to_owned());
                        break;
                    }
                }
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
        if children.len() == MAX_CHILDREN {
            return Err(Error::Unsupported(
                "too many elements in the Segment".into(),
            ));
        }
        children.push(e);
        p = e.end();
        if unknown {
            // `unknown_cluster_end` read ahead; go back to an absolute position.
            r.seek(SeekFrom::Start(p))?;
        } else {
            skip(r, size)?;
        }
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
            q = q.saturating_add(h.hdr_len).saturating_add(size);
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

/// IEEE CRC-32 as used by Matroska's CRC-32 element (the zlib polynomial;
/// `crc32fast` picks a SIMD implementation where the CPU has one).
#[derive(Debug, Clone, Default)]
pub struct Crc(crc32fast::Hasher);

impl Crc {
    pub fn new() -> Self {
        Crc(crc32fast::Hasher::new())
    }
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }
    pub fn finish(&self) -> u32 {
        self.0.clone().finalize()
    }
}

/// `BF 84 xx xx xx xx`.
pub fn crc_element(crc: u32) -> Vec<u8> {
    let mut v = vec![id::CRC32 as u8, 0x84];
    v.extend_from_slice(&crc.to_le_bytes());
    v
}

/// Splits a leading CRC-32 child off a master body: `(had_crc, rest)`.
pub fn strip_crc(body: &[u8]) -> (bool, &[u8]) {
    match body {
        [0xBF, 0x84, _, _, _, _, rest @ ..] => (true, rest),
        _ => (false, body),
    }
}

/// A master element from encoded children, with a fresh CRC-32 when asked.
pub fn master_bytes(id: u32, children: &[u8], with_crc: bool) -> Res<Vec<u8>> {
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

/// The whole of a scanned element, as a source range.
pub(crate) fn whole(e: &Elem) -> Piece {
    Piece::Src {
        start: e.start,
        len: e.total(),
    }
}

/// CRC-32 of the bytes `pieces` stand for.
pub(crate) fn crc_pieces<R: Read + Seek + ?Sized>(src: &mut R, pieces: &[Piece]) -> Res<u32> {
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
pub(crate) fn assemble_master<R: Read + Seek + ?Sized>(
    src: &mut R,
    id: u32,
    children: Vec<Piece>,
    with_crc: bool,
) -> Res<Vec<Piece>> {
    let body_len = add(pieces_len(&children)?, if with_crc { 6 } else { 0 })?;
    let mut head = header_bytes(id, body_len)?;
    if with_crc {
        head.extend_from_slice(&crc_element(crc_pieces(src, &children)?));
    }
    let mut out = Vec::with_capacity(children.len().saturating_add(1));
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
            put_size(&mut out, v, size_len(v)).unwrap();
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
