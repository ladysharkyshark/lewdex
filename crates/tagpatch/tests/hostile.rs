//! Crafted inputs that once made the planners overflow, recurse without bound,
//! take quadratic time or allocate without limit. Each must now be refused or
//! handled, quickly and without a panic.

mod common;

use std::io::Cursor;

use common::*;
use tagpatch::{Error, MAX_CHILDREN, MAX_PADDING, mkv, mp4};

fn mp4_title(s: &str) -> mp4::Edit {
    let mut e = mp4::Edit::new();
    e.set_text("©nam", [s]);
    e
}

fn mp4_plan(file: &[u8], e: &mp4::Edit) -> Result<tagpatch::Plan, Error> {
    mp4::plan(&mut Cursor::new(file), e, &mp4::Options::default())
}

fn mkv_title(s: &str) -> mkv::Edit {
    let mut e = mkv::Edit::new();
    e.tags.set("TITLE", [s]);
    e
}

fn mkv_plan(file: &[u8], e: &mkv::Edit) -> Result<tagpatch::Plan, Error> {
    mkv::plan(&mut Cursor::new(file), e, &mkv::Options::default())
}

// ------------------------------------------------------------------ MP4

#[test]
fn mp4_box_size_near_u64_max_does_not_wrap() {
    // ftyp, then a box whose 64-bit size would carry `pos + size` past
    // u64::MAX and back to the start of the file.
    let ftyp = bx(b"ftyp", b"isom");
    let mut f = ftyp.clone();
    f.extend_from_slice(&1u32.to_be_bytes());
    f.extend_from_slice(b"junk");
    f.extend_from_slice(&(u64::MAX - ftyp.len() as u64 + 1).to_be_bytes());
    f.extend_from_slice(&[0; 32]);
    assert!(matches!(
        mp4_plan(&f, &mp4_title("t")),
        Err(Error::Malformed(_))
    ));
    assert!(mp4::top_level_boxes(&mut Cursor::new(&f)).is_err());
}

#[test]
fn mp4_deeply_nested_traks_do_not_overflow_the_stack() {
    // moov { mvhd, trak { trak { trak ... } } } in front of mdat: a growing
    // edit shifts chunk offsets, which walks the track boxes.
    const DEPTH: usize = 100_000;
    let mut nest = Vec::with_capacity(DEPTH * 8);
    for k in 0..DEPTH {
        let size = u32::try_from((DEPTH - k) * 8).unwrap();
        nest.extend_from_slice(&size.to_be_bytes());
        nest.extend_from_slice(b"trak");
    }
    let mut body = mvhd();
    body.extend(nest);
    let mut f = bx(b"ftyp", b"isom");
    f.extend(bx(b"moov", &body));
    f.extend(bx(b"mdat", &[0xAB; 64]));
    let p = mp4_plan(&f, &mp4_title(&"x".repeat(100))).unwrap();
    assert!(!p.is_in_place());
    let out = rewrite(&p, &f);
    assert_eq!(texts(&out, "©nam"), ["x".repeat(100)]);
}

#[test]
fn mp4_padding_is_bounded() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    for padding in [MAX_PADDING + 1, u64::from(u32::MAX) + 8, u64::MAX] {
        let o = mp4::Options {
            padding,
            ..mp4::Options::default()
        };
        let r = mp4::plan(&mut Cursor::new(&src), &mp4_title(&"x".repeat(9000)), &o);
        assert!(matches!(r, Err(Error::InvalidEdit(_))), "{padding}");
    }
}

#[test]
fn mp4_meta_without_room_for_version_flags_is_malformed() {
    let mut f = bx(b"ftyp", b"isom");
    let mut moov = mvhd();
    moov.extend(bx(b"udta", &bx(b"meta", &[])));
    f.extend(bx(b"moov", &moov));
    f.extend(bx(b"mdat", &[0; 16]));
    assert!(matches!(
        mp4_plan(&f, &mp4_title("t")),
        Err(Error::Malformed(_))
    ));
}

#[test]
fn mp4_millions_of_tiny_boxes_are_refused() {
    let mut udta = Vec::with_capacity((MAX_CHILDREN + 1) * 8);
    for _ in 0..=MAX_CHILDREN {
        udta.extend_from_slice(&bx(b"free", &[]));
    }
    let mut moov = mvhd();
    moov.extend(bx(b"udta", &udta));
    let mut f = bx(b"ftyp", b"isom");
    f.extend(bx(b"moov", &moov));
    assert!(matches!(
        mp4_plan(&f, &mp4_title("t")),
        Err(Error::Unsupported(_))
    ));
}

// ------------------------------------------------------------------ Matroska

