use std::{
    collections::HashMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use proptest::prelude::*;
use xxhash_rust::xxh3::xxh3_128;

use super::{
    MediaId,
    payload::{Format, hash, hash_file},
    store::IdStore,
    worker::{Hasher, MediaIds},
};
use crate::{
    clock::SystemClock,
    meta::{
        self,
        model::{Cover, CoverEdit, CoverEdits, Stamp},
        photo::testutil::{
            itxt_chunk, jpeg_segment, plain_jpeg, plain_png, png_chunk, png_chunks, sample_jpeg,
            sample_png, text_chunk,
        },
        stage::Stager,
        worker::{FileList, MetaChange},
    },
    testutil::{have_ffmpeg, scratch},
};

fn xx(b: &[u8]) -> MediaId {
    MediaId::from_u128(xxh3_128(b))
}

fn id_of(bytes: &[u8], format: Format) -> MediaId {
    hash(Cursor::new(bytes), format).unwrap()
}

// ------------------------------------------------------------------ the ID

#[test]
fn ids_print_and_parse_as_32_hex_digits() {
    let id = MediaId::from_u128(0x0123_4567_89ab_cdef_0011_2233_4455_6677);
    let s = id.to_string();
    assert_eq!(s, "0123456789abcdef0011223344556677");
    assert_eq!(s.parse::<MediaId>(), Ok(id));
    assert_eq!(
        "0123456789ABCDEF0011223344556677".parse::<MediaId>(),
        Ok(id)
    );
    for bad in [
        "",
        "123",
        "+123456789abcdef0011223344556677",
        "g123456789abcdef0011223344556677",
    ] {
        assert!(bad.parse::<MediaId>().is_err(), "{bad:?}");
    }
}

#[test]
fn formats_follow_the_extension() {
    for (name, f) in [
        ("a.MP4", Format::Mp4),
        ("a.m4v", Format::Mp4),
        ("a.mov", Format::Mp4),
        ("a.mkv", Format::Matroska),
        ("a.webm", Format::Matroska),
        ("a.JPG", Format::Jpeg),
        ("a.jpeg", Format::Jpeg),
        ("a.png", Format::Png),
        ("a.avi", Format::Whole),
        ("a.gif", Format::Whole),
        ("noext", Format::Whole),
    ] {
        assert_eq!(Format::of(Path::new(name)), f, "{name}");
    }
}

// ------------------------------------------------------------------ MP4

fn mp4_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = u32::try_from(body.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    v
}

fn mp4_large_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = 1u32.to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
    v.extend_from_slice(body);
    v
}

#[test]
fn mp4_id_is_pinned() {
    // Checked against python-xxhash: xxh3_128_hexdigest(b"first mdat|second mdat").
    // A change here would detach every like and log entry from its video.
    let file = [
        mp4_box(b"ftyp", b"isom\0\0\0\0"),
        mp4_box(b"mdat", b"first mdat|"),
        mp4_box(b"moov", b"tags"),
        mp4_box(b"mdat", b"second mdat"),
    ]
    .concat();
    assert_eq!(
        id_of(&file, Format::Mp4).to_string(),
        "8aa667571022958aa40bd4ce27861f4f"
    );
}

#[test]
fn mp4_hashes_only_mdat_bodies() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
    let mdat = mp4_box(b"mdat", b"frames");
    let base = [ftyp.clone(), mp4_box(b"moov", b"old tags"), mdat.clone()].concat();
    let want = xx(b"frames");
    assert_eq!(id_of(&base, Format::Mp4), want);

    let same = [
        // moov rewritten and grown, padding added, mdat moved behind it
        [
            ftyp.clone(),
            mp4_box(b"moov", b"new, much longer tags"),
            mp4_box(b"free", &[0; 100]),
            mdat.clone(),
        ]
        .concat(),
        // moov at the end instead
        [ftyp.clone(), mdat.clone(), mp4_box(b"moov", b"x")].concat(),
        // a 64-bit mdat header
        [
            ftyp.clone(),
            mp4_box(b"moov", b"x"),
            mp4_large_box(b"mdat", b"frames"),
        ]
        .concat(),
        // size 0: runs to the end of the file
        [
            ftyp.clone(),
            mp4_box(b"moov", b"x"),
            0u32.to_be_bytes().to_vec(),
            b"mdat".to_vec(),
            b"frames".to_vec(),
        ]
        .concat(),
    ];
    for (i, f) in same.iter().enumerate() {
        assert_eq!(id_of(f, Format::Mp4), want, "variant {i}");
    }
    let other = [
        ftyp,
        mp4_box(b"moov", b"old tags"),
        mp4_box(b"mdat", b"framez"),
    ]
    .concat();
    assert_ne!(id_of(&other, Format::Mp4), want);
}

