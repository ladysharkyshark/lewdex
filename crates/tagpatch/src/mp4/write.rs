//! MP4 tag writer: plans the edit of `moov/udta/meta/ilst`.
//!
//! `mp4ameta` writes tags too, but it moves bytes to make room and, when `moov`
//! comes before `mdat` (the "faststart" layout), it reads the whole of `mdat` into
//! memory to do so. This writer keeps the file layout instead:
//!
//! * The `ilst` is followed by a `free` box that is our padding. An edit that
//!   fits in `ilst` + padding leaves every box where it was, so only the few
//!   blocks that hold the tags change, and on a copy-on-write filesystem the rest
//!   of the (cloned) file keeps sharing blocks with the original.
//! * An edit that does not fit grows `moov` by [`Options::padding`] bytes of
//!   fresh padding, which moves everything behind `moov`. That is one full
//!   rewrite (the chunk offsets in `stco`/`co64` are fixed up); the edits after
//!   it fit again.
//! * When `moov` is the last box nothing is behind it, so growing and shrinking
//!   is always a tail patch and no padding is added.
//!
//! Every item in the `ilst` that is not one of the keys being written, and every
//! other box in the file, is kept byte for byte. Streams are never touched.

use std::io::{Read, Seek, SeekFrom};

use super::{BoxInfo, Data, Edit, Op, Options};
use crate::plan::{Piece, Plan};
use crate::{
    Error, MAX_CHILDREN, MAX_PADDING, Result, internal, malformed as parse_err, unsupported,
};

// ------------------------------------------------------------------ boxes

pub(super) fn top_level<R: Read + Seek + ?Sized>(f: &mut R, len: u64) -> Result<Vec<BoxInfo>> {
    let mut out = Vec::new();
    let mut pos = 0u64;
    // `pos <= len` throughout: it only advances to the end of a box that ends
    // inside the file.
    while len.saturating_sub(pos) >= 8 {
        let left = len.saturating_sub(pos);
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        let n = usize::try_from(left.min(16)).unwrap_or(16);
        f.read_exact(h.get_mut(..n).unwrap_or_default())?;
        let [s0, s1, s2, s3, t0, t1, t2, t3, large @ ..] = h;
        let typ = [t0, t1, t2, t3];
        let (hdr, mut size) = match u32::from_be_bytes([s0, s1, s2, s3]) {
            0 => (8, left),
            1 if n >= 16 => (16, u64::from_be_bytes(large)),
            1 => return Err(parse_err("truncated box header")),
            s => (8, u64::from(s)),
        };
        if size < hdr {
            return Err(parse_err("box smaller than its own header"));
        }
        if size > left {
            if typ == *b"mdat" {
                size = left; // a truncated download: keep what is there
            } else {
                return Err(parse_err(format!(
                    "{} box runs past the end of the file",
                    String::from_utf8_lossy(&typ)
                )));
            }
        }
        if out.len() == MAX_CHILDREN {
            return Err(unsupported("too many top-level boxes"));
        }
        out.push(BoxInfo {
            start: pos,
            header_len: hdr,
            size,
            typ,
        });
        pos = pos.saturating_add(size);
    }
    Ok(out)
}

// ------------------------------------------------------------------ bytes

/// `buf[from..to]`, or an error when the range is not inside `buf`.
fn sl(buf: &[u8], from: usize, to: usize) -> Result<&[u8]> {
    buf.get(from..to)
        .ok_or_else(|| parse_err("box runs outside its parent"))
}

fn chunk<const N: usize>(buf: &[u8], at: usize) -> Result<[u8; N]> {
    buf.get(at..)
        .and_then(|b| b.first_chunk::<N>())
        .copied()
        .ok_or_else(|| parse_err("box runs outside its parent"))
}

fn chunk_mut<const N: usize>(buf: &mut [u8], at: usize) -> Result<&mut [u8; N]> {
    buf.get_mut(at..)
        .and_then(|b| b.first_chunk_mut::<N>())
        .ok_or_else(|| parse_err("box runs outside its parent"))
}

