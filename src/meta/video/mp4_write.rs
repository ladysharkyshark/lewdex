//! MP4 tag writer: patches `moov/udta/meta/ilst` on a staged copy of the file.
//!
//! `mp4ameta` writes tags too, but it moves bytes to make room and, when `moov`
//! comes before `mdat` (the "faststart" layout), it reads the whole of `mdat` into
//! memory to do so. This writer keeps the file layout instead:
//!
//! * The `ilst` is followed by a `free` box that is our padding. An edit that
//!   fits in `ilst` + padding leaves every box where it was, so only the few
//!   blocks that hold the tags change, and on a copy-on-write filesystem the rest
//!   of the (cloned) file keeps sharing blocks with the original.
//! * An edit that does not fit grows `moov` by [`SLACK`] bytes of fresh padding,
//!   which moves everything behind `moov`. That is one full rewrite (the chunk
//!   offsets in `stco`/`co64` are fixed up); the edits after it fit again.
//! * When `moov` is the last box nothing is behind it, so growing and shrinking
//!   is always a tail patch and no padding is added.
//!
//! Every item in the `ilst` that is not one of the keys being written, and every
//! other box in the file, is kept byte for byte. Streams are never touched.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use super::mp4::COVER_KEY;
use crate::meta::{
    MetaError,
    model::CoverEdit,
    normalize::RawWrite,
    stage::{self, Stager},
};

/// Padding added when an edit does not fit. Plenty for any text edit; a cover
/// that does not fit simply costs another rewrite.
const SLACK: usize = 32 * 1024;
/// Padding larger than this is reclaimed when that is free (`moov` is last).
const MAX_KEEP: usize = 256 * 1024;
/// Largest `moov` we are willing to hold in memory.
const MEM_LIMIT: u64 = 512 << 20;

fn parse_err(m: impl Into<String>) -> MetaError {
    MetaError::Parse(m.into())
}

fn unsupported(m: impl Into<String>) -> MetaError {
    MetaError::Unsupported(m.into())
}

// ------------------------------------------------------------------ boxes

#[derive(Clone, Copy, Debug)]
struct Bx {
    start: u64,
    hdr: u64,
    size: u64,
    typ: [u8; 4],
}

impl Bx {
    fn end(&self) -> u64 {
        self.start + self.size
    }
}

fn top_level(f: &mut File, len: u64) -> Result<Vec<Bx>, MetaError> {
    let mut out = Vec::new();
    let mut pos = 0u64;
    while len - pos >= 8 {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        let n = (len - pos).min(16) as usize;
        f.read_exact(&mut h[..n])?;
        let typ = [h[4], h[5], h[6], h[7]];
        let (hdr, mut size) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
            0 => (8, len - pos),
            1 if n >= 16 => (
                16,
                u64::from_be_bytes(h[8..16].try_into().expect("8 bytes")),
            ),
            1 => return Err(parse_err("truncated box header")),
            s => (8, u64::from(s)),
        };
        if size < hdr {
            return Err(parse_err("box smaller than its own header"));
        }
        if pos + size > len {
            if typ == *b"mdat" {
                size = len - pos; // a truncated download: keep what is there
            } else {
                return Err(parse_err(format!(
                    "{} box runs past the end of the file",
                    String::from_utf8_lossy(&typ)
                )));
            }
        }
        out.push(Bx {
            start: pos,
            hdr,
            size,
            typ,
        });
        pos += size;
    }
    Ok(out)
}

/// A child box inside an in-memory parent. `off` is relative to the buffer.
#[derive(Clone, Copy, Debug)]
struct Kid {
    off: usize,
    size: usize,
    typ: [u8; 4],
}

impl Kid {
    fn end(&self) -> usize {
        self.off + self.size
    }
}