#[test]
fn unparsable_or_payloadless_files_are_hashed_whole() {
    let cases: [(&[u8], Format); 6] = [
        (b"not an mp4 at all, just text", Format::Mp4),
        (&[0, 0, 0, 8, b'm', b'o', b'o', b'v'], Format::Mp4), // no mdat
        (b"\x00\x00\x00\x40mdat short", Format::Mp4),         // runs past the end
        (b"plain text", Format::Matroska),
        (b"\xFF\xD8 but no scan", Format::Jpeg),
        (b"\x89PNG\r\n\x1a\n", Format::Png), // no IDAT
    ];
    for (bytes, format) in cases {
        assert_eq!(id_of(bytes, format), xx(bytes), "{format:?} {bytes:?}");
    }
    assert_eq!(id_of(b"anything", Format::Whole), xx(b"anything"));
}

// ------------------------------------------------------------------ Matroska

/// An element with a 1-byte size, or an 8-byte one if `wide`.
fn el(id: &[u8], body: &[u8], wide: bool) -> Vec<u8> {
    let mut v = id.to_vec();
    if wide {
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    } else {
        assert!(body.len() < 127);
        v.push(0x80 | u8::try_from(body.len()).unwrap());
    }
    v.extend_from_slice(body);
    v
}

fn el_open(id: &[u8], body: &[u8]) -> Vec<u8> {
    [id, &[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], body].concat()
}

const EBML: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3];
const SEGMENT: &[u8] = &[0x18, 0x53, 0x80, 0x67];
const INFO: &[u8] = &[0x15, 0x49, 0xA9, 0x66];
const TAGS: &[u8] = &[0x12, 0x54, 0xC3, 0x67];
const CLUSTER: &[u8] = &[0x1F, 0x43, 0xB6, 0x75];
const CUES: &[u8] = &[0x1C, 0x53, 0xBB, 0x6B];

struct Mkv {
    tags: &'static [u8],
    position: u8,
    extras_in_cluster: bool,
    open_clusters: bool,
    open_segment: bool,
    wide: bool,
    frame: &'static [u8],
}

impl Default for Mkv {
    fn default() -> Self {
        Mkv {
            tags: b"tags",
            position: 1,
            extras_in_cluster: false,
            open_clusters: false,
            open_segment: false,
            wide: false,
            frame: b"frame-two",
        }
    }
}

impl Mkv {
    fn bytes(&self) -> Vec<u8> {
        let cluster = |frame: &[u8], pos: u8| {
            let mut body = el(&[0xE7], &[pos], false);
            if self.extras_in_cluster {
                body.extend(el(&[0xBF], &[1, 2, 3, 4], false)); // CRC-32
                body.extend(el(&[0xEC], &[0; 9], false)); // Void
            }
            body.extend(el(&[0xA7], &[self.position], false)); // Position
            body.extend(el(&[0xAB], &[pos.wrapping_mul(7)], self.wide)); // PrevSize
            body.extend(el(&[0xA3], frame, self.wide));
            if self.open_clusters {
                el_open(CLUSTER, &body)
            } else {
                el(CLUSTER, &body, self.wide)
            }
        };
        let segment = [
            el(INFO, b"muxer", false),
            el(TAGS, self.tags, self.wide),
            el(&[0xEC], &[0; 3], false),
            cluster(b"frame-one", 0),
            cluster(self.frame, 1),
            el(CUES, b"cues", false),
        ]
        .concat();
        let segment = if self.open_segment {
            el_open(SEGMENT, &segment)
        } else {
            el(SEGMENT, &segment, true)
        };
        [el(EBML, b"webm", false), segment].concat()
    }
}