fn be32(buf: &[u8], at: usize) -> Result<u32> {
    chunk::<4>(buf, at).map(u32::from_be_bytes)
}

/// A child box inside an in-memory parent. `off` is relative to the buffer.
#[derive(Clone, Copy, Debug)]
struct Kid {
    off: usize,
    size: usize,
    typ: [u8; 4],
}

impl Kid {
    /// `kids` only makes boxes that end inside their parent, so this never
    /// saturates.
    fn end(&self) -> usize {
        self.off.saturating_add(self.size)
    }
    /// Where the payload starts (after the 8-byte header).
    fn body(&self) -> usize {
        self.off.saturating_add(8)
    }
}

fn kids(buf: &[u8], from: usize, to: usize) -> Result<Vec<Kid>> {
    let mut out = Vec::new();
    let mut p = from;
    while to.saturating_sub(p) >= 8 {
        let room = to.saturating_sub(p);
        let s = usize::try_from(be32(buf, p)?)
            .map_err(|_| unsupported("box too large for this platform"))?;
        let typ = chunk::<4>(buf, p.saturating_add(4))?;
        let size = match s {
            0 => room,
            1 => return Err(unsupported("64-bit box inside moov")),
            s => s,
        };
        if size < 8 || size > room {
            return Err(parse_err("malformed box inside moov"));
        }
        if out.len() == MAX_CHILDREN {
            return Err(unsupported("too many boxes inside moov"));
        }
        out.push(Kid { off: p, size, typ });
        p = p.saturating_add(size);
    }
    Ok(out)
}

fn first<'a>(ks: &'a [Kid], typ: &[u8; 4]) -> Option<&'a Kid> {
    ks.iter().find(|k| k.typ == *typ)
}

fn put_box(typ: &[u8; 4], body: &[u8]) -> Result<Vec<u8>> {
    let size = body
        .len()
        .checked_add(8)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| unsupported("box larger than 4 GiB"))?;
    let mut v = Vec::with_capacity(body.len().saturating_add(8));
    v.extend_from_slice(&size.to_be_bytes());
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    Ok(v)
}

/// A `free` box of exactly `total` bytes (0 or at least 8).
fn free_box(total: usize) -> Result<Vec<u8>> {
    if total == 0 {
        return Ok(Vec::new());
    }
    let size = u32::try_from(total)
        .ok()
        .filter(|s| *s >= 8)
        .ok_or_else(|| Error::InvalidEdit(format!("cannot make a {total}-byte free box")))?;
    let mut v = crate::zeroed(total)?;
    let head = chunk_mut::<8>(&mut v, 0)?;
    let [s0, s1, s2, s3] = size.to_be_bytes();
    *head = [s0, s1, s2, s3, b'f', b'r', b'e', b'e'];
    Ok(v)
}

// ------------------------------------------------------------------ ilst items

struct Item {
    key: String,
    bytes: Vec<u8>,
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn item_key(ilst: &[u8], k: &Kid) -> Result<String> {
    if k.typ != *b"----" {
        return Ok(latin1(&k.typ));
    }
    let parts = kids(ilst, k.body(), k.end())?;
    let text = |t: &[u8; 4]| -> Option<String> {
        let p = first(&parts, t)?;
        // a full box: 8-byte header, 4 bytes of version/flags, then the text
        let b = sl(ilst, p.off.checked_add(12)?, p.end()).ok()?;
        Some(String::from_utf8_lossy(b).into_owned())
    };
    match (text(b"mean"), text(b"name")) {
        (Some(mean), Some(name)) => Ok(format!("----:{mean}:{name}")),
        _ => Ok("----".to_owned()), // a freeform item we cannot name: kept, never edited
    }
}

fn parse_items(ilst: &[u8], from: usize, to: usize) -> Result<Vec<Item>> {
    kids(ilst, from, to)?
        .iter()
        .map(|k| {
            Ok(Item {
                key: item_key(ilst, k)?,
                bytes: sl(ilst, k.off, k.end())?.to_vec(),
            })
        })
        .collect()
}

fn data_box(kind: u32, payload: &[u8]) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(payload.len().saturating_add(8));
    body.extend_from_slice(&kind.to_be_bytes());
    body.extend_from_slice(&[0; 4]); // locale
    body.extend_from_slice(payload);
    put_box(b"data", &body)
}