fn kids(buf: &[u8], from: usize, to: usize) -> Result<Vec<Kid>, MetaError> {
    let mut out = Vec::new();
    let mut p = from;
    while p + 8 <= to {
        let s = u32::from_be_bytes(buf[p..p + 4].try_into().expect("4 bytes")) as usize;
        let typ = [buf[p + 4], buf[p + 5], buf[p + 6], buf[p + 7]];
        let size = match s {
            0 => to - p,
            1 => return Err(unsupported("64-bit box inside moov")),
            s => s,
        };
        if size < 8 || p + size > to {
            return Err(parse_err("malformed box inside moov"));
        }
        out.push(Kid { off: p, size, typ });
        p += size;
    }
    Ok(out)
}

fn first<'a>(ks: &'a [Kid], typ: &[u8; 4]) -> Option<&'a Kid> {
    ks.iter().find(|k| k.typ == *typ)
}

fn put_box(typ: &[u8; 4], body: &[u8]) -> Result<Vec<u8>, MetaError> {
    let size = u32::try_from(body.len() + 8).map_err(|_| unsupported("box larger than 4 GiB"))?;
    let mut v = Vec::with_capacity(body.len() + 8);
    v.extend_from_slice(&size.to_be_bytes());
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    Ok(v)
}

/// A `free` box of exactly `total` bytes (0 or at least 8).
fn free_box(total: usize) -> Vec<u8> {
    debug_assert!(total == 0 || total >= 8);
    if total == 0 {
        return Vec::new();
    }
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&(total as u32).to_be_bytes());
    v.extend_from_slice(b"free");
    v.resize(total, 0);
    v
}

// ------------------------------------------------------------------ ilst items