#[test]
fn matroska_hashes_cluster_contents_only() {
    let base = Mkv::default().bytes();
    let want = xx(&[
        &[0xE7, 0][..],
        b"\xA3frame-one",
        &[0xE7, 1],
        b"\xA3frame-two",
    ]
    .concat());
    assert_eq!(id_of(&base, Format::Matroska), want);
    for (i, v) in [
        Mkv {
            tags: b"completely different, longer tags",
            ..Mkv::default()
        },
        Mkv {
            position: 99,
            ..Mkv::default()
        },
        Mkv {
            extras_in_cluster: true,
            ..Mkv::default()
        },
        Mkv {
            open_clusters: true,
            ..Mkv::default()
        },
        Mkv {
            open_segment: true,
            open_clusters: true,
            ..Mkv::default()
        },
        Mkv {
            wide: true,
            ..Mkv::default()
        },
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(id_of(&v.bytes(), Format::Matroska), want, "variant {i}");
    }
    let other = Mkv {
        frame: b"frame-2wo",
        ..Mkv::default()
    }
    .bytes();
    assert_ne!(id_of(&other, Format::Matroska), want);
}

#[test]
fn junk_after_the_segment_is_ignored() {
    let mut bytes = Mkv::default().bytes();
    let want = id_of(&bytes, Format::Matroska);
    bytes.extend_from_slice(b"\0\0\0 trailing junk");
    assert_eq!(id_of(&bytes, Format::Matroska), want);
}

// ------------------------------------------------------------------ JPEG

#[test]
fn jpeg_hashes_from_the_first_scan_without_app_segments() {
    let sos = jpeg_segment(0xDA, &[1, 1, 0, 0, 63, 0]);
    // Stuffed 0xFF00, a restart marker and a fill byte stay in the scan.
    let scan = b"\x12\xFF\x00\x34\xFF\xD3\x56\xFF";
    let dht = jpeg_segment(0xC4, b"second table");
    let sos2 = jpeg_segment(0xDA, &[1, 1, 0, 1, 63, 0]);
    let scan2 = b"\x77\x88";
    let head = [
        &[0xFF, 0xD8][..],
        &jpeg_segment(0xE0, b"JFIF\0"),
        &jpeg_segment(0xDB, b"quant"),
        &jpeg_segment(0xC2, b"frame"),
    ]
    .concat();
    let file = |app: &[u8], between: &[u8], tail: &[u8]| {
        [
            &head[..],
            app,
            &sos,
            scan,
            between,
            &dht,
            &sos2,
            scan2,
            &[0xFF, 0xD9],
            tail,
        ]
        .concat()
    };
    let want = xx(&[&sos[..], scan, &dht, &sos2, scan2].concat());
    let base = file(b"", b"", b"");
    assert_eq!(id_of(&base, Format::Jpeg), want);
    let edited = file(
        &[
            jpeg_segment(0xE1, b"Exif\0\0lots of exif"),
            jpeg_segment(0xE1, b"http://ns.adobe.com/xap/1.0/\0<x/>"),
        ]
        .concat(),
        &jpeg_segment(0xFE, b"a comment between scans"),
        b"appended after EOI",
    );
    assert_eq!(id_of(&edited, Format::Jpeg), want);
    let changed = [
        &head[..],
        &sos,
        b"\x12\xFF\x00\x35\xFF\xD3\x56\xFF",
        &dht,
        &sos2,
        scan2,
        &[0xFF, 0xD9],
    ]
    .concat();
    assert_ne!(id_of(&changed, Format::Jpeg), want);
}

