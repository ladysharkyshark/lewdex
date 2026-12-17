//! Test support: builders for small synthetic MP4 and Matroska files, minimal
//! independent readers to check the output, and plan execution helpers.
//!
//! The readers here are written separately from the crate's own parsers on
//! purpose: a test that checks the writer with the writer's own reader would
//! not catch a bug they share.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::io::Cursor;

use tagpatch::Plan;

// ------------------------------------------------------------------ plans

/// The output of `plan` for `src`, streamed.
pub fn rewrite(plan: &Plan, src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    plan.write_to(&mut Cursor::new(src), &mut out).unwrap();
    assert_eq!(out.len() as u64, plan.len());
    out
}

/// The output of an in-place `plan`, made the way a caller patches a copy.
pub fn patch(plan: &Plan, src: &[u8]) -> Vec<u8> {
    assert!(plan.is_in_place());
    let mut out = src.to_vec();
    let len = usize::try_from(plan.len()).unwrap();
    out.resize(len.max(out.len()), 0);
    for (off, bytes) in plan.patches() {
        let off = usize::try_from(off).unwrap();
        out[off..off + bytes.len()].copy_from_slice(bytes);
    }
    out.truncate(len);
    out
}

/// Executes `plan` both ways when it is in place (they must agree) and returns
/// the output.
pub fn apply(plan: &Plan, src: &[u8]) -> Vec<u8> {
    let out = rewrite(plan, src);
    if plan.is_in_place() {
        assert_eq!(patch(plan, src), out, "patching and streaming disagree");
    }
    out
}

/// A small deterministic generator (xorshift64*), so robustness tests are
/// reproducible without a dependency.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }
}

/// `src` with a few random bytes changed, inserted or removed.
pub fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut v = src.to_vec();
    for _ in 0..1 + rng.below(4) {
        if v.is_empty() {
            break;
        }
        let at = rng.below(v.len());
        match rng.below(6) {
            0 => v[at] = 0xFF,
            1 => v[at] = 0x00,
            2 => v[at] ^= 1 << rng.below(8),
            3 => v.truncate(at),
            4 => {
                v.remove(at);
            }
            _ => v.insert(at, u8::try_from(rng.below(256)).unwrap()),
        }
    }
    v
}

// ------------------------------------------------------------------ MP4

pub fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = u32::try_from(body.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    v
}

/// A "full box": version/flags, then `body`.
pub fn fbx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 4];
    b.extend_from_slice(body);
    bx(typ, &b)
}

/// A box with a 64-bit size field.
pub fn bx64(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = 1u32.to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(&u64::try_from(body.len() + 16).unwrap().to_be_bytes());
    v.extend_from_slice(body);
    v
}

pub fn data_atom(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = kind.to_be_bytes().to_vec();
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(payload);
    bx(b"data", &b)
}

/// An `ilst` item: a four-character key (each char one Latin-1 byte) or
/// `----:mean:name`, with text values.
pub fn item(key: &str, values: &[&str]) -> Vec<u8> {
    let datas: Vec<u8> = values
        .iter()
        .flat_map(|v| data_atom(1, v.as_bytes()))
        .collect();
    raw_item(key, &datas)
}

pub fn raw_item(key: &str, datas: &[u8]) -> Vec<u8> {
    if let Some(rest) = key.strip_prefix("----:") {
        let (mean, name) = rest.split_once(':').unwrap();
        let mut b = fbx(b"mean", mean.as_bytes());
        b.extend(fbx(b"name", name.as_bytes()));
        b.extend_from_slice(datas);
        bx(b"----", &b)
    } else {
        let typ: Vec<u8> = key
            .chars()
            .map(|c| u8::try_from(u32::from(c)).unwrap())
            .collect();
        bx(&typ.try_into().unwrap(), datas)
    }
}

