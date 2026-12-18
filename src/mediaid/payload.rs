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
//! The hash is XXH3-128 over the concatenated payload bytes, with no framing.
//! It tells one's own files apart; it doesn't resist deliberate collisions.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use xxhash_rust::xxh3::Xxh3Default;

use super::MediaId;

/// Bytes read per call while hashing.
const CHUNK: usize = 1 << 20;
/// A JPEG is scanned in memory; anything larger is hashed whole.
const MAX_JPEG: u64 = 512 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Mp4,
    Matroska,
    Jpeg,
    Png,
    /// No payload parser: the whole file.
    Whole,
}

impl Format {
    /// By extension, like the rest of the app.
    pub fn of(path: &Path) -> Format {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("mp4" | "m4v" | "mov") => Format::Mp4,
            Some("mkv" | "webm") => Format::Matroska,
            Some("jpg" | "jpeg") => Format::Jpeg,
            Some("png") => Format::Png,
            _ => Format::Whole,
        }
    }
}

/// The media ID of the file at `path`.
pub fn hash_file(path: &Path) -> io::Result<MediaId> {
    let file = File::open(path)?;
    // Hashing reads a whole library once: read ahead, and don't let it push
    // everything else out of the page cache. Both are only hints.
    let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::Sequential);
    let id = hash(&file, Format::of(path));
    let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
    id
}