#[test]
fn real_jpegs_keep_their_id_through_app_segments() {
    let plain = plain_jpeg(48, 32);
    let tagged = sample_jpeg(); // the same image plus EXIF, ICC and COM
    assert_ne!(plain, tagged);
    assert_eq!(id_of(&plain, Format::Jpeg), id_of(&tagged, Format::Jpeg));
    assert_ne!(id_of(&plain, Format::Jpeg), xx(&plain), "not hashed whole");
    assert_ne!(
        id_of(&plain, Format::Jpeg),
        id_of(&plain_jpeg(48, 33), Format::Jpeg)
    );
}

// ------------------------------------------------------------------ PNG

#[test]
fn png_hashes_image_data_only() {
    let plain = plain_png(40, 30);
    let tagged = sample_png(); // the same image plus text, eXIf, iCCP...
    let want = id_of(&plain, Format::Png);
    assert_eq!(id_of(&tagged, Format::Png), want);
    let idat: Vec<u8> = png_chunks(&plain)
        .into_iter()
        .filter(|(k, _)| k == b"IDAT")
        .flat_map(|(_, d)| d)
        .collect();
    assert_eq!(want, xx(&idat));

    // Split IDATs and a text chunk after the image data: same stream, same ID.
    let sig = b"\x89PNG\r\n\x1a\n";
    let ihdr = png_chunk(b"IHDR", &[0; 13]);
    let split = [
        &sig[..],
        &ihdr,
        &png_chunk(b"IDAT", &idat[..5]),
        &png_chunk(b"IDAT", &idat[5..]),
        &itxt_chunk("XML:com.adobe.xmp", "<x/>"),
        &png_chunk(b"IEND", b""),
    ]
    .concat();
    assert_eq!(id_of(&split, Format::Png), want);
    // APNG frames count.
    let apng = [
        &split[..split.len() - 12],
        &png_chunk(b"fdAT", b"\0\0\0\x01frame"),
        &png_chunk(b"IEND", b""),
    ]
    .concat();
    assert_ne!(id_of(&apng, Format::Png), want);
    assert_ne!(id_of(&plain_png(40, 31), Format::Png), want);
    let _ = text_chunk;
}

// ------------------------------------------------------------------ robustness

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn hashing_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        for format in [Format::Mp4, Format::Matroska, Format::Jpeg, Format::Png, Format::Whole] {
            let _ = hash(Cursor::new(&bytes), format).unwrap();
        }
    }

    #[test]
    fn mutated_files_never_panic(at in 0usize..4096, byte in any::<u8>(), cut in 0usize..4096) {
        for (format, mut bytes) in [
            (Format::Matroska, Mkv::default().bytes()),
            (Format::Jpeg, sample_jpeg()),
            (Format::Png, sample_png()),
        ] {
            let n = bytes.len();
            bytes[at % n] = byte;
            bytes.truncate(n - cut % n);
            let _ = hash(Cursor::new(&bytes), format).unwrap();
        }
    }
}

// ------------------------------------------------------------------ real edits

fn edit_title(src: &Path, dst: &Path, title: &str, covers: &CoverEdits) {
    let mut wanted = meta::read_snapshot(src).unwrap().metadata;
    wanted.title = Some(title.into());
    meta::edit_file(src, dst, &wanted, covers, &Stager::new()).unwrap();
}

fn png_cover() -> CoverEdits {
    CoverEdits::still(CoverEdit::Set(Cover {
        mime: "image/png".into(),
        bytes: plain_png(64, 48),
    }))
}

#[test]
fn photo_edits_keep_the_id() {
    let dir = scratch();
    for (name, bytes) in [("a.jpg", sample_jpeg()), ("a.png", sample_png())] {
        let a = dir.path().join(name);
        fs::write(&a, &bytes).unwrap();
        let before = hash_file(&a).unwrap();
        let ext = name.rsplit('.').next().unwrap();
        let b = dir.path().join(format!("b.{ext}"));
        edit_title(&a, &b, "A new title, written as XMP", &CoverEdits::KEEP);
        assert_ne!(
            fs::read(&a).unwrap(),
            fs::read(&b).unwrap(),
            "{name}: the edit wrote nothing"
        );
        assert_eq!(hash_file(&b).unwrap(), before, "{name}");
        // Renamed: the same ID (the name only picks the format).
        let c = dir.path().join(format!("renamed somewhere else.{ext}"));
        fs::rename(&b, &c).unwrap();
        assert_eq!(hash_file(&c).unwrap(), before, "{name}");
    }
}

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 3 s of noisy H.264 + AAC with a title, so the payload is some hundred KB.
fn clip(out: &Path, extra: &[&str]) {
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=160x120:r=25:d=3,noise=alls=40:allf=t",
        "-f",
        "lavfi",
        "-i",
        "sine=d=3",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        "-shortest",
        "-metadata",
        "title=Old",
    ];
    args.extend_from_slice(extra);
    args.push(out.to_str().unwrap());
    ffmpeg(&args);
}