fn build_item(key: &str, datas: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let typ: [u8; 4] = if let Some(rest) = key.strip_prefix("----:") {
        let (mean, name) = rest
            .split_once(':')
            .ok_or_else(|| Error::InvalidEdit(format!("bad key {key}")))?;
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
            .ok_or_else(|| Error::InvalidEdit(format!("bad key {key}")))?;
        <[u8; 4]>::try_from(bytes).map_err(|_| Error::InvalidEdit(format!("bad key {key}")))?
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
        // Everything in front of the first match survives the `retain`, so
        // `at <= items.len()`; `min` keeps `insert` in bounds regardless.
        items.insert(
            at.unwrap_or(items.len()).min(items.len()),
            Item {
                key: key.to_owned(),
                bytes,
            },
        );
    }
}

fn apply(items: &mut Vec<Item>, edit: &Edit) -> Result<()> {
    for op in &edit.ops {
        match op {
            Op::Set(key, datas) => {
                let datas = datas
                    .iter()
                    .map(|d| match d {
                        Data::Text(t) => data_box(1, t.as_bytes()),
                        Data::Binary(b) => data_box(0, b),
                    })
                    .collect::<Result<Vec<_>>>()?;
                set(items, key, Some(build_item(key, &datas)?));
            }
            Op::Remove(key) => set(items, key, None),
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ chunk offsets

/// Adds `d` to every chunk offset that points at or after `moov_end` (data that
/// moves when `moov` changes size).
///
/// Chunk offset tables live at `moov/trak/mdia/minf/stbl/{stco,co64}`; only that
/// path is followed. Descending into any box of those names wherever it
/// appears would let a file nest `trak`s a million deep and overflow the stack.
fn shift_offsets(buf: &mut [u8], moov_end: u64, d: i64) -> Result<()> {
    const PATH: [&[u8; 4]; 4] = [b"trak", b"mdia", b"minf", b"stbl"];
    fn walk(
        buf: &mut [u8],
        from: usize,
        to: usize,
        depth: usize,
        moov_end: u64,
        d: i64,
    ) -> Result<()> {
        for k in kids(buf, from, to)? {
            if let Some(next) = PATH.get(depth) {
                if k.typ == **next {
                    walk(buf, k.body(), k.end(), depth.saturating_add(1), moov_end, d)?;
                }
                continue;
            }
            if k.typ == *b"stco" || k.typ == *b"co64" {
                shift_table(buf, k, moov_end, d)?;
            }
        }
        Ok(())
    }
    let len = buf.len();
    walk(buf, 8, len, 0, moov_end, d)
}

fn shift_table(buf: &mut [u8], k: Kid, moov_end: u64, d: i64) -> Result<()> {
    let wide = k.typ == *b"co64";
    let w: usize = if wide { 8 } else { 4 };
    if k.size < 16 {
        return Err(parse_err("short chunk offset table"));
    }
    let n = usize::try_from(be32(buf, k.off.saturating_add(12))?)
        .map_err(|_| unsupported("chunk offset table too large for this platform"))?;
    let table_end = n
        .checked_mul(w)
        .and_then(|t| t.checked_add(16))
        .filter(|e| *e <= k.size)
        .ok_or_else(|| parse_err("chunk offset table runs past its box"))?;
    let table = buf
        .get_mut(k.off.saturating_add(16)..k.off.saturating_add(table_end))
        .ok_or_else(|| parse_err("chunk offset table runs past its box"))?;
    for entry in table.chunks_exact_mut(w) {
        let v = match &*entry {
            [a, b, c, e] => u64::from(u32::from_be_bytes([*a, *b, *c, *e])),
            _ => u64::from_be_bytes(chunk::<8>(entry, 0)?),
        };
        if v < moov_end {
            continue;
        }
        let nv = v
            .checked_add_signed(d)
            .ok_or_else(|| parse_err("chunk offset out of range"))?;
        if wide {
            entry.copy_from_slice(&nv.to_be_bytes());
        } else {
            let nv = u32::try_from(nv)
                .map_err(|_| unsupported("the new chunk offsets need a co64 table"))?;
            entry.copy_from_slice(&nv.to_be_bytes());
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ save

fn splice(
    buf: &mut Vec<u8>,
    at: usize,
    remove: usize,
    insert: &[u8],
    ancestors: &[usize],
) -> Result<()> {
    let delta = i64::try_from(insert.len())
        .ok()
        .zip(i64::try_from(remove).ok())
        .and_then(|(i, r)| i.checked_sub(r))
        .ok_or_else(|| unsupported("moov would exceed 4 GiB"))?;
    let end = at
        .checked_add(remove)
        .filter(|e| *e <= buf.len())
        .ok_or_else(|| internal("splice outside moov"))?;
    buf.splice(at..end, insert.iter().copied());
    for &a in ancestors {
        let field = chunk_mut::<4>(buf, a)?;
        let new = i64::from(u32::from_be_bytes(*field))
            .checked_add(delta)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| unsupported("moov would exceed 4 GiB"))?;
        *field = new.to_be_bytes();
    }
    Ok(())
}

/// Boxes that may sit behind `moov` when it has to move: plain data and padding.
fn movable(typ: &[u8; 4]) -> bool {
    matches!(typ, b"mdat" | b"free" | b"skip" | b"wide")
}

pub(super) fn plan<R: Read + Seek + ?Sized>(
    f: &mut R,
    edit: &Edit,
    opts: &Options,
) -> Result<Plan> {
    let slack = usize::try_from(opts.padding)
        .ok()
        .filter(|p| (8..=MAX_PADDING as usize).contains(p))
        .ok_or_else(|| {
            Error::InvalidEdit(format!("padding must be between 8 and {MAX_PADDING} bytes"))
        })?;
    let max_keep = usize::try_from(opts.max_padding).unwrap_or(usize::MAX);
    let len = f.seek(SeekFrom::End(0))?;
    let tops = top_level(f, len)?;
    let (moov_i, moov) = tops
        .iter()
        .copied()
        .enumerate()
        .find(|(_, b)| b.typ == *b"moov")
        .ok_or_else(|| parse_err("no moov box"))?;
    if moov.header_len != 8 {
        return Err(unsupported("moov with a 64-bit size"));
    }
    if moov.size > opts.mem_limit {
        return Err(unsupported("moov box is too large to edit"));
    }
    let moov_last = moov.end() == len;

    let moov_len =
        usize::try_from(moov.size).map_err(|_| unsupported("moov box is too large to edit"))?;
    let mut buf = crate::zeroed(moov_len)?;
    f.seek(SeekFrom::Start(moov.start))?;
    f.read_exact(&mut buf)?;

    // ---- find moov/udta/meta/ilst (+ the padding after it)
    let moov_kids = kids(&buf, 8, buf.len())?;
    let udta = first(&moov_kids, b"udta").copied();
    let udta_kids = match &udta {
        Some(u) => kids(&buf, u.body(), u.end())?,
        None => Vec::new(),
    };
    let meta = first(&udta_kids, b"meta").copied();
    let meta_kids = match &meta {
        Some(m) => {
            if m.size < 12 {
                return Err(parse_err("meta box too short for its version/flags"));
            }
            if chunk::<4>(&buf, m.body())? != [0, 0, 0, 0] {
                return Err(unsupported(
                    "meta box without version/flags (QuickTime style)",
                ));
            }
            kids(&buf, m.body().saturating_add(4), m.end())?
        }
        None => Vec::new(),
    };
    let ilst = first(&meta_kids, b"ilst").copied();

    // ---- new items
    let mut items = match &ilst {
        Some(i) => parse_items(&buf, i.body(), i.end())?,
        None => Vec::new(),
    };
    apply(&mut items, edit)?;
    let ilst_body: Vec<u8> = items.iter().flat_map(|i| i.bytes.iter().copied()).collect();
    let new_ilst = put_box(b"ilst", &ilst_body)?;

    // ---- how it fits: replace ilst (+ the padding behind it) in place when possible
    // `meta` is only looked for inside `udta`, so a `meta` implies a `udta`.
    let (at, remove, wrap_in, ancestors): (usize, usize, Wrap, Vec<usize>) =
        match (&udta, &meta, &ilst) {
            (Some(u), Some(m), Some(i)) => {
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
                    end.saturating_sub(i.off),
                    Wrap::None,
                    vec![0, u.off, m.off],
                )
            }
            (Some(u), Some(m), None) => (m.end(), 0, Wrap::None, vec![0, u.off, m.off]),
            (Some(u), None, _) => (u.end(), 0, Wrap::Meta, vec![0, u.off]),
            (None, _, _) => (moov_len, 0, Wrap::Udta, vec![0]),
        };
    // Bytes left over when the new ilst replaces the old one (+ its padding).
    let neutral = remove.checked_sub(new_ilst.len());
    let pad = match neutral {
        Some(n) if remove > 0 && (n == 0 || n >= 8) && !(moov_last && n > max_keep) => n,
        _ if moov_last => 0,
        _ => slack,
    };
    let mut region = new_ilst;
    region.extend(free_box(pad)?);
    let insert = match wrap_in {
        Wrap::None => region,
        Wrap::Meta => wrap_meta(&region)?,
        Wrap::Udta => put_box(b"udta", &wrap_meta(&region)?)?,
    };
    let d = i64::try_from(insert.len())
        .ok()
        .zip(i64::try_from(remove).ok())
        .and_then(|(i, r)| i.checked_sub(r))
        .ok_or_else(|| unsupported("moov would exceed 4 GiB"))?;

    // ---- moving the data behind moov: fix chunk offsets, refuse layouts we cannot fix
    if d != 0 && !moov_last {
        let behind = tops.get(moov_i.saturating_add(1)..).unwrap_or_default();
        if let Some(bad) = behind.iter().find(|b| !movable(&b.typ)) {
            return Err(unsupported(format!(
                "cannot grow moov in a file with a {} box behind it",
                String::from_utf8_lossy(&bad.typ)
            )));
        }
        shift_offsets(&mut buf, moov.end(), d)?;
    }
    splice(&mut buf, at, remove, &insert, &ancestors)?;
    if u32::try_from(buf.len()).ok() != chunk::<4>(&buf, 0).ok().map(u32::from_be_bytes) {
        return Err(internal("moov size field does not match its contents"));
    }

    // ---- the output: everything before moov, the new moov, everything after it
    Plan::new(
        vec![
            Piece::Src {
                start: 0,
                len: moov.start,
            },
            Piece::Bytes(buf),
            Piece::Src {
                start: moov.end(),
                len: len.saturating_sub(moov.end()),
            },
        ],
        len,
    )
}

enum Wrap {
    None,
    Meta,
    Udta,
}

/// `meta` (full box) holding a `hdlr` for iTunes-style metadata and `rest`.
fn wrap_meta(rest: &[u8]) -> Result<Vec<u8>> {
    let mut hdlr_body = vec![0u8; 8]; // version/flags, predefined
    hdlr_body.extend_from_slice(b"mdir");
    hdlr_body.extend_from_slice(b"appl");
    hdlr_body.extend_from_slice(&[0u8; 9]); // reserved + empty name
    let mut body = vec![0u8; 4]; // version/flags
    body.extend(put_box(b"hdlr", &hdlr_body)?);
    body.extend_from_slice(rest);
    put_box(b"meta", &body)
}
