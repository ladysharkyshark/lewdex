//! Which bytes of a file make up its media ID, and hashing them.
//!
//! Only the media payload is hashed, so tag edits (which only ever touch
//! metadata) and renames keep the ID, while a re-encode or remux gets a new one:
//!
//! ```text
//! MP4 / MOV / M4V   body of every top-level `mdat` box, in file order
//! MKV / WebM        every Cluster child except Position, PrevSize, Void and
//!                   CRC-32 (their ID bytes and body; the size field's width is
//!                   the muxer's choice), in file order
//! JPEG              from the first SOS on: every segment except APPn and COM,
//!                   and the entropy-coded data after each SOS; up to EOI
//! PNG               the data of every `IDAT` and `fdAT` (APNG frames) chunk
//! anything else     the whole file
//! ```
//!
//! A file that doesn't parse as its extension says, or that has no payload at
//! all, is hashed whole instead. Read errors are returned, never hidden behind
//! that fallback: a disk error must not turn into a different ID.
//!
//! **What is hashed must not change** for any file that can have an ID today,
//! not even to fix a parser: likes, the log and watch history are kept by ID,
//! and `docs/api.md` promises clients that the IDs they saved stay valid.
//! Hashing a new format by its payload changes the IDs of files hashed whole
//! until then, so it breaks the promise too. (Whether copies should go on
//! sharing an ID is a separate question, #54.)
//!
//! The hash is XXH3-128 over the concatenated payload bytes, with no framing.
//! It tells one's own files apart; it doesn't resist deliberate collisions.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use xxhash_rust::xxh3::Xxh3Default;

use tagpatch::mkv::ebml;

use super::MediaId;
use crate::library::MediaType;
use crate::meta::photo::pngscan::{PNG_SIGNATURE, next_chunk};

/// Bytes read per call while hashing.
const CHUNK: usize = 1 << 20;
/// A JPEG is scanned in memory; anything larger is hashed whole.
const MAX_JPEG: u64 = 512 << 20;

/// The media ID of the file at `path`.
pub fn hash_file(path: &Path) -> io::Result<MediaId> {
    let file = File::open(path)?;
    // Hashing reads a whole library once: read ahead, and don't let it push
    // everything else out of the page cache. Both are only hints.
    let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::Sequential);
    let id = hash(&file, MediaType::of(path));
    let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
    id
}

/// The media ID of `r`, read as `ty`; an unknown or unparsed type is hashed
/// whole.
pub fn hash(r: impl Read + Seek, ty: Option<MediaType>) -> io::Result<MediaId> {
    let mut src = Src::new(r)?;
    let mut sink = Sink::default();
    let parsed = match ty {
        Some(MediaType::Mp4) => mp4(&mut src, &mut sink),
        Some(MediaType::Matroska) => matroska(&mut src, &mut sink),
        Some(MediaType::Jpeg) => jpeg(&mut src, &mut sink),
        Some(MediaType::Png) => png(&mut src, &mut sink),
        _ => Err(Bad::Malformed("hashed whole")),
    };
    match parsed {
        Ok(()) if sink.bytes > 0 => return Ok(sink.finish()),
        Err(Bad::Io(e)) => return Err(e),
        // No payload, or not the format its name says.
        Ok(()) | Err(Bad::Malformed(_)) => {}
    }
    src.seek(0)?;
    let mut whole = Sink::default();
    let len = src.len;
    src.copy(len, &mut whole).map_err(Bad::into_io)?;
    Ok(whole.finish())
}

// ------------------------------------------------------------------ plumbing

enum Bad {
    /// Reading failed; the caller sees this.
    Io(io::Error),
    /// Not the format its name says (or cut short): hash the whole file.
    Malformed(&'static str),
}

impl From<tagpatch::Error> for Bad {
    fn from(e: tagpatch::Error) -> Bad {
        match e {
            tagpatch::Error::Io(e) => e.into(),
            _ => Bad::Malformed("not the format its name says"),
        }
    }
}

impl From<io::Error> for Bad {
    fn from(e: io::Error) -> Bad {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Bad::Malformed("truncated")
        } else {
            Bad::Io(e)
        }
    }
}