/// Edits `src` into a chain of copies, each must keep the ID: a small edit
/// in place, one that grows the tags past their padding (which moves the
/// media data), and adding cover art.
fn assert_edits_keep_id(dir: &Path, src: &Path, ext: &str) {
    let before = hash_file(src).unwrap();
    assert_ne!(before, xx(&fs::read(src).unwrap()), "{ext}: hashed whole");
    let long = "A much longer title than before.".repeat(200);
    let steps: [(&str, CoverEdits); 3] = [
        ("Short", CoverEdits::KEEP),
        (&long, CoverEdits::KEEP),
        ("With a cover", png_cover()),
    ];
    let mut prev = src.to_path_buf();
    for (i, (title, covers)) in steps.iter().enumerate() {
        let next = dir.join(format!("step{i}.{ext}"));
        edit_title(&prev, &next, title, covers);
        assert_ne!(
            fs::read(&prev).unwrap(),
            fs::read(&next).unwrap(),
            "{ext} step {i}: no change"
        );
        assert_eq!(hash_file(&next).unwrap(), before, "{ext} step {i}");
        prev = next;
    }
}

#[test]
fn mp4_edits_keep_the_id() {
    if !have_ffmpeg() {
        return;
    }
    let dir = scratch();
    for (name, extra) in [
        ("fast.mp4", &["-movflags", "+faststart"][..]),
        ("tail.mp4", &[][..]),
    ] {
        let src = dir.path().join(name);
        clip(&src, extra);
        let sub = dir.path().join(name.replace('.', "-"));
        fs::create_dir_all(&sub).unwrap();
        assert_edits_keep_id(&sub, &src, "mp4");
    }
}

#[test]
fn mkv_edits_keep_the_id() {
    if !have_ffmpeg() {
        return;
    }
    let dir = scratch();
    let src = dir.path().join("a.mkv");
    clip(&src, &[]);
    assert_edits_keep_id(dir.path(), &src, "mkv");
}

#[test]
fn a_remux_is_a_different_file() {
    if !have_ffmpeg() {
        return;
    }
    let dir = scratch();
    let (mkv, mp4) = (dir.path().join("a.mkv"), dir.path().join("a.mp4"));
    clip(&mkv, &[]);
    ffmpeg(&[
        "-i",
        mkv.to_str().unwrap(),
        "-c",
        "copy",
        mp4.to_str().unwrap(),
    ]);
    assert_ne!(hash_file(&mkv).unwrap(), hash_file(&mp4).unwrap());
}

// ------------------------------------------------------------------ the pass

/// Files by path: their stamp and ID, and how often each was hashed.
#[derive(Default)]
struct Fake {
    files: Mutex<HashMap<PathBuf, (Stamp, MediaId)>>,
    hashed: Mutex<Vec<PathBuf>>,
}

impl Fake {
    fn set(&self, path: &str, mtime_ns: i64, id: u8) {
        self.files.lock().unwrap().insert(
            PathBuf::from(path),
            (
                Stamp {
                    mtime_ns,
                    size: 100,
                },
                MediaId([id; 16]),
            ),
        );
    }

    fn rename(&self, from: &str, to: &str) {
        let mut files = self.files.lock().unwrap();
        let v = files.remove(Path::new(from)).unwrap();
        files.insert(PathBuf::from(to), v);
    }