#[derive(Clone, Debug)]
pub struct Mp4Spec {
    /// `moov` before `mdat`.
    pub faststart: bool,
    /// Encoded `ilst` items; `None` means no `udta` at all.
    pub items: Option<Vec<Vec<u8>>>,
    /// Size of a `free` box right after `ilst` (0 = none).
    pub pad: usize,
    /// Chunk offsets as `co64` instead of `stco`.
    pub co64: bool,
    /// Number of chunks (each a 16-byte marker in `mdat`).
    pub chunks: usize,
    /// Extra bytes of filler between chunks in `mdat`.
    pub gap: usize,
    /// Boxes appended after everything else (e.g. `moof`).
    pub trailer: Vec<u8>,
    /// A `meta` box without version/flags (QuickTime style).
    pub quicktime_meta: bool,
}

impl Default for Mp4Spec {
    fn default() -> Self {
        Mp4Spec {
            faststart: true,
            items: Some(vec![item("©nam", &["Old"]), item("©ART", &["Someone"])]),
            pad: 0,
            co64: false,
            chunks: 6,
            gap: 3000,
            trailer: Vec::new(),
            quicktime_meta: false,
        }
    }
}

pub fn mvhd() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&[0; 8]); // creation, modification
    b.extend_from_slice(&1000u32.to_be_bytes()); // timescale
    b.extend_from_slice(&5000u32.to_be_bytes()); // duration
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
    b.extend_from_slice(&[0; 10]);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&[0; 24]);
    b.extend_from_slice(&2u32.to_be_bytes()); // next track id
    fbx(b"mvhd", &b)
}

fn chunk_table(co64: bool, offsets: &[u64]) -> Vec<u8> {
    let mut b = u32::try_from(offsets.len()).unwrap().to_be_bytes().to_vec();
    for o in offsets {
        if co64 {
            b.extend_from_slice(&o.to_be_bytes());
        } else {
            b.extend_from_slice(&u32::try_from(*o).unwrap().to_be_bytes());
        }
    }
    fbx(if co64 { b"co64" } else { b"stco" }, &b)
}

fn tkhd() -> Vec<u8> {
    let mut b = vec![0u8; 8]; // creation and modification time
    b.extend_from_slice(&1u32.to_be_bytes()); // track id
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&5000u32.to_be_bytes()); // duration
    b.extend_from_slice(&[0; 16]); // reserved, layer, group, volume, reserved
    for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&[0; 8]); // width, height
    fbx(b"tkhd", &b)
}

fn mdhd() -> Vec<u8> {
    let mut b = vec![0u8; 8]; // creation and modification time
    b.extend_from_slice(&1000u32.to_be_bytes()); // timescale
    b.extend_from_slice(&5000u32.to_be_bytes()); // duration
    b.extend_from_slice(&[0x55, 0xC4, 0, 0]); // language "und", quality
    fbx(b"mdhd", &b)
}

fn hdlr_track() -> Vec<u8> {
    let mut b = vec![0u8; 4];
    b.extend_from_slice(b"vide");
    b.extend_from_slice(&[0; 13]);
    fbx(b"hdlr", &b)
}

pub fn hdlr_mdir() -> Vec<u8> {
    let mut b = vec![0u8; 4];
    b.extend_from_slice(b"mdir");
    b.extend_from_slice(b"appl");
    b.extend_from_slice(&[0; 9]);
    fbx(b"hdlr", &b)
}

fn moov(spec: &Mp4Spec, offsets: &[u64]) -> Vec<u8> {
    let stbl = bx(b"stbl", &chunk_table(spec.co64, offsets));
    let minf = bx(b"minf", &stbl);
    let mut mdia_body = mdhd();
    mdia_body.extend(hdlr_track());
    mdia_body.extend(minf);
    let mdia = bx(b"mdia", &mdia_body);
    let mut trak_body = tkhd();
    trak_body.extend(mdia);
    let trak = bx(b"trak", &trak_body);
    let mut body = mvhd();
    body.extend(trak);
    if let Some(items) = &spec.items {
        let mut meta_body = hdlr_mdir();
        meta_body.extend(bx(b"ilst", &items.concat()));
        if spec.pad > 0 {
            meta_body.extend(bx(b"free", &vec![0; spec.pad - 8]));
        }
        let meta = if spec.quicktime_meta {
            bx(b"meta", &meta_body)
        } else {
            fbx(b"meta", &meta_body)
        };
        body.extend(bx(b"udta", &meta));
    }
    bx(b"moov", &body)
}

