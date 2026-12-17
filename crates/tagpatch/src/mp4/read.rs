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
        file.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        let [s0, s1, s2, s3, n0, n1, n2, n3] = head;
        let mut size = u64::from(u32::from_be_bytes([s0, s1, s2, s3]));
        let name = [n0, n1, n2, n3];
        let mut header_len = 8u64;
        if size == 1 {
            if len.saturating_sub(pos) < 16 {
                return Err(malformed(format!("truncated box header at offset {pos}")));
            }
            let mut large = [0u8; 8];
            file.read_exact(&mut large)?;
            size = u64::from_be_bytes(large);
            header_len = 16;
        } else if size == 0 {
            size = len.saturating_sub(pos); // extends to the end of the file
        }
        if size < header_len {
            return Err(malformed(format!("corrupt box size at offset {pos}")));
        }
        let end = pos.saturating_add(size);
        match &name {
            b"ftyp" if size <= max_ftyp && ftyp.is_empty() && end <= len => {
                ftyp = read_range(file, pos, size)?;
            }
            b"moov" => {
                // A truncated moov is unusable; do not pretend otherwise.
                if size > max_moov || end > len {
                    return Err(malformed("moov box is truncated or too large"));
                }
                let moov = read_range(file, pos, size)?;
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

/// Children of a box payload as `(fourcc, payload)`, stopping at the first
/// malformed header. Handles 32- and 64-bit sizes and size 0 ("to the end").
///
/// `data` is the payload of a container box. For a full box such as `meta`,
/// skip its four bytes of version and flags first.
pub fn children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }
        let (head, after) = rest.split_first_chunk::<8>()?;
        let [s0, s1, s2, s3, n0, n1, n2, n3] = *head;
        let name = [n0, n1, n2, n3];
        let (hl, size) = match u32::from_be_bytes([s0, s1, s2, s3]) {
            0 => (8, rest.len()),
            1 => {
                let big = after.first_chunk::<8>()?;
                (16, usize::try_from(u64::from_be_bytes(*big)).ok()?)
            }
            n => (8, usize::try_from(n).ok()?),
        };
        if size < hl {
            return None;
        }
        let payload = rest.get(hl..size)?;
        rest = rest.get(size..)?;
        Some((name, payload))
    })
}

/// The payload of the first child named `name`.
pub fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    children(data).find(|(n, _)| n == name).map(|(_, p)| p)
}