    fn hashed(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *self.hashed.lock().unwrap())
    }

    fn get(&self, path: &Path) -> std::io::Result<(Stamp, MediaId)> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }

    /// The library listing: rel = path.
    fn list(self: &Arc<Self>) -> FileList {
        let me = Arc::clone(self);
        Arc::new(move || {
            let mut v: Vec<_> = me
                .files
                .lock()
                .unwrap()
                .keys()
                .map(|p| (p.to_str().unwrap().to_owned(), p.clone()))
                .collect();
            v.sort();
            v
        })
    }
}

impl Hasher for Arc<Fake> {
    fn hash(&self, path: &Path) -> std::io::Result<MediaId> {
        self.hashed.lock().unwrap().push(path.to_path_buf());
        self.get(path).map(|(_, id)| id)
    }

    fn stamp(&self, path: &Path) -> std::io::Result<Stamp> {
        self.get(path).map(|(s, _)| s)
    }
}

fn start(dir: &Path, fake: &Arc<Fake>) -> MediaIds {
    MediaIds::start(
        Arc::new(IdStore::open(dir).unwrap()),
        Arc::new(Arc::clone(fake)),
        fake.list(),
        Arc::new(SystemClock),
    )
    .unwrap()
}

fn seen(p: &str) -> MetaChange {
    MetaChange::Seen {
        rel: p.into(),
        path: p.into(),
    }
}

#[test]
fn the_pass_hashes_once_and_resumes_after_a_restart() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    fake.set("a.mp4", 1, 1);
    fake.set("b.mkv", 1, 2);
    fake.set("dup.mp4", 1, 1);
    {
        let ids = start(dir.path(), &fake);
        ids.wait_idle();
        assert_eq!(fake.hashed().len(), 3);
        let s = ids.store();
        assert_eq!(s.get("b.mkv").map(|r| r.1), Some(MediaId([2; 16])));
        assert_eq!(s.rels_of(MediaId([1; 16])), ["a.mp4", "dup.mp4"]);
        assert!(matches!(
            crate::tasks::BackgroundTask::status(&ids),
            crate::tasks::TaskStatus::Finished {
                outcome: crate::tasks::Outcome::Ok,
                ..
            }
        ));
    } // dropped: the thread writes the store

    // Restarted, with one file edited (new stamp) meanwhile.
    fake.set("b.mkv", 2, 2);
    let ids = start(dir.path(), &fake);
    ids.wait_idle();
    assert_eq!(
        fake.hashed(),
        [PathBuf::from("b.mkv")],
        "only the changed file"
    );
    assert_eq!(ids.store().len(), 3);
}

#[test]
fn a_moved_file_keeps_its_id_without_a_read() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    fake.set("old/a.mp4", 5, 7);
    let ids = start(dir.path(), &fake);
    ids.wait_idle();
    fake.hashed();

    fake.rename("old/a.mp4", "new/b.mp4");
    // The catalogue sends removals first in a batch.
    ids.notify(MetaChange::Gone {
        rel: "old/a.mp4".into(),
    });
    ids.notify(seen("new/b.mp4"));
    ids.wait_idle();
    assert!(fake.hashed().is_empty());
    assert_eq!(ids.store().rels_of(MediaId([7; 16])), ["new/b.mp4"]);
    assert_eq!(ids.store().get("old/a.mp4"), None);

    // Also when the move happened while the server was down.
    drop(ids);
    fake.rename("new/b.mp4", "elsewhere/c.mp4");
    let ids = start(dir.path(), &fake);
    ids.wait_idle();
    assert!(fake.hashed().is_empty());
    assert_eq!(ids.store().rels_of(MediaId([7; 16])), ["elsewhere/c.mp4"]);
}

#[test]
fn changes_rehash_and_removals_drop() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    fake.set("a.mp4", 1, 1);
    fake.set("b.mp4", 1, 2);
    let ids = start(dir.path(), &fake);
    ids.wait_idle();
    fake.hashed();

    fake.set("a.mp4", 2, 3); // replaced by a different video
    ids.notify(seen("a.mp4"));
    ids.notify(seen("a.mp4")); // a burst of events hashes once
    ids.notify(MetaChange::Gone {
        rel: "b.mp4".into(),
    });
    ids.wait_idle();
    assert_eq!(fake.hashed(), [PathBuf::from("a.mp4")]);
    assert_eq!(
        ids.store().id_of(
            "a.mp4",
            Some(Stamp {
                mtime_ns: 2,
                size: 100
            })
        ),
        Some(MediaId([3; 16]))
    );
    assert_eq!(ids.store().get("b.mp4"), None);
}