/// The marker written at chunk `k` in `mdat`.
pub fn marker(k: usize) -> [u8; 16] {
    let mut m = *b"CHUNK-0000000000";
    let digits = format!("{k:010}");
    m[6..].copy_from_slice(digits.as_bytes());
    m
}

/// A synthetic MP4. Returns the file and the chunk offsets it holds.
pub fn build_mp4(spec: &Mp4Spec) -> (Vec<u8>, Vec<u64>) {
    let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
    let mut mdat_body = Vec::new();
    let mut rel = Vec::new();
    for k in 0..spec.chunks {
        mdat_body.extend(vec![0xA5; spec.gap]);
        rel.push(mdat_body.len() as u64);
        mdat_body.extend_from_slice(&marker(k));
    }
    let mdat = bx(b"mdat", &mdat_body);
    // moov's size does not depend on the offset values (fixed-width table).
    let moov_len = moov(spec, &vec![0; spec.chunks]).len() as u64;
    let ftyp_len = ftyp.len() as u64;
    let mdat_body_start = if spec.faststart {
        ftyp_len + moov_len + 8
    } else {
        ftyp_len + 8
    };
    let offsets: Vec<u64> = rel.iter().map(|r| r + mdat_body_start).collect();
    let moov = moov(spec, &offsets);
    let mut file = ftyp;
    if spec.faststart {
        file.extend(moov);
        file.extend(mdat);
    } else {
        file.extend(mdat);
        file.extend(moov);
    }
    file.extend_from_slice(&spec.trailer);
    (file, offsets)
}

/// Children of an in-memory box payload: `(type, payload offset, payload)`.
/// Panics on malformed input: test files are expected to be well-formed.
pub fn boxes(data: &[u8]) -> Vec<([u8; 4], usize, &[u8])> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        assert!(p + 8 <= data.len(), "box header past the end");
        let size32 = u32::from_be_bytes(data[p..p + 4].try_into().unwrap()) as usize;
        let typ: [u8; 4] = data[p + 4..p + 8].try_into().unwrap();
        let (hdr, size) = match size32 {
            1 => (
                16,
                usize::try_from(u64::from_be_bytes(data[p + 8..p + 16].try_into().unwrap()))
                    .unwrap(),
            ),
            0 => (8, data.len() - p),
            n => (8, n),
        };
        assert!(size >= hdr && p + size <= data.len(), "bad box size");
        out.push((typ, p + hdr, &data[p + hdr..p + size]));
        p += size;
    }
    out
}

pub fn find<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<(usize, &'a [u8])> {
    let mut base = 0usize;
    let mut cur = data;
    for name in path {
        let (_, off, body) = boxes(cur).into_iter().find(|(t, _, _)| t == *name)?;
        base += off;
        cur = body;
        if *name == b"meta" {
            base += 4;
            cur = &cur[4..]; // version/flags
        }
    }
    Some((base, cur))
}

/// The `ilst` items of a file: `(key, [(type, payload)])`, in order.
/// An `ilst` item: its key and its `data` atoms as `(type, payload)`.
pub type IlstItem = (String, Vec<(u32, Vec<u8>)>);

pub fn ilst_items(file: &[u8]) -> Vec<IlstItem> {
    let Some((_, ilst)) = find(file, &[b"moov", b"udta", b"meta", b"ilst"]) else {
        return Vec::new();
    };
    boxes(ilst)
        .into_iter()
        .map(|(typ, _, body)| {
            let kids = boxes(body);
            let key = if &typ == b"----" {
                let text = |n: &[u8; 4]| {
                    kids.iter()
                        .find(|(t, _, _)| t == n)
                        .map(|(_, _, b)| String::from_utf8(b[4..].to_vec()).unwrap())
                        .unwrap()
                };
                format!("----:{}:{}", text(b"mean"), text(b"name"))
            } else {
                typ.iter().map(|&c| char::from(c)).collect()
            };
            let datas = kids
                .iter()
                .filter(|(t, _, _)| t == b"data")
                .map(|(_, _, b)| {
                    (
                        u32::from_be_bytes(b[..4].try_into().unwrap()),
                        b[8..].to_vec(),
                    )
                })
                .collect();
            (key, datas)
        })
        .collect()
}

