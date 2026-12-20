//! Read-only helpers for MP4 headers: find `ftyp` / `moov` without touching media
//! data, and walk the boxes of an in-memory payload.

use std::io::{Read, Seek, SeekFrom};

use crate::{Result, malformed};

/// The header boxes of a file, each complete (header included).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderBoxes {
    /// `ftyp`; empty when the file has none (or a larger one than allowed).
    pub ftyp: Vec<u8>,
    /// `moov`.
    pub moov: Vec<u8>,
}

/// Walks top-level box headers, seeking over everything but `ftyp` and `moov`,
/// and reads those two. Stops at `moov`, so whatever follows it is not checked.
/// `ftyp` larger than `max_ftyp` is ignored; `moov` larger than `max_moov`, or
/// running past the end of the file, is an error.
///
/// # Errors
///
/// [`Error::Io`](crate::Error::Io) if reading fails, and
/// [`Error::Malformed`](crate::Error::Malformed) if no `moov` is found, it is
/// larger than `max_moov` or truncated, or a box header before it is corrupt.
pub fn header_boxes<R: Read + Seek + ?Sized>(
    file: &mut R,
    max_ftyp: u64,
    max_moov: u64,
) -> Result<HeaderBoxes> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut ftyp = Vec::new();
    let mut pos = 0u64;
    // `pos < len` after the first box: it only advances to an end inside the file.
    while len.saturating_sub(pos) >= 8 {
        let h = read_header(file, pos, len.saturating_sub(pos))?;
        let end = pos.saturating_add(h.size);
        match &h.typ {
            b"ftyp" if h.size <= max_ftyp && ftyp.is_empty() && end <= len => {
                ftyp = read_range(file, pos, h.size)?;
            }
            b"moov" => {
                // A truncated moov is unusable; do not pretend otherwise.
                if h.size > max_moov || end > len {
                    return Err(malformed("moov box is truncated or too large"));
                }
                let moov = read_range(file, pos, h.size)?;
                return Ok(HeaderBoxes { ftyp, moov });
            }
            _ => {}
        }
        if end >= len {
            break;
        }
        pos = end;
    }
    Err(malformed("not an MP4 file (no moov box)"))
}

fn read_range<R: Read + Seek + ?Sized>(file: &mut R, pos: u64, size: u64) -> Result<Vec<u8>> {
    let n = usize::try_from(size).map_err(|_| malformed("box too large for memory"))?;
    file.seek(SeekFrom::Start(pos))?;
    let mut v = crate::zeroed(n)?;
    file.read_exact(&mut v)?;
    Ok(v)
}

/// A decoded box header.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Header {
    pub typ: [u8; 4],
    /// 8, or 16 with a 64-bit size.
    pub len: u64,
    /// Total size, header included. May exceed the room the box has.
    pub size: u64,
}

/// The one box header decoder: the header at the start of `b`, for a box that
/// has `room` bytes up to the end of its parent (or of the file). A size field
/// of 0 means "to the end", that is `room`.
///
/// # Errors
///
/// [`Error::Malformed`](crate::Error::Malformed) if `b` is too short for the
/// header or the size is smaller than the header.
pub(crate) fn box_header(b: &[u8], room: u64) -> Result<Header> {
    let truncated = || malformed("truncated box header");
    let (&[s0, s1, s2, s3, t0, t1, t2, t3], rest) =
        b.split_first_chunk::<8>().ok_or_else(truncated)?;
    let (len, size) = match u32::from_be_bytes([s0, s1, s2, s3]) {
        0 => (8, room),
        1 => (
            16,
            u64::from_be_bytes(*rest.first_chunk::<8>().ok_or_else(truncated)?),
        ),
        n => (8, u64::from(n)),
    };
    if size < len {
        return Err(malformed("box smaller than its own header"));
    }
    Ok(Header {
        typ: [t0, t1, t2, t3],
        len,
        size,
    })
}

/// [`box_header`] of the box at `pos` in a file, which has `left` bytes from there.
pub(crate) fn read_header<R: Read + Seek + ?Sized>(
    f: &mut R,
    pos: u64,
    left: u64,
) -> Result<Header> {
    let mut h = [0u8; 16];
    let n = usize::try_from(left.min(16)).unwrap_or(16);
    let h = h.get_mut(..n).unwrap_or_default();
    f.seek(SeekFrom::Start(pos))?;
    f.read_exact(h)?;
    box_header(h, left)
}

/// Children of a box payload as `(fourcc, payload)`, stopping at the first
/// malformed header. Handles 32- and 64-bit sizes and size 0 ("to the end").
///
/// `data` is the payload of a container box. For a full box such as `meta`,
/// skip its four bytes of version and flags first.
pub fn children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let h = box_header(rest, u64::try_from(rest.len()).ok()?).ok()?;
        let (len, size) = (usize::try_from(h.len).ok()?, usize::try_from(h.size).ok()?);
        let payload = rest.get(len..size)?;
        rest = rest.get(size..)?;
        Some((h.typ, payload))
    })
}

/// The payload of the first child named `name`.
pub fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    children(data).find(|(n, _)| n == name).map(|(_, p)| p)
}