#[test]
fn ensure_hashes_now_and_then_reuses() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    let ids = start(dir.path(), &fake);
    ids.wait_idle();
    fake.set("late.mp4", 1, 9); // not seen by the pass yet
    let path = Path::new("late.mp4");
    assert_eq!(ids.ensure("late.mp4", path).unwrap(), MediaId([9; 16]));
    assert_eq!(ids.ensure("late.mp4", path).unwrap(), MediaId([9; 16]));
    assert_eq!(fake.hashed().len(), 1);
    assert!(ids.ensure("missing.mp4", Path::new("missing.mp4")).is_err());
}

#[test]
fn an_empty_library_drops_nothing() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    fake.set("a.mp4", 1, 1);
    drop({
        let ids = start(dir.path(), &fake);
        ids.wait_idle();
        ids
    });
    let empty = Arc::new(Fake::default()); // drive not mounted
    let ids = start(dir.path(), &empty);
    ids.wait_idle();
    assert_eq!(ids.store().len(), 1);
    assert!(matches!(
        crate::tasks::BackgroundTask::status(&ids),
        crate::tasks::TaskStatus::Finished {
            outcome: crate::tasks::Outcome::Failed(_),
            ..
        }
    ));
}

#[derive(Default)]
struct Sink(Mutex<Vec<(String, MediaId)>>);

impl super::worker::IdSink for Sink {
    fn ready(&self, rel: &str, _path: &Path, _stamp: Stamp, id: MediaId) {
        self.0.lock().unwrap().push((rel.to_owned(), id));
    }
}

impl Sink {
    fn take(&self) -> Vec<(String, MediaId)> {
        let mut v = std::mem::take(&mut *self.0.lock().unwrap());
        v.sort();
        v
    }
}

#[test]
fn new_ids_are_handed_off_but_known_ones_are_not() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    fake.set("a.mp4", 1, 1);
    let sink = Arc::new(Sink::default());
    let start = |sink: &Arc<Sink>| {
        MediaIds::start_with_sink(
            Arc::new(IdStore::open(dir.path()).unwrap()),
            Arc::new(Arc::clone(&fake)),
            fake.list(),
            Arc::new(SystemClock),
            Some(Arc::<Sink>::clone(sink)),
        )
        .unwrap()
    };
    let ids = start(&sink);
    ids.wait_idle();
    assert_eq!(sink.take(), [("a.mp4".to_owned(), MediaId([1; 16]))]);

    // A move: carried over, and handed off under its new name.
    fake.rename("a.mp4", "b.mp4");
    ids.notify(MetaChange::Gone {
        rel: "a.mp4".into(),
    });
    ids.notify(seen("b.mp4"));
    ids.wait_idle();
    assert_eq!(sink.take(), [("b.mp4".to_owned(), MediaId([1; 16]))]);

    // An edit: hashed again and handed off.
    fake.set("b.mp4", 2, 3);
    ids.notify(seen("b.mp4"));
    ids.wait_idle();
    assert_eq!(sink.take(), [("b.mp4".to_owned(), MediaId([3; 16]))]);

    // ensure() hands off what it returns.
    fake.set("c.mp4", 9, 4);
    assert_eq!(
        ids.ensure("c.mp4", Path::new("c.mp4")).unwrap(),
        MediaId([4; 16])
    );
    assert_eq!(sink.take(), [("c.mp4".to_owned(), MediaId([4; 16]))]);

    // A restart's scan finds nothing new, so hands off nothing: the
    // features pass walks the ID store itself.
    ids.flush().unwrap();
    drop(ids);
    let ids = start(&sink);
    ids.wait_idle();
    assert_eq!(sink.take(), []);
}
