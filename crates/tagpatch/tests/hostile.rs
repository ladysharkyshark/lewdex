//! Crafted inputs that once made the planners overflow, recurse without bound,
//! take quadratic time or allocate without limit. Each must now be refused or
//! handled, quickly and without a panic.

mod common;

use std::io::Cursor;

use common::*;
use tagpatch::{Error, MAX_CHILDREN, MAX_PADDING, mkv, mkv::TagsRead, mp4};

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

// ------------------------------------------------------------------ panics

/// A Segment whose last bytes start a Cluster header of unknown size that
/// only ends after the Segment: the header itself straddles the end.
fn straddling_cluster() -> Vec<u8> {
    let src = build_mkv(&MkvSpec {
        cues: false,
        ..MkvSpec::default()
    });
    // Segment ends after the first two bytes of the Cluster ID...
    let mut f = append_to_segment(&src, &[0x1F, 0x43]);
    // ...and the file goes on with the rest of the header (unknown size).
    f.extend_from_slice(&[0xB6, 0x75, 0xFF, 0x00, 0x00]);
    f
}

#[test]
fn mkv_cluster_header_straddling_the_segment_end_is_damage_not_a_panic() {
    let f = straddling_cluster();
    let lay = mkv::scan_file(&mut Cursor::new(&f), f.len() as u64).unwrap();
    assert!(lay.damaged.is_some());
    assert!(matches!(
        mkv_plan(&f, &mkv_title("t")),
        Err(Error::Malformed(_))
    ));
}

#[test]
fn public_ebml_helpers_reject_bad_arguments() {
    use tagpatch::mkv::ebml::{self, Elem};
    let mut out = Vec::new();
    assert!(ebml::put_size(&mut out, 1, 0).is_err());
    assert!(ebml::put_size(&mut out, 1, 9).is_err());
    assert!(
        ebml::put_size(&mut out, 127, 1).is_err(),
        "all ones means unknown"
    );
    assert!(ebml::put_size(&mut out, u64::MAX, 8).is_err());
    assert!(out.is_empty());
    for total in [0, 1] {
        assert!(ebml::void_bytes(total).is_err());
    }
    for total in [2u64, 3, 128, 129, 130, 16_385, 1 << 20] {
        let v = ebml::void_bytes(total).unwrap();
        assert_eq!(v.len() as u64, total);
        let h = ebml::read_header(&mut Cursor::new(&v)).unwrap().unwrap();
        assert_eq!(h.hdr_len + h.size.unwrap(), total);
    }
    assert!(ebml::header_bytes(0xEC, 1 << 60).is_err());

    let far = Elem {
        id: 0xEC,
        start: u64::MAX - 1,
        hdr: 2,
        size: u64::MAX,
        unknown_size: false,
    };
    assert_eq!(far.end(), u64::MAX);
    assert!(ebml::body_of(&[0; 8], &far).is_err());
    assert!(ebml::whole_of(&[0; 8], &far).is_err());
    let data = [0u8; 64];
    assert!(ebml::read_body(&mut Cursor::new(&data), &far, u64::MAX).is_err());
    let past = Elem {
        start: 1000,
        hdr: 2,
        size: 10,
        ..far
    };
    assert!(mkv::read_attachments(&mut Cursor::new(&data), past).is_err());
    let inside = Elem {
        start: 0,
        hdr: 2,
        size: 100, // past the end of the buffer
        ..far
    };
    assert!(ebml::body_of(&data, &inside).is_err());
}

#[test]
fn public_mp4_helpers_do_not_overflow() {
    let b = mp4::BoxInfo {
        start: u64::MAX,
        header_len: 8,
        size: u64::MAX,
        typ: *b"free",
    };
    assert_eq!(b.end(), u64::MAX);
    // walkers over arbitrary bytes, including a 64-bit size beyond usize
    let mut huge = vec![0, 0, 0, 1, b'a', b'b', b'c', b'd'];
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    assert_eq!(mp4::read::children(&huge).count(), 0);
    assert_eq!(
        mp4::read::children(&[0, 0, 0, 3, b'a', b'b', b'c', b'd']).count(),
        0
    );
}

#[test]
fn random_bytes_never_panic_the_readers() {
    let mut rng = Rng::new(0xDEAD_BEEF_0BAD_F00D);
    let mkv_src = build_mkv(&MkvSpec {
        attachments: Some(vec![attached_file("a", "x/y", 1, &[3; 30])]),
        ..MkvSpec::default()
    });
    let (mp4_src, _) = build_mp4(&Mp4Spec::default());
    for i in 0..2000 {
        // short random buffers, and random splices of real headers
        let len = rng.below(64);
        let mut junk: Vec<u8> = (0..len)
            .map(|_| u8::try_from(rng.below(256)).unwrap())
            .collect();
        if i % 2 == 0 {
            let base = if i % 4 == 0 { &mkv_src } else { &mp4_src };
            let cut = rng.below(base.len());
            junk.extend_from_slice(&base[..cut]);
            junk = mutate(&junk, &mut rng);
        }
        let _ = mkv::scan_file(&mut Cursor::new(&junk), junk.len() as u64);
        let _ = mkv::ebml::scan_slice(&junk);
        let _ = mkv::ebml::read_header(&mut Cursor::new(&junk));
        let mut t = TagsRead::default();
        t.add_tags_body(&junk);
        let _ = t.into_values();
        let _ = mkv_plan(&junk, &mkv_title("x"));
        let _ = mp4_plan(&junk, &mp4_title("x"));
        let _ = mp4::top_level_boxes(&mut Cursor::new(&junk));
        let _ = mp4::read::header_boxes(&mut Cursor::new(&junk), 1 << 10, 1 << 20);
        let _ = mp4::read::children(&junk).count();
    }
}