/// Text values of `key`.
pub fn texts(file: &[u8], key: &str) -> Vec<String> {
    ilst_items(file)
        .into_iter()
        .filter(|(k, _)| k == key)
        .flat_map(|(_, d)| d)
        .map(|(_, p)| String::from_utf8(p).unwrap())
        .collect()
}

/// The chunk offsets of the (single) track.
pub fn chunk_offsets(file: &[u8]) -> Vec<u64> {
    let (_, stbl) = find(file, &[b"moov", b"trak", b"mdia", b"minf", b"stbl"]).unwrap();
    let (typ, _, body) = boxes(stbl)
        .into_iter()
        .find(|(t, _, _)| t == b"stco" || t == b"co64")
        .unwrap();
    let n = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
    (0..n)
        .map(|i| {
            if &typ == b"co64" {
                u64::from_be_bytes(body[8 + 8 * i..16 + 8 * i].try_into().unwrap())
            } else {
                u64::from(u32::from_be_bytes(
                    body[8 + 4 * i..12 + 4 * i].try_into().unwrap(),
                ))
            }
        })
        .collect()
}

/// Every chunk offset still points at its marker.
pub fn assert_chunks_intact(file: &[u8]) {
    for (k, off) in chunk_offsets(file).into_iter().enumerate() {
        let off = usize::try_from(off).unwrap();
        assert_eq!(&file[off..off + 16], &marker(k), "chunk {k} moved");
    }
}

/// The top-level box types in order.
pub fn top_types(file: &[u8]) -> Vec<[u8; 4]> {
    boxes(file).into_iter().map(|(t, _, _)| t).collect()
}

// ------------------------------------------------------------------ Matroska

pub mod ids {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEKHEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const TITLE: u32 = 0x7BA9;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const CODEC_ID: u32 = 0x86;
    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const TARGETS: u32 = 0x63C0;
    pub const TARGET_TYPE_VALUE: u32 = 0x68CA;
    pub const TAG_TRACK_UID: u32 = 0x63C5;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_LANGUAGE: u32 = 0x447A;
    pub const TAG_STRING: u32 = 0x4487;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const ATTACHED_FILE: u32 = 0x61A7;
    pub const FILE_NAME: u32 = 0x466E;
    pub const FILE_MEDIA_TYPE: u32 = 0x4660;
    pub const FILE_DATA: u32 = 0x465C;
    pub const FILE_UID: u32 = 0x46AE;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;
}

pub fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count();
    b[skip..].to_vec()
}

/// A size field of exactly `len` bytes.
pub fn vint(v: u64, len: usize) -> Vec<u8> {
    assert!(v < (1u64 << (7 * len)) - 1);
    let mut b = v.to_be_bytes()[8 - len..].to_vec();
    b[0] |= 0x80 >> (len - 1);
    b
}

fn shortest(v: u64) -> usize {
    (1..=8).find(|n| v < (1u64 << (7 * n)) - 1).unwrap()
}

pub fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let mut v = id_bytes(id);
    v.extend(vint(body.len() as u64, shortest(body.len() as u64)));
    v.extend_from_slice(body);
    v
}

pub fn uint(id: u32, v: u64) -> Vec<u8> {
    let b = v.to_be_bytes();
    let skip = b.iter().take_while(|x| **x == 0).count().min(7);
    el(id, &b[skip..])
}