impl Bad {
    fn into_io(self) -> io::Error {
        match self {
            Bad::Io(e) => e,
            Bad::Malformed(why) => io::Error::new(io::ErrorKind::UnexpectedEof, why),
        }
    }
}

type Parsed = Result<(), Bad>;

#[derive(Default)]
struct Sink {
    hasher: Xxh3Default,
    bytes: u64,
}

impl Sink {
    fn update(&mut self, b: &[u8]) {
        self.hasher.update(b);
        self.bytes += b.len() as u64;
    }

    fn finish(&self) -> MediaId {
        MediaId::from_u128(self.hasher.digest128())
    }
}

/// A reader that knows its position and length.
struct Src<R> {
    r: BufReader<R>,
    pos: u64,
    len: u64,
    buf: Vec<u8>,
}

impl<R: Read + Seek> Src<R> {
    fn new(mut r: R) -> io::Result<Self> {
        let len = r.seek(SeekFrom::End(0))?;
        r.seek(SeekFrom::Start(0))?;
        Ok(Src {
            r: BufReader::with_capacity(64 << 10, r),
            pos: 0,
            len,
            buf: Vec::new(),
        })
    }

    fn left(&self) -> u64 {
        self.len.saturating_sub(self.pos)
    }

    fn seek(&mut self, to: u64) -> io::Result<()> {
        self.r.seek(SeekFrom::Start(to))?;
        self.pos = to;
        Ok(())
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), Bad> {
        self.r.read_exact(out)?;
        self.pos += out.len() as u64;
        Ok(())
    }

    /// Skips `n` bytes, which must be there.
    fn skip(&mut self, n: u64) -> Parsed {
        if n > self.left() {
            return Err(Bad::Malformed("element runs past the end"));
        }
        let n = i64::try_from(n).map_err(|_| Bad::Malformed("element too large"))?;
        self.r.seek_relative(n)?;
        self.pos = self.pos.saturating_add_signed(n);
        Ok(())
    }