/// `file` with `extra` appended inside its Segment (8-byte size field).
fn append_to_segment(file: &[u8], extra: &[u8]) -> Vec<u8> {
    let (seg, _, _) = segment(file);
    let mut f = file.to_vec();
    f.extend_from_slice(extra);
    let size = (seg.end - seg.body + extra.len()) as u64;
    f[seg.start + 4..seg.body].copy_from_slice(&vint(size, 8));
    f
}

/// `depth` nested elements with id `id_byte` (a one-byte id), 9-byte headers.
fn nested(id_byte: u8, depth: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(depth * 9);
    for k in 0..depth {
        out.push(id_byte);
        out.extend(vint(((depth - k - 1) * 9) as u64, 8));
    }
    out
}

#[test]
fn mkv_deeply_nested_cue_points_do_not_overflow_the_stack() {
    let src = build_mkv(&MkvSpec {
        cues: false,
        ..MkvSpec::default()
    });
    let cues = el(ids::CUES, &nested(0xBB, 100_000));
    let f = append_to_segment(&src, &cues);
    let out = apply(&mkv_plan(&f, &mkv_title(&"t".repeat(3000))).unwrap(), &f);
    assert_eq!(level50(&out, "TITLE"), ["t".repeat(3000)]);
    // The outer CuePoint is re-encoded (shortest size field); what is nested
    // inside it, where no CuePoint belongs, is copied byte for byte.
    let (_, _, kids) = segment(&out);
    let c = kids.iter().find(|e| e.id == ids::CUES).unwrap();
    let point = kids_of_one(&out, c);
    let src_cues = els(&cues, 0, cues.len())[0];
    let src_point = kids_of_one(&cues, &src_cues);
    assert!(out[point.body..point.end] == cues[src_point.body..src_point.end]);
}

fn kids_of_one(data: &[u8], e: &E) -> E {
    let k = kids(data, e);
    assert_eq!(k.len(), 1);
    k[0]
}

#[test]
fn mkv_many_simple_tags_of_one_name_take_linear_time() {
    let many: Vec<(&str, &str)> = vec![("TITLE", "v"); 100_000];
    let src = build_mkv(&MkvSpec {
        tags: Some(vec![tag(50, None, &many)]),
        ..MkvSpec::default()
    });
    let started = std::time::Instant::now();
    let out = apply(&mkv_plan(&src, &mkv_title("one")).unwrap(), &src);
    assert_eq!(level50(&out, "TITLE"), ["one"]);
    // quadratic would be ~10^10 steps; linear is well under a second even in debug
    assert!(started.elapsed().as_secs() < 30);
}

#[test]
fn mkv_memory_limit_counts_all_elements_together() {
    let filler = "f".repeat(1000);
    let src = build_mkv(&MkvSpec {
        tags: Some(vec![tag(50, None, &[("Y", &filler)])]),
        ..MkvSpec::default()
    });
    let second = el(ids::TAGS, &tag(30, None, &[("X", &filler)]));
    let f = append_to_segment(&src, &second);
    let o = |mem_limit| mkv::Options {
        mem_limit,
        ..mkv::Options::default()
    };
    // each Tags element alone fits in 1500 bytes; together they do not
    assert!(matches!(
        mkv::plan(&mut Cursor::new(&f), &mkv_title("t"), &o(1500)),
        Err(Error::Malformed(_))
    ));
    assert!(mkv::plan(&mut Cursor::new(&f), &mkv_title("t"), &o(4000)).is_ok());
}

#[test]
fn mkv_padding_is_bounded() {
    let src = build_mkv(&MkvSpec::default());
    for padding in [MAX_PADDING + 1, 1 << 57, u64::MAX] {
        let o = mkv::Options {
            padding,
            ..mkv::Options::default()
        };
        let r = mkv::plan(&mut Cursor::new(&src), &mkv_title(&"x".repeat(9000)), &o);
        assert!(matches!(r, Err(Error::InvalidEdit(_))), "{padding}");
    }
}

#[test]
fn mkv_millions_of_tiny_elements_are_refused() {
    let voids = [0xEC, 0x80].repeat(MAX_CHILDREN + 1);
    // in the Segment
    let src = build_mkv(&MkvSpec::default());
    let f = append_to_segment(&src, &voids);
    assert!(matches!(
        mkv_plan(&f, &mkv_title("t")),
        Err(Error::Unsupported(_))
    ));
    // inside an element read into memory
    let src = build_mkv(&MkvSpec {
        tags: Some(vec![voids]),
        ..MkvSpec::default()
    });
    assert!(matches!(
        mkv_plan(&src, &mkv_title("t")),
        Err(Error::Unsupported(_))
    ));
}