/// An unsigned integer with a fixed 8-byte payload.
pub fn uint8(id: u32, v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

pub fn text(id: u32, s: &str) -> Vec<u8> {
    el(id, s.as_bytes())
}

/// A Void element of exactly `total` bytes (2 <= total < 127 + 2, or larger).
pub fn void(total: usize) -> Vec<u8> {
    assert!(total >= 2);
    let len = (1..=8)
        .find(|l| total - 1 - l < (1usize << (7 * l)) - 1)
        .unwrap();
    let mut v = vec![0xEC];
    v.extend(vint((total - 1 - len) as u64, len));
    v.resize(total, 0);
    v
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A master element whose body starts with a CRC-32 of the rest.
pub fn el_crc(id: u32, children: &[u8]) -> Vec<u8> {
    let mut body = vec![0xBF, 0x84];
    body.extend_from_slice(&crc32(children).to_le_bytes());
    body.extend_from_slice(children);
    el(id, &body)
}

pub fn simple_tag(name: &str, value: &str) -> Vec<u8> {
    let mut b = text(ids::TAG_NAME, name);
    b.extend(text(ids::TAG_LANGUAGE, "und"));
    b.extend(text(ids::TAG_STRING, value));
    el(ids::SIMPLE_TAG, &b)
}

/// A `Tag` at `level`, global unless `track_uid` is given.
pub fn tag(level: u64, track_uid: Option<u64>, simple: &[(&str, &str)]) -> Vec<u8> {
    let mut targets = uint(ids::TARGET_TYPE_VALUE, level);
    if let Some(u) = track_uid {
        targets.extend(uint(ids::TAG_TRACK_UID, u));
    }
    let mut b = el(ids::TARGETS, &targets);
    for (k, v) in simple {
        b.extend(simple_tag(k, v));
    }
    el(ids::TAG, &b)
}

pub fn attached_file(name: &str, mime: &str, uid: u64, data: &[u8]) -> Vec<u8> {
    let mut b = text(ids::FILE_NAME, name);
    b.extend(text(ids::FILE_MEDIA_TYPE, mime));
    b.extend(el(ids::FILE_DATA, data));
    b.extend(uint(ids::FILE_UID, uid));
    el(ids::ATTACHED_FILE, &b)
}

#[derive(Clone, Debug)]
pub struct MkvSpec {
    pub title: Option<String>,
    /// Encoded `Tag` elements; `None` means no `Tags` element.
    pub tags: Option<Vec<Vec<u8>>>,
    /// Encoded `AttachedFile`s; `None` means no `Attachments` element.
    pub attachments: Option<Vec<Vec<u8>>>,
    pub attachments_crc: bool,
    pub tags_crc: bool,
    /// A Void of this size after the Tags element (0 = none).
    pub tags_pad: usize,
    /// A Void of this size after the SeekHead (0 = none).
    pub seekhead_pad: usize,
    pub clusters: usize,
    pub cluster_payload: usize,
    pub cues: bool,
    /// Cues before the Clusters instead of after them.
    pub cues_first: bool,
    pub seekhead: bool,
}

impl Default for MkvSpec {
    fn default() -> Self {
        MkvSpec {
            title: Some("Segment title".into()),
            tags: Some(vec![tag(
                50,
                None,
                &[("TITLE", "Old"), ("ARTIST", "Someone")],
            )]),
            attachments: None,
            attachments_crc: false,
            tags_crc: false,
            tags_pad: 0,
            seekhead_pad: 0,
            clusters: 5,
            cluster_payload: 2000,
            cues: true,
            cues_first: false,
            seekhead: true,
        }
    }
}

/// The payload of cluster `k`'s SimpleBlock: a marker and filler.
pub fn cluster_payload(k: usize, len: usize) -> Vec<u8> {
    let mut v = vec![0x81, 0x00, 0x00, 0x80]; // track 1, timecode 0, keyframe
    v.extend_from_slice(&marker(k));
    v.resize(len.max(20), u8::try_from(k % 251).unwrap());
    v
}

fn cues_bytes(cluster_rel: &[u64]) -> Vec<u8> {
    let mut b = Vec::new();
    for (k, pos) in cluster_rel.iter().enumerate() {
        let mut tp = uint(ids::CUE_TRACK, 1);
        tp.extend(uint8(ids::CUE_CLUSTER_POSITION, *pos));
        let mut cp = uint(ids::CUE_TIME, k as u64 * 1000);
        cp.extend(el(ids::CUE_TRACK_POSITIONS, &tp));
        b.extend(el(ids::CUE_POINT, &cp));
    }
    el(ids::CUES, &b)
}

fn seekhead_bytes(entries: &[(u32, u64)]) -> Vec<u8> {
    let mut b = Vec::new();
    for (id, pos) in entries {
        let mut s = el(ids::SEEK_ID, &id_bytes(*id));
        s.extend(uint8(ids::SEEK_POSITION, *pos));
        b.extend(el(ids::SEEK, &s));
    }
    el(ids::SEEKHEAD, &b)
}

/// A synthetic Matroska file.
pub fn build_mkv(spec: &MkvSpec) -> Vec<u8> {
    let ebml = el(ids::EBML, &text(ids::DOC_TYPE, "matroska"));
    let mut info_body = uint(ids::TIMESTAMP_SCALE, 1_000_000);
    info_body.extend(text(ids::MUXING_APP, "test"));
    info_body.extend(text(ids::WRITING_APP, "test"));
    if let Some(t) = &spec.title {
        info_body.extend(text(ids::TITLE, t));
    }
    let info = el(ids::INFO, &info_body);
    let mut te = uint(ids::TRACK_NUMBER, 1);
    te.extend(uint(ids::TRACK_UID, 7));
    te.extend(uint(ids::TRACK_TYPE, 1));
    te.extend(text(ids::CODEC_ID, "V_TEST"));
    let tracks = el(ids::TRACKS, &el(ids::TRACK_ENTRY, &te));
    let tags = spec.tags.as_ref().map(|t| {
        if spec.tags_crc {
            el_crc(ids::TAGS, &t.concat())
        } else {
            el(ids::TAGS, &t.concat())
        }
    });
    let atts = spec.attachments.as_ref().map(|a| {
        if spec.attachments_crc {
            el_crc(ids::ATTACHMENTS, &a.concat())
        } else {
            el(ids::ATTACHMENTS, &a.concat())
        }
    });
    let clusters: Vec<Vec<u8>> = (0..spec.clusters)
        .map(|k| {
            let mut b = uint(ids::TIMESTAMP, k as u64 * 1000);
            b.extend(el(
                ids::SIMPLE_BLOCK,
                &cluster_payload(k, spec.cluster_payload),
            ));
            el(ids::CLUSTER, &b)
        })
        .collect();

    // Layout, with placeholder positions first (all position fields are fixed width).
    let mut parts: Vec<(u32, Vec<u8>)> = Vec::new();
    parts.push((ids::INFO, info));
    parts.push((ids::TRACKS, tracks));
    if let Some(t) = tags {
        parts.push((ids::TAGS, t));
        if spec.tags_pad > 0 {
            parts.push((ids::VOID, void(spec.tags_pad)));
        }
    }
    if let Some(a) = atts {
        parts.push((ids::ATTACHMENTS, a));
    }
    let cue_at = if spec.cues_first {
        Some(parts.len())
    } else {
        None
    };
    if spec.cues {
        parts.push((ids::CUES, cues_bytes(&vec![0; spec.clusters])));
    }
    if spec.cues && !spec.cues_first {
        let c = parts.pop().unwrap();
        for cl in &clusters {
            parts.push((ids::CLUSTER, cl.clone()));
        }
        parts.push(c);
    } else {
        for cl in &clusters {
            parts.push((ids::CLUSTER, cl.clone()));
        }
    }
    let indexed: Vec<u32> = parts
        .iter()
        .map(|p| p.0)
        .filter(|id| {
            matches!(
                *id,
                ids::INFO | ids::TRACKS | ids::TAGS | ids::ATTACHMENTS | ids::CUES
            )
        })
        .collect();
    let mut head = Vec::new();
    if spec.seekhead {
        head.extend(seekhead_bytes(
            &indexed.iter().map(|i| (*i, 0)).collect::<Vec<_>>(),
        ));
        if spec.seekhead_pad > 0 {
            head.extend(void(spec.seekhead_pad));
        }
    }
    let mut pos = head.len() as u64;
    let mut at: Vec<u64> = Vec::new();
    for p in &parts {
        at.push(pos);
        pos += p.1.len() as u64;
    }
    let cluster_rel: Vec<u64> = parts
        .iter()
        .zip(&at)
        .filter(|(p, _)| p.0 == ids::CLUSTER)
        .map(|(_, a)| *a)
        .collect();
    if spec.cues {
        let i = cue_at.unwrap_or_else(|| parts.len() - 1);
        parts[i].1 = cues_bytes(&cluster_rel);
    }
    let mut seg_body = Vec::new();
    if spec.seekhead {
        let entries: Vec<(u32, u64)> = parts
            .iter()
            .zip(&at)
            .filter(|(p, _)| indexed.contains(&p.0))
            .map(|(p, a)| (p.0, *a))
            .collect();
        seg_body.extend(seekhead_bytes(&entries));
        if spec.seekhead_pad > 0 {
            seg_body.extend(void(spec.seekhead_pad));
        }
    }
    for p in &parts {
        seg_body.extend_from_slice(&p.1);
    }
    let mut file = ebml;
    file.extend(id_bytes(ids::SEGMENT));
    file.extend(vint(seg_body.len() as u64, 8));
    file.extend(seg_body);
    file
}

/// One element of an in-memory buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct E {
    pub id: u32,
    pub start: usize,
    pub body: usize,
    pub end: usize,
}

fn read_vint(b: &[u8], keep_marker: bool) -> (u64, usize) {
    let len = b[0].leading_zeros() as usize + 1;
    assert!(len <= 8, "bad vint");
    let mut v = if keep_marker {
        u64::from(b[0])
    } else {
        u64::from(b[0]) & ((1u64 << (8 - len)) - 1)
    };
    for x in &b[1..len] {
        v = (v << 8) | u64::from(*x);
    }
    (v, len)
}

/// Children of `data[from..to]` (absolute offsets). Panics on malformed input.
pub fn els(data: &[u8], from: usize, to: usize) -> Vec<E> {
    let mut out = Vec::new();
    let mut p = from;
    while p < to {
        let (id, il) = read_vint(&data[p..], true);
        let (size, sl) = read_vint(&data[p + il..], false);
        let body = p + il + sl;
        let end = body + usize::try_from(size).unwrap();
        assert!(end <= to, "element past its parent");
        out.push(E {
            id: u32::try_from(id).unwrap(),
            start: p,
            body,
            end,
        });
        p = end;
    }
    out
}

pub fn kids(data: &[u8], e: &E) -> Vec<E> {
    els(data, e.body, e.end)
}

pub fn child(data: &[u8], e: &E, id: u32) -> Option<E> {
    kids(data, e).into_iter().find(|k| k.id == id)
}

pub fn be(data: &[u8], e: &E) -> u64 {
    data[e.body..e.end]
        .iter()
        .fold(0, |a, b| (a << 8) | u64::from(*b))
}

/// An EBML string; RFC 8794 lets a string be padded with trailing zeros.
pub fn txt(data: &[u8], e: &E) -> String {
    let mut b = &data[e.body..e.end];
    while let [rest @ .., 0] = b {
        b = rest;
    }
    String::from_utf8(b.to_vec()).unwrap()
}

/// `(segment element, its data start, its children)`.
pub fn segment(data: &[u8]) -> (E, usize, Vec<E>) {
    let top = els(data, 0, data.len());
    assert_eq!(top[0].id, ids::EBML);
    let seg = *top.iter().find(|e| e.id == ids::SEGMENT).unwrap();
    (seg, seg.body, kids(data, &seg))
}

/// Checks everything that ties a Matroska file together: CRC-32 elements,
/// SeekHead entries, Cue positions. Returns the Cluster bytes in order.
pub fn check_mkv(data: &[u8]) -> Vec<Vec<u8>> {
    let (seg, origin, children) = segment(data);
    assert_eq!(seg.end, data.len(), "Segment must cover the file");
    let starts: Vec<(u32, usize)> = children.iter().map(|e| (e.id, e.start - origin)).collect();
    // CRCs (only master elements this test suite writes CRCs into)
    for e in &children {
        if matches!(e.id, ids::TAGS | ids::ATTACHMENTS | ids::INFO | ids::CUES) {
            check_crc(data, e);
        }
    }
    for sh in children.iter().filter(|e| e.id == ids::SEEKHEAD) {
        for s in kids(data, sh).iter().filter(|e| e.id == ids::SEEK) {
            let id_el = child(data, s, ids::SEEK_ID).unwrap();
            let pos_el = child(data, s, ids::SEEK_POSITION).unwrap();
            let id = u32::try_from(be(data, &id_el)).unwrap();
            let pos = usize::try_from(be(data, &pos_el)).unwrap();
            assert!(
                starts.contains(&(id, pos)),
                "SeekHead entry {id:X} at {pos} points at nothing"
            );
        }
    }
    for cues in children.iter().filter(|e| e.id == ids::CUES) {
        for cp in kids(data, cues).iter().filter(|e| e.id == ids::CUE_POINT) {
            for tp in kids(data, cp)
                .iter()
                .filter(|e| e.id == ids::CUE_TRACK_POSITIONS)
            {
                let p = child(data, tp, ids::CUE_CLUSTER_POSITION).unwrap();
                let pos = usize::try_from(be(data, &p)).unwrap();
                assert!(
                    starts.contains(&(ids::CLUSTER, pos)),
                    "Cue points at {pos}, not at a Cluster"
                );
            }
        }
    }
    children
        .iter()
        .filter(|e| e.id == ids::CLUSTER)
        .map(|e| data[e.body..e.end].to_vec())
        .collect()
}

fn check_crc(data: &[u8], e: &E) {
    let k = kids(data, e);
    if let Some(first) = k.first()
        && first.id == ids::CRC32
    {
        let stored = u32::from_le_bytes(data[first.body..first.end].try_into().unwrap());
        assert_eq!(
            stored,
            crc32(&data[first.end..e.end]),
            "stale CRC-32 in {:X}",
            e.id
        );
    }
    assert!(
        k.iter().skip(1).all(|c| c.id != ids::CRC32),
        "CRC-32 must be the first child"
    );
}

/// The global (no TagTrackUID) tags: `(level, [(NAME, value)])`.
pub fn global_tags(data: &[u8]) -> Vec<(u64, Vec<(String, String)>)> {
    let (_, _, children) = segment(data);
    let mut out = Vec::new();
    for tags in children.iter().filter(|e| e.id == ids::TAGS) {
        for t in kids(data, tags).iter().filter(|e| e.id == ids::TAG) {
            let targets = child(data, t, ids::TARGETS).unwrap();
            let tk = kids(data, &targets);
            if tk.iter().any(|k| k.id == ids::TAG_TRACK_UID) {
                continue;
            }
            let level = tk
                .iter()
                .find(|k| k.id == ids::TARGET_TYPE_VALUE)
                .map_or(50, |k| be(data, k));
            let simple = kids(data, t)
                .iter()
                .filter(|e| e.id == ids::SIMPLE_TAG)
                .map(|s| {
                    let n = child(data, s, ids::TAG_NAME).unwrap();
                    let v = child(data, s, ids::TAG_STRING).unwrap();
                    (txt(data, &n), txt(data, &v))
                })
                .collect();
            out.push((level, simple));
        }
    }
    out
}

/// Values of `name` in the level-50 global tag.
pub fn level50(data: &[u8], name: &str) -> Vec<String> {
    global_tags(data)
        .into_iter()
        .filter(|(l, _)| *l == 50)
        .flat_map(|(_, s)| s)
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v)
        .collect()
}

/// `(name, mime, data)` of every attachment.
pub fn attachments(data: &[u8]) -> Vec<(String, String, Vec<u8>)> {
    let (_, _, children) = segment(data);
    let mut out = Vec::new();
    for a in children.iter().filter(|e| e.id == ids::ATTACHMENTS) {
        for f in kids(data, a).iter().filter(|e| e.id == ids::ATTACHED_FILE) {
            let n = child(data, f, ids::FILE_NAME).unwrap();
            let m = child(data, f, ids::FILE_MEDIA_TYPE).unwrap();
            let d = child(data, f, ids::FILE_DATA).unwrap();
            out.push((txt(data, &n), txt(data, &m), data[d.body..d.end].to_vec()));
        }
    }
    out
}

pub fn segment_title(data: &[u8]) -> Option<String> {
    let (_, _, children) = segment(data);
    let info = children.iter().find(|e| e.id == ids::INFO)?;
    child(data, info, ids::TITLE).map(|t| txt(data, &t))
}