/// The media ID of `r`, read as `format`.
pub fn hash(r: impl Read + Seek, format: Format) -> io::Result<MediaId> {
    let mut src = Src::new(r)?;
    let mut sink = Sink::default();
    let parsed = match format {
        Format::Mp4 => mp4(&mut src, &mut sink),
        Format::Matroska => matroska(&mut src, &mut sink),
        Format::Jpeg => jpeg(&mut src, &mut sink),
        Format::Png => png(&mut src, &mut sink),
        Format::Whole => Err(Bad::Malformed("hashed whole")),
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

    fn byte(&mut self) -> Result<u8, Bad> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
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
    while src.left() >= 8 {
        let start = src.pos;
        let mut head = [0u8; 8];
        src.read_exact(&mut head)?;
        let [a, b, c, d, t0, t1, t2, t3] = head;
        let size = match u32::from_be_bytes([a, b, c, d]) {
            // Runs to the end of the file.
            0 => src.len - start,
            1 => {
                let mut large = [0u8; 8];
                src.read_exact(&mut large)?;
                u64::from_be_bytes(large)
            }
            n => u64::from(n),
        };
        let header = src.pos - start;
        if size < header || size > src.len - start {
            return Err(Bad::Malformed("bad box size"));
        }
        let body = size - header;
        if [t0, t1, t2, t3] == *b"mdat" {
            src.copy(body, sink)?;
        } else {
            src.skip(body)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ Matroska

mod ebml_id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const POSITION: u32 = 0xA7;
    pub const PREV_SIZE: u32 = 0xAB;
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;
    /// Everything a Cluster may hold. An unknown-size Cluster ends at the
    /// first element that isn't one of these.
    pub const CLUSTER_CHILDREN: [u32; 9] = [
        0xE7,   // Timestamp
        0x5854, // SilentTracks
        POSITION, PREV_SIZE, 0xA3, // SimpleBlock
        0xA0, // BlockGroup
        0xAF, // EncryptedBlock
        VOID, CRC32,
    ];
}

/// An element header: its ID (with the length marker, as written), the ID's
/// width, and the body size (`None`: unknown).
struct Head {
    id: u32,
    id_len: usize,
    size: Option<u64>,
}

fn ebml_head<R: Read + Seek>(src: &mut Src<R>) -> Result<Head, Bad> {
    let first = src.byte()?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err(Bad::Malformed("bad EBML ID"));
    }
    let mut id = u32::from(first);
    for _ in 1..id_len {
        id = (id << 8) | u32::from(src.byte()?);
    }
    let first = src.byte()?;
    let size_len = first.leading_zeros() as usize + 1;
    if size_len > 8 {
        return Err(Bad::Malformed("bad EBML size"));
    }
    // The marker bit cleared.
    let mut size = u64::from(first) & (0xFF >> size_len);
    let mut all_ones = size == 0xFF >> size_len;
    for _ in 1..size_len {
        let b = src.byte()?;
        all_ones &= b == 0xFF;
        size = (size << 8) | u64::from(b);
    }
    Ok(Head {
        id,
        id_len,
        size: (!all_ones).then_some(size),
    })
}

fn matroska<R: Read + Seek>(src: &mut Src<R>, sink: &mut Sink) -> Parsed {
    let mut segments = 0;
    while src.left() > 0 {
        let start = src.pos;
        let head = match ebml_head(src) {
            Ok(head) => head,
            // Junk after the last Segment isn't part of the file's media.
            Err(Bad::Malformed(_)) if segments > 0 => break,
            Err(e) => return Err(e),
        };
        match (head.id, head.size) {
            (ebml_id::EBML, Some(size)) => src.skip(size)?,
            (ebml_id::SEGMENT, size) => {
                let end = size.map_or(src.len, |s| src.pos.saturating_add(s));
                if end > src.len {
                    return Err(Bad::Malformed("Segment runs past the end"));
                }
                segment(src, end, sink)?;
                segments += 1;
            }
            _ if segments > 0 => {
                src.seek(start)?;
                break;
            }
            _ => return Err(Bad::Malformed("not Matroska")),
        }
    }
    if segments == 0 {
        return Err(Bad::Malformed("no Segment"));
    }
    Ok(())
}

fn segment<R: Read + Seek>(src: &mut Src<R>, end: u64, sink: &mut Sink) -> Parsed {
    while src.pos < end {
        let head = ebml_head(src)?;
        match (head.id, head.size) {
            (ebml_id::CLUSTER, size) => {
                let cluster_end = match size {
                    Some(s) => src.pos.saturating_add(s),
                    None => end,
                };
                if cluster_end > end {
                    return Err(Bad::Malformed("Cluster runs past its Segment"));
                }
                cluster(src, cluster_end, size.is_none(), sink)?;
            }
            (_, Some(size)) => src.skip(size)?,
            (_, None) => return Err(Bad::Malformed("unknown size outside a Cluster")),
        }
    }
    if src.pos > end {
        return Err(Bad::Malformed("element runs past its Segment"));
    }
    Ok(())
}

fn cluster<R: Read + Seek>(src: &mut Src<R>, end: u64, open: bool, sink: &mut Sink) -> Parsed {
    while src.pos < end {
        let start = src.pos;
        let head = ebml_head(src)?;
        if open && !ebml_id::CLUSTER_CHILDREN.contains(&head.id) {
            // The next Cluster (or Cues, Tags...): this one is over.
            src.seek(start)?;
            return Ok(());
        }
        let size = head
            .size
            .ok_or(Bad::Malformed("unknown size inside a Cluster"))?;
        if src.pos.saturating_add(size) > end {
            return Err(Bad::Malformed("element runs past its Cluster"));
        }
        match head.id {
            ebml_id::POSITION | ebml_id::PREV_SIZE | ebml_id::VOID | ebml_id::CRC32 => {
                src.skip(size)?;
            }
            id => {
                let bytes = id.to_be_bytes();
                sink.update(bytes.get(4 - head.id_len..).unwrap_or(&bytes));
                src.copy(size, sink)?;
            }
        }
    }
    Ok(())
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
    if sig != *b"\x89PNG\r\n\x1a\n" {
        return Err(Bad::Malformed("not a PNG"));
    }
    // A missing IEND is tolerated; a chunk cut short is not.
    while src.left() > 0 {
        let mut head = [0u8; 8];
        src.read_exact(&mut head)?;
        let [a, b, c, d, t0, t1, t2, t3] = head;
        let len = u64::from(u32::from_be_bytes([a, b, c, d]));
        match &[t0, t1, t2, t3] {
            b"IEND" => break,
            b"IDAT" | b"fdAT" => src.copy(len, sink)?,
            _ => src.skip(len)?,
        }
        src.skip(4)?; // CRC
    }
    Ok(())
}