struct Item {
    key: String,
    bytes: Vec<u8>,
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn item_key(ilst: &[u8], k: &Kid) -> Result<String, MetaError> {
    if k.typ != *b"----" {
        return Ok(latin1(&k.typ));
    }
    let parts = kids(ilst, k.off + 8, k.end())?;
    let text = |t: &[u8; 4]| -> Option<String> {
        let p = first(&parts, t)?;
        (p.size >= 12).then(|| String::from_utf8_lossy(&ilst[p.off + 12..p.end()]).into_owned())
    };
    match (text(b"mean"), text(b"name")) {
        (Some(mean), Some(name)) => Ok(format!("----:{mean}:{name}")),
        _ => Ok("----".to_owned()), // a freeform item we cannot name: kept, never edited
    }
}

fn parse_items(ilst: &[u8], from: usize, to: usize) -> Result<Vec<Item>, MetaError> {
    kids(ilst, from, to)?
        .iter()
        .map(|k| {
            Ok(Item {
                key: item_key(ilst, k)?,
                bytes: ilst[k.off..k.end()].to_vec(),
            })
        })
        .collect()
}

fn data_box(kind: u32, payload: &[u8]) -> Result<Vec<u8>, MetaError> {
    let mut body = Vec::with_capacity(8 + payload.len());
    body.extend_from_slice(&kind.to_be_bytes());
    body.extend_from_slice(&[0; 4]); // locale
    body.extend_from_slice(payload);
    put_box(b"data", &body)
}

fn build_item(key: &str, datas: &[Vec<u8>]) -> Result<Vec<u8>, MetaError> {
    let mut body = Vec::new();
    let typ: [u8; 4] = if let Some(rest) = key.strip_prefix("----:") {
        let (mean, name) = rest
            .split_once(':')
            .ok_or_else(|| parse_err(format!("bad key {key}")))?;
        for (t, v) in [(b"mean", mean), (b"name", name)] {
            let mut b = vec![0u8; 4]; // version + flags
            b.extend_from_slice(v.as_bytes());
            body.extend(put_box(t, &b)?);
        }
        *b"----"
    } else {
        let bytes: Vec<u8> = key
            .chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect::<Option<_>>()
            .ok_or_else(|| parse_err(format!("bad key {key}")))?;
        <[u8; 4]>::try_from(bytes).map_err(|_| parse_err(format!("bad key {key}")))?
    };
    for d in datas {
        body.extend_from_slice(d);
    }
    put_box(&typ, &body)
}

/// Replaces (or removes, with `None`) every item named `key`, keeping the place
/// of the first one.
fn set(items: &mut Vec<Item>, key: &str, new: Option<Vec<u8>>) {
    let at = items.iter().position(|i| i.key == key);
    items.retain(|i| i.key != key);
    if let Some(bytes) = new {
        items.insert(
            at.unwrap_or(items.len()),
            Item {
                key: key.to_owned(),
                bytes,
            },
        );
    }
}

fn apply(items: &mut Vec<Item>, writes: &[RawWrite], cover: &CoverEdit) -> Result<(), MetaError> {
    for w in writes {
        match &w.values {
            Some(values) if !values.is_empty() => {
                let datas = values
                    .iter()
                    .map(|v| data_box(1, v.as_bytes()))
                    .collect::<Result<Vec<_>, _>>()?;
                set(items, w.key, Some(build_item(w.key, &datas)?));
            }
            _ => {
                set(items, w.key, None);
                for k in w.also_remove {
                    set(items, k, None);
                }
            }
        }
    }
    match cover {
        CoverEdit::Keep => {}
        CoverEdit::Remove => {
            set(items, COVER_KEY, None);
            set(items, "covr", None);
        }
        CoverEdit::Set(c) => {
            let d = data_box(0, &c.bytes)?;
            set(items, COVER_KEY, Some(build_item(COVER_KEY, &[d])?));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ chunk offsets

/// Adds `d` to every chunk offset that points at or after `moov_end` (data that
/// moves when `moov` changes size).
fn shift_offsets(buf: &mut [u8], moov_end: u64, d: i64) -> Result<(), MetaError> {
    fn walk(
        buf: &mut [u8],
        from: usize,
        to: usize,
        moov_end: u64,
        d: i64,
    ) -> Result<(), MetaError> {
        for k in kids(buf, from, to)? {
            match &k.typ {
                b"trak" | b"mdia" | b"minf" | b"stbl" => {
                    walk(buf, k.off + 8, k.end(), moov_end, d)?
                }
                b"stco" | b"co64" => {
                    let wide = k.typ == *b"co64";
                    let w = if wide { 8 } else { 4 };
                    if k.size < 16 {
                        return Err(parse_err("short chunk offset table"));
                    }
                    let n = u32::from_be_bytes(
                        buf[k.off + 12..k.off + 16].try_into().expect("4 bytes"),
                    ) as usize;
                    if 16usize.saturating_add(n.saturating_mul(w)) > k.size {
                        return Err(parse_err("chunk offset table runs past its box"));
                    }
                    for i in 0..n {
                        let at = k.off + 16 + i * w;
                        let v = if wide {
                            u64::from_be_bytes(buf[at..at + 8].try_into().expect("8 bytes"))
                        } else {
                            u64::from(u32::from_be_bytes(
                                buf[at..at + 4].try_into().expect("4 bytes"),
                            ))
                        };
                        if v < moov_end {
                            continue;
                        }
                        let nv = v
                            .checked_add_signed(d)
                            .ok_or_else(|| parse_err("chunk offset out of range"))?;
                        if wide {
                            buf[at..at + 8].copy_from_slice(&nv.to_be_bytes());
                        } else {
                            let nv = u32::try_from(nv).map_err(|_| {
                                unsupported("the new chunk offsets need a co64 table")
                            })?;
                            buf[at..at + 4].copy_from_slice(&nv.to_be_bytes());
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    let len = buf.len();
    walk(buf, 8, len, moov_end, d)
}

// ------------------------------------------------------------------ save

fn splice(
    buf: &mut Vec<u8>,
    at: usize,
    remove: usize,
    insert: &[u8],
    ancestors: &[usize],
) -> Result<(), MetaError> {
    let delta = insert.len() as i64 - remove as i64;
    buf.splice(at..at + remove, insert.iter().copied());
    for &a in ancestors {
        let old = i64::from(u32::from_be_bytes(
            buf[a..a + 4].try_into().expect("4 bytes"),
        ));
        let new = u32::try_from(old + delta).map_err(|_| unsupported("moov would exceed 4 GiB"))?;
        buf[a..a + 4].copy_from_slice(&new.to_be_bytes());
    }
    Ok(())
}

fn copy_range(src: &mut File, start: u64, len: u64, dst: &mut File) -> io::Result<()> {
    src.seek(SeekFrom::Start(start))?;
    io::copy(&mut Read::take(&mut *src, len), dst)?;
    Ok(())
}

/// Boxes that may sit behind `moov` when it has to move: plain data and padding.
fn movable(typ: &[u8; 4]) -> bool {
    matches!(typ, b"mdat" | b"free" | b"skip" | b"wide")
}

pub fn save(
    src: &Path,
    dst: &Path,
    writes: &[RawWrite],
    cover: &CoverEdit,
    stage: &Stager,
) -> Result<(), MetaError> {
    let mut f = File::open(src)?;
    let len = f.metadata()?.len();
    let tops = top_level(&mut f, len)?;
    let moov_i = tops
        .iter()
        .position(|b| b.typ == *b"moov")
        .ok_or_else(|| parse_err("no moov box"))?;
    let moov = tops[moov_i];
    if moov.hdr != 8 {
        return Err(unsupported("moov with a 64-bit size"));
    }
    if moov.size > MEM_LIMIT {
        return Err(unsupported("moov box is too large to edit"));
    }
    let moov_last = moov.end() == len;

    let mut buf = vec![0u8; moov.size as usize];
    f.seek(SeekFrom::Start(moov.start))?;
    f.read_exact(&mut buf)?;

    // ---- find moov/udta/meta/ilst (+ the padding after it)
    let moov_kids = kids(&buf, 8, buf.len())?;
    let udta = first(&moov_kids, b"udta").copied();
    let udta_kids = match &udta {
        Some(u) => kids(&buf, u.off + 8, u.end())?,
        None => Vec::new(),
    };
    let meta = first(&udta_kids, b"meta").copied();
    let meta_kids = match &meta {
        Some(m) => {
            if buf.get(m.off + 8..m.off + 12) != Some(&[0, 0, 0, 0]) {
                return Err(unsupported(
                    "meta box without version/flags (QuickTime style)",
                ));
            }
            kids(&buf, m.off + 12, m.end())?
        }
        None => Vec::new(),
    };
    let ilst = first(&meta_kids, b"ilst").copied();

    // ---- new items
    let mut items = match &ilst {
        Some(i) => parse_items(&buf, i.off + 8, i.end())?,
        None => Vec::new(),
    };
    apply(&mut items, writes, cover)?;
    let ilst_body: Vec<u8> = items.iter().flat_map(|i| i.bytes.iter().copied()).collect();
    let new_ilst = put_box(b"ilst", &ilst_body)?;

    // ---- how it fits: replace ilst (+ the padding behind it) in place when possible
    let (at, remove, wrap_in, ancestors): (usize, usize, Wrap, Vec<usize>) =
        match (&udta, &meta, &ilst) {
            (_, Some(m), Some(i)) => {
                let mut end = i.end();
                for k in meta_kids.iter().filter(|k| k.off >= i.end()) {
                    if k.off == end && (k.typ == *b"free" || k.typ == *b"skip") {
                        end = k.end();
                    } else {
                        break;
                    }
                }
                (
                    i.off,
                    end - i.off,
                    Wrap::None,
                    vec![0, udta.expect("udta").off, m.off],
                )
            }
            (_, Some(m), None) => (
                m.end(),
                0,
                Wrap::None,
                vec![0, udta.expect("udta").off, m.off],
            ),
            (Some(u), None, _) => (u.end(), 0, Wrap::Meta, vec![0, u.off]),
            (None, _, _) => (moov.size as usize, 0, Wrap::Udta, vec![0]),
        };
    let neutral = remove as i64 - new_ilst.len() as i64;
    let fits = remove > 0 && (neutral == 0 || neutral >= 8);
    let pad = if fits && !(moov_last && neutral as usize > MAX_KEEP) {
        neutral as usize
    } else if moov_last {
        0
    } else {
        SLACK
    };
    let mut region = new_ilst;
    region.extend(free_box(pad));
    let insert = match wrap_in {
        Wrap::None => region,
        Wrap::Meta => wrap_meta(&region)?,
        Wrap::Udta => put_box(b"udta", &wrap_meta(&region)?)?,
    };
    let d = insert.len() as i64 - remove as i64;

    // ---- moving the data behind moov: fix chunk offsets, refuse layouts we cannot fix
    if d != 0 && !moov_last {
        if let Some(bad) = tops[moov_i + 1..].iter().find(|b| !movable(&b.typ)) {
            return Err(unsupported(format!(
                "cannot grow moov in a file with a {} box behind it",
                String::from_utf8_lossy(&bad.typ)
            )));
        }
        shift_offsets(&mut buf, moov.end(), d)?;
    }
    splice(&mut buf, at, remove, &insert, &ancestors)?;
    debug_assert_eq!(buf.len() as i64, moov.size as i64 + d);

    // ---- write
    if d == 0 || moov_last {
        // Nothing behind moov moves: patch the working copy.
        stage.stage_copy(src, dst)?;
        let mut w = fs::OpenOptions::new().read(true).write(true).open(dst)?;
        stage::patch(&mut w, moov.start, &buf)?;
        if d != 0 {
            w.set_len(moov.start + buf.len() as u64)?;
        }
    } else {
        // moov grew or shrank and data follows it: one rewrite, with fresh padding.
        stage.ensure_space(dst, len.saturating_add_signed(d))?;
        let mut w = File::create(dst)?;
        copy_range(&mut f, 0, moov.start, &mut w)?;
        io::Write::write_all(&mut w, &buf)?;
        copy_range(&mut f, moov.end(), len - moov.end(), &mut w)?;
        if let Ok(m) = fs::metadata(src) {
            let _ = fs::set_permissions(dst, m.permissions());
        }
    }
    Ok(())
}

enum Wrap {
    None,
    Meta,
    Udta,
}

/// `meta` (full box) holding a `hdlr` for iTunes-style metadata and `rest`.
fn wrap_meta(rest: &[u8]) -> Result<Vec<u8>, MetaError> {
    let mut hdlr_body = vec![0u8; 8]; // version/flags, predefined
    hdlr_body.extend_from_slice(b"mdir");
    hdlr_body.extend_from_slice(b"appl");
    hdlr_body.extend_from_slice(&[0u8; 9]); // reserved + empty name
    let mut body = vec![0u8; 4]; // version/flags
    body.extend(put_box(b"hdlr", &hdlr_body)?);
    body.extend_from_slice(rest);
    put_box(b"meta", &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{normalize::RawWrite, stage::PATCH_BLOCK};
    use std::process::Command;

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("pv-mp4w-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn p(&self, n: &str) -> std::path::PathBuf {
            self.0.join(n)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 6 s of noisy video so mdat is a few MB, with or without faststart and tags.
    fn clip(out: &Path, faststart: bool, tags: bool) {
        let mut c = Command::new("ffmpeg");
        c.args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=15,noise=alls=40:allf=t",
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=duration=6",
            "-t",
            "6",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-b:v",
            "3M",
        ])
        .args(["-c:a", "aac", "-pix_fmt", "yuv420p"])
        .args([
            "-movflags",
            if faststart {
                "+faststart"
            } else {
                "-faststart"
            },
        ]);
        if tags {
            c.args([
                "-metadata",
                "title=Old",
                "-metadata",
                "artist=Someone",
                "-metadata",
                "comment=old note",
            ]);
        } else {
            c.args([
                "-map_metadata",
                "-1",
                "-fflags",
                "+bitexact",
                "-flags:v",
                "+bitexact",
                "-flags:a",
                "+bitexact",
            ]);
        }
        assert!(c.arg(out).status().unwrap().success());
    }

    fn decodes(p: &Path) -> bool {
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(p)
            .args(["-f", "null", "-"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stderr.is_empty())
    }

    fn rw(key: &'static str, v: &[&str]) -> RawWrite {
        RawWrite {
            field: crate::meta::model::Field::Title,
            key,
            values: Some(v.iter().map(|s| (*s).to_owned()).collect()),
            also_remove: &[],
        }
    }

    fn differing_blocks(a: &Path, b: &Path) -> usize {
        let (x, y) = (fs::read(a).unwrap(), fs::read(b).unwrap());
        let n = x.len().max(y.len()).div_ceil(PATCH_BLOCK as usize);
        (0..n)
            .filter(|i| {
                let r = |v: &Vec<u8>| {
                    v.get(i * PATCH_BLOCK as usize..((i + 1) * PATCH_BLOCK as usize).min(v.len()))
                        .map(<[u8]>::to_vec)
                };
                r(&x) != r(&y)
            })
            .count()
    }

    fn edit(from: &Path, to: &Path, writes: &[RawWrite], cover: &CoverEdit, st: &Stager) {
        let _ = fs::remove_file(to);
        save(from, to, writes, cover, st).unwrap();
    }

    fn title(p: &Path) -> Option<String> {
        mp4ameta::Tag::read_from_path(p)
            .unwrap()
            .title()
            .map(str::to_owned)
    }

    #[test]
    fn faststart_first_edit_rewrites_once_then_edits_stay_in_place() {
        if !have_ffmpeg() {
            return;
        }
        for st in [Stager::new(), Stager::copy_only()] {
            let d = Dir::new("fast");
            let (a, b, c) = (d.p("a.mp4"), d.p("b.mp4"), d.p("c.mp4"));
            clip(&a, true, true);
            let long = "A rather longer title than the one before, so the tag atom has to grow";
            edit(&a, &b, &[rw("©nam", &[long])], &CoverEdit::Keep, &st);
            assert!(decodes(&b), "chunk offsets must still point at the samples");
            assert_eq!(title(&b).as_deref(), Some(long));
            // the artist and comment that were there before are untouched
            let tag = mp4ameta::Tag::read_from_path(&b).unwrap();
            assert_eq!(tag.artist(), Some("Someone"));
            assert_eq!(tag.comment(), Some("old note"));
            assert!(fs::metadata(&b).unwrap().len() > fs::metadata(&a).unwrap().len());

            // second edit: different text, fits the padding -> same size, a block or two differ
            edit(&b, &c, &[rw("©nam", &["Short"])], &CoverEdit::Keep, &st);
            assert!(decodes(&c));
            assert_eq!(title(&c).as_deref(), Some("Short"));
            assert_eq!(
                fs::metadata(&b).unwrap().len(),
                fs::metadata(&c).unwrap().len(),
                "size must not change"
            );
            let n = differing_blocks(&b, &c);
            assert!((1..=3).contains(&n), "{n} blocks differ");
        }
    }

    #[test]
    fn moov_last_edits_only_touch_the_tail() {
        if !have_ffmpeg() {
            return;
        }
        let d = Dir::new("tail");
        let (a, b) = (d.p("a.mp4"), d.p("b.mp4"));
        clip(&a, false, true);
        let tops = top_level(
            &mut File::open(&a).unwrap(),
            fs::metadata(&a).unwrap().len(),
        )
        .unwrap();
        assert_eq!(
            &tops.last().unwrap().typ,
            b"moov",
            "test needs moov at the end"
        );
        let long = "x".repeat(3000);
        edit(
            &a,
            &b,
            &[rw("©nam", &[&long])],
            &CoverEdit::Keep,
            &Stager::new(),
        );
        assert!(decodes(&b));
        assert_eq!(title(&b).as_deref(), Some(long.as_str()));
        let moov_blocks = (tops.last().unwrap().size / PATCH_BLOCK) as usize + 3;
        assert!(
            differing_blocks(&a, &b) <= moov_blocks,
            "only moov may change"
        );
    }

    #[test]
    fn creates_the_tag_boxes_when_the_file_has_none() {
        if !have_ffmpeg() {
            return;
        }
        for fast in [true, false] {
            let d = Dir::new(if fast { "bare-fast" } else { "bare-tail" });
            let (a, b) = (d.p("a.mp4"), d.p("b.mp4"));
            clip(&a, fast, false);
            assert!(mp4ameta::Tag::read_from_path(&a).unwrap().title().is_none());
            edit(
                &a,
                &b,
                &[rw("©nam", &["Brand new"]), rw("desc", &["d"])],
                &CoverEdit::Keep,
                &Stager::new(),
            );
            assert!(decodes(&b));
            let t = mp4ameta::Tag::read_from_path(&b).unwrap();
            assert_eq!(t.title(), Some("Brand new"));
            assert_eq!(t.description(), Some("d"));
        }
    }

    #[test]
    fn freeform_multi_value_clear_and_cover_round_trip() {
        if !have_ffmpeg() {
            return;
        }
        let d = Dir::new("misc");
        let (a, b, c, e) = (d.p("a.mp4"), d.p("b.mp4"), d.p("c.mp4"), d.p("e.mp4"));
        clip(&a, true, true);
        let cover = crate::meta::model::Cover {
            mime: "image/webp".into(),
            bytes: (0..60_000u32).map(|i| (i * 7) as u8).collect(),
        };
        edit(
            &a,
            &b,
            &[
                rw("----:com.pornvault:source", &["https://example.com/a"]),
                rw("©ART", &["Ann", "Bo"]),
            ],
            &CoverEdit::Set(cover.clone()),
            &Stager::new(),
        );
        assert!(decodes(&b));
        let t = mp4ameta::Tag::read_from_path(&b).unwrap();
        assert_eq!(t.artists().collect::<Vec<_>>(), ["Ann", "Bo"]);
        let ours = mp4ameta::DataIdent::freeform("com.pornvault", "source");
        assert_eq!(
            t.strings_of(&ours).collect::<Vec<_>>(),
            ["https://example.com/a"]
        );
        let cov = mp4ameta::DataIdent::freeform("com.pornvault", "cover");
        assert!(
            matches!(t.data_of(&cov).next(), Some(mp4ameta::Data::Reserved(x)) if *x == cover.bytes)
        );

        // clear the comment with its fallbacks and drop the cover
        let clear = RawWrite {
            field: crate::meta::model::Field::Description,
            key: "desc",
            values: None,
            also_remove: &["ldes", "©cmt"],
        };
        edit(&b, &c, &[clear], &CoverEdit::Remove, &Stager::new());
        assert!(decodes(&c));
        let t = mp4ameta::Tag::read_from_path(&c).unwrap();
        assert!(t.comment().is_none());
        assert!(t.data_of(&cov).next().is_none());
        assert_eq!(t.title(), Some("Old"), "unrelated items survive");

        // a no-op edit leaves the bytes alone
        edit(&c, &e, &[], &CoverEdit::Keep, &Stager::new());
        assert_eq!(fs::read(&c).unwrap(), fs::read(&e).unwrap());
    }

    #[test]
    fn unsupported_layouts_are_refused_instead_of_corrupted() {
        let d = Dir::new("refuse");
        let p = d.p("x.mp4");
        // ftyp, moov(empty), moof, mdat: growing moov would invalidate moof offsets
        let mut v = put_box(b"ftyp", b"isom\0\0\0\0isom").unwrap();
        v.extend(put_box(b"moov", &[]).unwrap());
        v.extend(put_box(b"moof", &[0; 8]).unwrap());
        v.extend(put_box(b"mdat", &[1; 8]).unwrap());
        fs::write(&p, v).unwrap();
        let err = save(
            &p,
            &d.p("y.mp4"),
            &[rw("©nam", &["t"])],
            &CoverEdit::Keep,
            &Stager::new(),
        )
        .unwrap_err();
        assert!(matches!(err, MetaError::Unsupported(_)), "{err}");
        assert!(!d.p("y.mp4").exists());
    }
}
