//! Read-only helpers for MP4 headers: find `ftyp` / `moov` without touching media
//! data, and walk the boxes of an in-memory payload.

use std::io::{Read, Seek, SeekFrom};

use crate::{Result, malformed};

/// The header boxes of a file, each complete (header included).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderBoxes {
    /// `ftyp`; empty when the file has none (or a larger one than allowed).
    pub ftyp: Vec<u8>,
    pub moov: Vec<u8>,
}

/// Walks top-level box headers, seeking over everything but `ftyp` and `moov`,
/// and reads those two. Stops at `moov`, so whatever follows it is not checked.
/// `ftyp` larger than `max_ftyp` is ignored; `moov` larger than `max_moov`, or
/// running past the end of the file, is an error.
pub fn header_boxes<R: Read + Seek + ?Sized>(
    file: &mut R,
    max_ftyp: u64,
    max_moov: u64,
) -> Result<HeaderBoxes> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut ftyp = Vec::new();
    let mut pos = 0u64;
    while len - pos >= 8 {
        file.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let name = [head[4], head[5], head[6], head[7]];
        let mut header_len = 8u64;
        if size == 1 {
            if len - pos < 16 {
                return Err(malformed(format!("truncated box header at offset {pos}")));
            }
            file.read_exact(&mut head[8..16])?;
            size = u64::from_be_bytes([
                head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
            ]);
            header_len = 16;
        } else if size == 0 {
            size = len - pos; // extends to the end of the file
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
    let mut v = vec![0; n];
    file.read_exact(&mut v)?;
    Ok(v)
}

/// Children of a box payload as `(fourcc, payload)`, stopping at the first
/// malformed header. Handles 32- and 64-bit sizes and size 0 ("to the end").
pub fn children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let name = [rest[4], rest[5], rest[6], rest[7]];
        let (hl, size) = match size {
            0 => (8, rest.len()),
            1 if rest.len() >= 16 => {
                let big = u64::from_be_bytes([
                    rest[8], rest[9], rest[10], rest[11], rest[12], rest[13], rest[14], rest[15],
                ]);
                (16, usize::try_from(big).ok()?)
            }
            1 => return None,
            n => (8, n),
        };
        if size < hl || size > rest.len() {
            return None;
        }
        let payload = &rest[hl..size];
        rest = &rest[size..];
        Some((name, payload))
    })
}

/// The payload of the first child named `name`.
pub fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    children(data).find(|(n, _)| n == name).map(|(_, p)| p)
}