    /// Hashes the next `n` bytes, which must be there.
    fn copy(&mut self, mut n: u64, sink: &mut Sink) -> Parsed {
        if n > self.left() {
            return Err(Bad::Malformed("element runs past the end"));
        }
        if self.buf.is_empty() {
            self.buf = vec![0; CHUNK];
        }
        while n > 0 {
            let want = usize::try_from(n).map_or(CHUNK, |n| n.min(CHUNK));
            let got = match self.r.read(&mut self.buf[..want]) {
                Ok(0) => return Err(Bad::Malformed("truncated")),
                Ok(got) => got,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            sink.update(&self.buf[..got]);
            self.pos += got as u64;
            n -= got as u64;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ MP4

fn mp4<R: Read + Seek>(src: &mut Src<R>, sink: &mut Sink) -> Parsed {
    let boxes = tagpatch::mp4::top_level_boxes(&mut src.r)?;
    for b in boxes.iter().filter(|b| b.typ == *b"mdat") {
        src.seek(b.start + b.header_len)?;
        src.copy(b.size - b.header_len, sink)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ Matroska

fn matroska<R: Read + Seek>(src: &mut Src<R>, sink: &mut Sink) -> Parsed {
    let layout = ebml::scan_file(&mut src.r, src.len)?;
    if let Some(why) = layout.damaged {
        tracing::debug!(%why, "damaged Matroska file is hashed whole");
        return Err(Bad::Malformed("damaged"));
    }
    for c in layout.children.iter().filter(|c| c.id == id::CLUSTER) {
        src.seek(c.body())?;
        // Cluster children, read and hashed in one sequential pass.
        while src.pos < c.end() {
            let head = ebml::read_header(&mut src.r)?.ok_or(Bad::Malformed("truncated"))?;
            src.pos += head.hdr_len;
            let size = head
                .size
                .ok_or(Bad::Malformed("unknown size inside a Cluster"))?;
            if src.pos.saturating_add(size) > c.end() {
                return Err(Bad::Malformed("element runs past its Cluster"));
            }
            match head.id {
                id::POSITION | id::PREV_SIZE | id::VOID | id::CRC32 => src.skip(size)?,
                id => {
                    sink.update(&ebml::id_bytes(id));
                    src.copy(size, sink)?;
                }
            }
        }
    }
    Ok(())
}

/// Cluster children that aren't media (tagpatch names only what it edits).
mod id {
    pub use tagpatch::mkv::ebml::id::{CLUSTER, CRC32, VOID};
    pub const POSITION: u32 = 0xA7;
    pub const PREV_SIZE: u32 = 0xAB;
}

// ------------------------------------------------------------------ JPEG

fn jpeg<R: Read + Seek>(src: &mut Src<R>, sink: &mut Sink) -> Parsed {
    if src.len > MAX_JPEG {
        return Err(Bad::Malformed("too large to scan"));
    }
    let mut data = Vec::new();
    src.r.read_to_end(&mut data)?;
    src.pos = src.len;
    jpeg_bytes(&data, sink)
}

fn jpeg_bytes(data: &[u8], sink: &mut Sink) -> Parsed {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err(Bad::Malformed("not a JPEG"));
    }
    let mut scanning = false;
    let mut i = 2;
    // The next marker; bytes between segments are skipped.
    while let Some(ff) = data
        .get(i..)
        .and_then(|d| d.iter().position(|&b| b == 0xFF))
    {
        i += ff;
        while data.get(i + 1) == Some(&0xFF) {
            i += 1;
        }
        let Some(&marker) = data.get(i + 1) else {
            break;
        };
        match marker {
            0xD9 => break, // EOI
            // Standalone markers outside a scan, and a stray 0xFF00.
            0x00 | 0x01 | 0xD0..=0xD8 => {
                i += 2;
                continue;
            }
            _ => {}
        }
        let len = match data.get(i + 2..i + 4) {
            Some(&[a, b]) => usize::from(u16::from_be_bytes([a, b])),
            _ if scanning => break,
            _ => return Err(Bad::Malformed("truncated")),
        };
        let Some(segment) = data.get(i..i + 2 + len).filter(|_| len >= 2) else {
            if scanning {
                break; // cut short after the image started: hash what's there
            }
            return Err(Bad::Malformed("truncated"));
        };
        scanning |= marker == 0xDA;
        if scanning && !matches!(marker, 0xE0..=0xEF | 0xFE) {
            sink.update(segment);
        }
        i += segment.len();
        if marker == 0xDA {
            let scan = entropy_coded(data.get(i..).unwrap_or_default());
            sink.update(scan);
            i += scan.len();
        }
    }
    if !scanning {
        return Err(Bad::Malformed("no scan"));
    }
    Ok(())
}

/// The entropy-coded data at the start of `data`: up to the first 0xFF that
/// starts a marker (not a stuffed 0xFF00, a restart marker or a fill byte).
fn entropy_coded(data: &[u8]) -> &[u8] {
    let mut k = 0;
    while let Some(ff) = data
        .get(k..)
        .and_then(|d| d.iter().position(|&b| b == 0xFF))
    {
        k += ff;
        match data.get(k + 1) {
            Some(0x00 | 0xD0..=0xD7) => k += 2,
            Some(0xFF) => k += 1,
            _ => return data.get(..k).unwrap_or(data),
        }
    }
    data
}

// ------------------------------------------------------------------ PNG

fn png<R: Read + Seek>(src: &mut Src<R>, sink: &mut Sink) -> Parsed {
    let mut sig = [0u8; 8];
    src.read_exact(&mut sig)?;
    if sig != PNG_SIGNATURE {
        return Err(Bad::Malformed("not a PNG"));
    }
    // A missing IEND is tolerated; a chunk cut short is not.
    while let Some((kind, len)) = next_chunk(&mut src.r)? {
        src.pos += 8;
        match &kind {
            b"IDAT" | b"fdAT" => src.copy(len, sink)?,
            _ => src.skip(len)?,
        }
        src.skip(4)?; // CRC
    }
    Ok(())
}
