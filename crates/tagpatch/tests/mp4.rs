//! MP4 planning, checked against synthetic files with an independent reader.

mod common;

use std::io::Cursor;

use common::*;
use tagpatch::{
    Error, Plan,
    mp4::{self, Data, Edit, Options},
};

fn plan(file: &[u8], edit: &Edit) -> Result<Plan, Error> {
    mp4::plan(&mut Cursor::new(file), edit, &Options::default())
}

fn edited(file: &[u8], edit: &Edit) -> Vec<u8> {
    apply(&plan(file, edit).unwrap(), file)
}

fn title(s: &str) -> Edit {
    let mut e = Edit::new();
    e.set_text("©nam", [s]);
    e
}

/// Everything outside `moov` must be byte-identical, in order.
fn assert_only_moov_changed(before: &[u8], after: &[u8]) {
    let strip = |f: &[u8]| -> Vec<([u8; 4], Vec<u8>)> {
        boxes(f)
            .into_iter()
            .filter(|(t, _, _)| t != b"moov")
            .map(|(t, _, b)| (t, b.to_vec()))
            .collect()
    };
    assert_eq!(strip(before), strip(after));
}

#[test]
fn growing_a_faststart_file_shifts_chunk_offsets_and_pads() {
    let (src, offsets) = build_mp4(&Mp4Spec::default());
    let long = "A much longer title than before ".repeat(8);
    let p = plan(&src, &title(&long)).unwrap();
    assert!(!p.is_in_place(), "moov grows in front of mdat");
    let out = apply(&p, &src);
    assert_eq!(texts(&out, "©nam"), [long.as_str()]);
    assert_eq!(texts(&out, "©ART"), ["Someone"], "other items are kept");
    assert_chunks_intact(&out);
    let delta = (out.len() - src.len()) as u64;
    assert!(delta >= 32 * 1024, "padding is added");
    assert_eq!(
        chunk_offsets(&out),
        offsets.iter().map(|o| o + delta).collect::<Vec<_>>()
    );
    assert_only_moov_changed(&src, &out);
}

#[test]
fn once_padded_edits_are_in_place_and_touch_only_the_tag_bytes() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let first = edited(&src, &title(&"x".repeat(300)));
    for t in ["short", "", "a bit longer than short", &"y".repeat(2000)] {
        let e = if t.is_empty() {
            let mut e = Edit::new();
            e.remove("©nam");
            e
        } else {
            title(t)
        };
        let p = plan(&first, &e).unwrap();
        assert!(p.is_in_place(), "edit {t:?} should fit the padding");
        assert_eq!(p.len(), first.len() as u64);
        let out = apply(&p, &first);
        assert_chunks_intact(&out);
        if t.is_empty() {
            assert!(texts(&out, "©nam").is_empty());
        } else {
            assert_eq!(texts(&out, "©nam"), [t]);
        }
        // every changed byte lies inside udta
        let (udta_at, udta) = find(&first, &[b"moov", b"udta"]).unwrap();
        for (i, (a, b)) in first.iter().zip(&out).enumerate() {
            if a != b {
                assert!(
                    (udta_at..udta_at + udta.len()).contains(&i),
                    "byte {i} changed"
                );
            }
        }
    }
}

#[test]
fn moov_at_the_end_grows_and_shrinks_in_place_without_padding() {
    let spec = Mp4Spec {
        faststart: false,
        ..Mp4Spec::default()
    };
    let (src, offsets) = build_mp4(&spec);
    let p = plan(&src, &title(&"z".repeat(500))).unwrap();
    assert!(p.is_in_place());
    let out = apply(&p, &src);
    assert!(
        out.len() > src.len() && out.len() < src.len() + 1024,
        "no padding when moov is last"
    );
    assert_eq!(chunk_offsets(&out), offsets);
    assert_chunks_intact(&out);

    // Shrinking leaves the freed bytes as a `free` box (within max_padding),
    // so the file keeps its length and the next growth stays in place.
    let p = plan(&out, &title("s")).unwrap();
    assert!(p.is_in_place());
    let back = apply(&p, &out);
    assert_eq!(back.len(), out.len());
    assert_eq!(texts(&back, "©nam"), ["s"]);
    let (_, meta) = find(&back, &[b"moov", b"udta", b"meta"]).unwrap();
    assert!(boxes(meta).iter().any(|(t, _, _)| t == b"free"));
    assert_chunks_intact(&back);
}

#[test]
fn large_padding_behind_a_last_moov_is_reclaimed() {
    let spec = Mp4Spec {
        faststart: false,
        pad: 400 * 1024,
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let out = edited(&src, &title("t"));
    assert!(out.len() + 300 * 1024 < src.len());
    assert_chunks_intact(&out);
}

#[test]
fn padding_that_fits_is_reused_exactly() {
    let spec = Mp4Spec {
        pad: 4096,
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let p = plan(&src, &title(&"q".repeat(1000))).unwrap();
    assert!(p.is_in_place());
    assert_eq!(p.len(), src.len() as u64);
    assert_chunks_intact(&apply(&p, &src));
}

#[test]
fn creates_udta_meta_and_ilst_when_missing() {
    for faststart in [true, false] {
        let spec = Mp4Spec {
            faststart,
            items: None,
            ..Mp4Spec::default()
        };
        let (src, _) = build_mp4(&spec);
        let mut e = Edit::new();
        e.set_text("©nam", ["New"]).set_text("desc", ["d"]);
        let out = edited(&src, &e);
        assert_eq!(texts(&out, "©nam"), ["New"]);
        assert_eq!(texts(&out, "desc"), ["d"]);
        assert_chunks_intact(&out);
        let (_, meta) = find(&out, &[b"moov", b"udta", b"meta"]).unwrap();
        let hdlr = boxes(meta)
            .into_iter()
            .find(|(t, _, _)| t == b"hdlr")
            .unwrap();
        assert_eq!(&hdlr.2[8..12], b"mdir");
    }
}

#[test]
fn creates_meta_inside_an_existing_udta() {
    // udta holding only an unrelated box
    let (src, _) = build_mp4(&Mp4Spec {
        items: None,
        ..Mp4Spec::default()
    });
    let (moov_at, moov) = find(&src, &[b"moov"]).unwrap();
    let mut body = moov.to_vec();
    body.extend(bx(b"udta", &bx(&[0xa9, b'x', b'y', b'z'], b"keep me")));
    let new_moov = bx(b"moov", &body);
    // moov grows by the udta, so shift the chunk offsets with it
    let d = (new_moov.len() - moov.len() - 8) as u64;
    let mut file = src[..moov_at - 8].to_vec();
    file.extend(new_moov);
    file.extend_from_slice(&src[moov_at + moov.len()..]);
    let (stco_at, _) = find(
        &file,
        &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco"],
    )
    .unwrap();
    let n = u32::from_be_bytes(file[stco_at + 4..stco_at + 8].try_into().unwrap()) as usize;
    for i in 0..n {
        let at = stco_at + 8 + 4 * i;
        let v =
            u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) + u32::try_from(d).unwrap();
        file[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    assert_chunks_intact(&file);

    let out = edited(&file, &title("Hi"));
    assert_eq!(texts(&out, "©nam"), ["Hi"]);
    let (_, udta) = find(&out, &[b"moov", b"udta"]).unwrap();
    assert!(
        boxes(udta)
            .iter()
            .any(|(t, _, b)| t == &[0xa9, b'x', b'y', b'z'] && *b == b"keep me")
    );
    assert_chunks_intact(&out);
}

#[test]
fn co64_tables_are_shifted() {
    let spec = Mp4Spec {
        co64: true,
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let out = edited(&src, &title(&"w".repeat(100)));
    assert_chunks_intact(&out);
}

#[test]
fn offsets_before_moov_are_not_shifted() {
    // mdat before moov, then a second mdat after it: only offsets into the
    // second one move.
    let spec = Mp4Spec {
        faststart: false,
        ..Mp4Spec::default()
    };
    let (mut src, _) = build_mp4(&spec);
    src.extend(bx(b"mdat", &[0xEE; 64]));
    let p = plan(&src, &title(&"g".repeat(200))).unwrap();
    assert!(!p.is_in_place());
    let out = apply(&p, &src);
    assert_chunks_intact(&out);
    let tail: Vec<_> = boxes(&out)
        .into_iter()
        .map(|(t, _, b)| (t, b.len()))
        .collect();
    assert_eq!(tail.last().unwrap(), &(*b"mdat", 64));
}

#[test]
fn set_replaces_every_item_of_a_key_at_the_first_place() {
    let spec = Mp4Spec {
        items: Some(vec![
            item("©ART", &["a"]),
            item("©nam", &["one"]),
            item("cprt", &["c"]),
            item("©nam", &["two"]),
        ]),
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let out = edited(&src, &title("new"));
    let keys: Vec<String> = ilst_items(&out).into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, ["©ART", "©nam", "cprt"]);
    assert_eq!(texts(&out, "©nam"), ["new"]);
}

#[test]
fn several_values_freeform_keys_and_binary_data() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let mut e = Edit::new();
    e.set_text("©ART", ["Ann", "Bo", "Cy"])
        .set_text("----:com.example:source", ["https://example.com/x"])
        .set_binary("----:com.example:cover", vec![1, 2, 3, 0, 255])
        .set(
            "covr",
            vec![Data::Binary(vec![9; 10]), Data::Text("t".into())],
        );
    let out = edited(&src, &e);
    assert_eq!(texts(&out, "©ART"), ["Ann", "Bo", "Cy"]);
    assert_eq!(
        texts(&out, "----:com.example:source"),
        ["https://example.com/x"]
    );
    let items = ilst_items(&out);
    let cover = &items
        .iter()
        .find(|(k, _)| k == "----:com.example:cover")
        .unwrap()
        .1;
    assert_eq!(cover, &vec![(0u32, vec![1, 2, 3, 0, 255])]);
    let covr = &items.iter().find(|(k, _)| k == "covr").unwrap().1;
    assert_eq!(covr, &vec![(0, vec![9; 10]), (1, b"t".to_vec())]);
    assert_chunks_intact(&out);
}

#[test]
fn unknown_and_unnamed_items_are_kept_byte_for_byte() {
    // a freeform item without a name, and an item of an unknown type
    let odd = bx(
        b"----",
        &[fbx(b"mean", b"com.x"), data_atom(1, b"orphan")].concat(),
    );
    let weird = bx(b"zzzz", &[1, 2, 3, 4, 5, 6, 7]);
    let spec = Mp4Spec {
        items: Some(vec![odd.clone(), item("©nam", &["t"]), weird.clone()]),
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let out = edited(&src, &title("changed"));
    let (_, ilst) = find(&out, &[b"moov", b"udta", b"meta", b"ilst"]).unwrap();
    let raw: Vec<Vec<u8>> = boxes(ilst)
        .into_iter()
        .map(|(t, _, b)| {
            let mut v = u32::try_from(b.len() + 8).unwrap().to_be_bytes().to_vec();
            v.extend_from_slice(&t);
            v.extend_from_slice(b);
            v
        })
        .collect();
    assert_eq!(raw[0], odd);
    assert_eq!(raw[2], weird);
}

#[test]
fn an_empty_edit_and_removing_absent_keys_change_nothing() {
    let (src, _) = build_mp4(&Mp4Spec {
        pad: 64,
        ..Mp4Spec::default()
    });
    for e in [Edit::new(), {
        let mut e = Edit::new();
        e.remove("desc").remove("----:a:b");
        e
    }] {
        let p = plan(&src, &e).unwrap();
        assert!(p.is_in_place());
        assert_eq!(apply(&p, &src), src);
    }
}

#[test]
fn a_repeated_edit_is_a_no_op() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let mut e = Edit::new();
    e.set_text("©nam", ["T"])
        .set_text("©ART", ["A", "B"])
        .remove("©cmt");
    let once = edited(&src, &e);
    let p = plan(&once, &e).unwrap();
    assert!(p.is_in_place());
    assert_eq!(apply(&p, &once), once);
}

#[test]
fn set_with_no_values_removes() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let mut e = Edit::new();
    e.set_text("©ART", Vec::<String>::new());
    assert!(texts(&edited(&src, &e), "©ART").is_empty());
}

#[test]
fn invalid_keys_are_rejected() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    for key in ["abc", "abcde", "日本語x", "----:nocolon"] {
        let mut e = Edit::new();
        e.set_text(key, ["v"]);
        let err = plan(&src, &e).unwrap_err();
        assert!(matches!(err, Error::InvalidEdit(_)), "{key}: {err}");
    }
}

#[test]
fn growing_moov_in_front_of_fragments_is_refused() {
    let spec = Mp4Spec {
        trailer: [bx(b"moof", &[0; 16]), bx(b"mdat", &[1; 16])].concat(),
        ..Mp4Spec::default()
    };
    let (src, _) = build_mp4(&spec);
    let err = plan(&src, &title(&"x".repeat(100))).unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "{err}");
}

#[test]
fn quicktime_meta_and_64_bit_moov_are_refused() {
    let (src, _) = build_mp4(&Mp4Spec {
        quicktime_meta: true,
        ..Mp4Spec::default()
    });
    assert!(matches!(
        plan(&src, &title("t")),
        Err(Error::Unsupported(_))
    ));

    let (src, _) = build_mp4(&Mp4Spec {
        faststart: false,
        ..Mp4Spec::default()
    });
    let (at, moov) = find(&src, &[b"moov"]).unwrap();
    let mut file = src[..at - 8].to_vec();
    file.extend(bx64(b"moov", moov));
    assert!(matches!(
        plan(&file, &title("t")),
        Err(Error::Unsupported(_))
    ));
}

/// The `stco` offsets of a faststart file whose chunk 0 sits at `at`, as if
/// `mdat` reached that far (the bytes there are not part of the test file).
fn with_first_chunk_at(at: u32) -> Vec<u8> {
    let (mut src, _) = build_mp4(&Mp4Spec::default());
    let (stco_at, _) = find(
        &src,
        &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco"],
    )
    .unwrap();
    src[stco_at + 8..stco_at + 12].copy_from_slice(&at.to_be_bytes());
    src
}

fn table_type(file: &[u8]) -> [u8; 4] {
    let (_, stbl) = find(file, &[b"moov", b"trak", b"mdia", b"minf", b"stbl"]).unwrap();
    boxes(stbl)
        .into_iter()
        .map(|(t, _, _)| t)
        .find(|t| t == b"stco" || t == b"co64")
        .unwrap()
}

#[test]
fn stco_becomes_co64_when_data_moves_past_4_gib() {
    let src = with_first_chunk_at(0xFFFF_FF00);
    let n = chunk_offsets(&src).len();
    let out = edited(&src, &title(&"x".repeat(300)));
    assert_eq!(&table_type(&out), b"co64");
    assert_eq!(chunk_offsets(&out).len(), n);
    // moov grew by the new tag, its padding and 4 bytes per entry; every
    // offset behind it moved by exactly that much
    let d = (out.len() - src.len()) as u64;
    assert_eq!(chunk_offsets(&out)[0], 0xFFFF_FF00 + d);
    for (k, off) in chunk_offsets(&out).into_iter().enumerate().skip(1) {
        let off = usize::try_from(off).unwrap();
        assert_eq!(&out[off..off + 16], &marker(k), "chunk {k} moved");
    }
    assert_eq!(texts(&out, "©nam"), ["x".repeat(300)]);
    // an independent reader accepts the result
    mp4ameta::Tag::read_from(&mut Cursor::new(&out)).unwrap();
}

#[test]
fn edits_after_the_co64_upgrade_are_in_place() {
    let src = with_first_chunk_at(0xFFFF_FF00);
    let once = edited(&src, &title(&"x".repeat(300)));
    let p = plan(&once, &title("short")).unwrap();
    assert!(p.is_in_place());
    let twice = apply(&p, &once);
    assert_eq!(&table_type(&twice), b"co64");
    assert_eq!(chunk_offsets(&twice), chunk_offsets(&once));
    assert_eq!(texts(&twice, "©nam"), ["short"]);
}

#[test]
fn stco_is_kept_when_offsets_still_fit() {
    let src = with_first_chunk_at(0xFFFF_0000);
    let out = edited(&src, &title(&"x".repeat(300)));
    assert_eq!(&table_type(&out), b"stco");
    let d = (out.len() - src.len()) as u64;
    assert_eq!(chunk_offsets(&out)[0], 0xFFFF_0000 + d);
}

#[test]
fn malformed_files_are_errors_not_panics() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"short".to_vec(),
        bx(b"ftyp", b"isom"),                              // no moov
        [bx(b"ftyp", b"isom"), vec![0, 0, 0, 4]].concat(), // box smaller than its header
        truncated_in_moov(&src),
        [
            bx(b"ftyp", b"isom"),
            vec![0, 0, 0, 1, b'm', b'o', b'o', b'v', 0],
        ]
        .concat(),
    ];
    for c in cases {
        match plan(&c, &title("t")) {
            Err(Error::Malformed(_) | Error::Unsupported(_)) => {}
            other => panic!("{} bytes: expected an error, got {other:?}", c.len()),
        }
    }
}

fn truncated_in_moov(src: &[u8]) -> Vec<u8> {
    let tops = mp4::top_level_boxes(&mut Cursor::new(src)).unwrap();
    let moov = tops.iter().find(|b| &b.typ == b"moov").unwrap();
    src[..usize::try_from(moov.start + moov.size / 2).unwrap()].to_vec()
}

#[test]
fn a_truncated_trailing_mdat_is_tolerated() {
    let spec = Mp4Spec::default();
    let (src, _) = build_mp4(&spec);
    let cut = &src[..src.len() - 100];
    let boxes = mp4::top_level_boxes(&mut Cursor::new(cut)).unwrap();
    let last = boxes.last().unwrap();
    assert_eq!(&last.typ, b"mdat");
    assert_eq!(last.end(), cut.len() as u64);
    // the moov in front can still be edited (in place: nothing behind moov moves)
    let mut e = Edit::new();
    e.set_text("©nam", ["Old"]);
    let p = plan(cut, &e).unwrap();
    assert!(p.is_in_place());
}

#[test]
fn padding_option_is_validated_and_used() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let bad = Options {
        padding: 4,
        ..Options::default()
    };
    assert!(matches!(
        mp4::plan(&mut Cursor::new(&src), &title(&"x".repeat(100)), &bad),
        Err(Error::InvalidEdit(_))
    ));
    let small = Options {
        padding: 100,
        ..Options::default()
    };
    let p = mp4::plan(&mut Cursor::new(&src), &title(&"x".repeat(100)), &small).unwrap();
    let out = apply(&p, &src);
    let (_, meta) = find(&out, &[b"moov", b"udta", b"meta"]).unwrap();
    let free = boxes(meta)
        .into_iter()
        .find(|(t, _, _)| t == b"free")
        .unwrap();
    assert_eq!(free.2.len() + 8, 100);
    assert_chunks_intact(&out);
}

#[test]
fn mem_limit_refuses_large_moov() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let tiny = Options {
        mem_limit: 64,
        ..Options::default()
    };
    assert!(matches!(
        mp4::plan(&mut Cursor::new(&src), &title("t"), &tiny),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn header_boxes_and_walkers() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let h = mp4::read::header_boxes(&mut Cursor::new(&src), 1024, 1 << 20).unwrap();
    assert_eq!(&h.ftyp[4..8], b"ftyp");
    assert_eq!(&h.moov[4..8], b"moov");
    let names: Vec<[u8; 4]> = mp4::read::children(&h.moov[8..]).map(|(n, _)| n).collect();
    assert_eq!(names, [*b"mvhd", *b"trak", *b"udta"]);
    assert!(mp4::read::child(&h.moov[8..], b"trak").is_some());
    // a moov over the limit, and no moov at all
    assert!(mp4::read::header_boxes(&mut Cursor::new(&src), 1024, 16).is_err());
    assert!(mp4::read::header_boxes(&mut Cursor::new(bx(b"ftyp", b"x")), 1024, 1 << 20).is_err());
    // walkers stop at malformed children instead of panicking
    assert_eq!(
        mp4::read::children(&[0, 0, 0, 200, b'a', b'b', b'c', b'd']).count(),
        0
    );
    assert_eq!(
        mp4::read::children(&[0, 0, 0, 1, b'a', b'b', b'c', b'd', 0]).count(),
        0
    );
}

#[test]
fn an_independent_reader_agrees() {
    // mp4ameta is a separate implementation of the same format.
    let (src, _) = build_mp4(&Mp4Spec::default());
    let mut e = Edit::new();
    e.set_text("©nam", ["Indep"])
        .set_text("©ART", ["X", "Y"])
        .set_text("desc", ["description"]);
    let out = edited(&src, &e);
    let tag = mp4ameta::Tag::read_from(&mut Cursor::new(&out)).unwrap();
    assert_eq!(tag.title(), Some("Indep"));
    assert_eq!(tag.artists().collect::<Vec<_>>(), ["X", "Y"]);
    assert_eq!(tag.description(), Some("description"));
}

#[test]
fn random_damage_never_panics() {
    let (src, _) = build_mp4(&Mp4Spec::default());
    let (tail, _) = build_mp4(&Mp4Spec {
        faststart: false,
        pad: 128,
        ..Mp4Spec::default()
    });
    let mut rng = Rng::new(0x5EED_1234_ABCD_0001);
    for i in 0..3000 {
        let base = if i % 2 == 0 { &src } else { &tail };
        let bad = mutate(base, &mut rng);
        let mut e = Edit::new();
        match i % 3 {
            0 => e.set_text("©nam", ["x".repeat(rng.below(400))]),
            1 => e.remove("©ART"),
            _ => e.set_binary("----:a:b", vec![7; rng.below(50_000)]),
        };
        if let Ok(p) = plan(&bad, &e) {
            // whatever is planned must be executable against the source
            let out = rewrite(&p, &bad);
            if p.is_in_place() {
                assert_eq!(patch(&p, &bad), out);
            }
        }
        let _ = mp4::top_level_boxes(&mut Cursor::new(&bad));
        let _ = mp4::read::header_boxes(&mut Cursor::new(&bad), 1 << 16, 1 << 20);
    }
}

#[test]
fn header_boxes_reads_64_bit_and_open_ended_sizes() {
    let (src, _) = build_mp4(&Mp4Spec {
        faststart: false,
        ..Mp4Spec::default()
    });
    let (at, moov) = find(&src, &[b"moov"]).unwrap();
    let (ftyp_at, ftyp) = find(&src, &[b"ftyp"]).unwrap();
    let read = |file: &[u8]| mp4::read::header_boxes(&mut Cursor::new(file), 1024, 1 << 20);

    // Large boxes (a > 4 GiB `mdat` in real files) carry a 64-bit size.
    let mut file = bx(b"ftyp", ftyp);
    file.extend(bx64(b"mdat", &[7; 100]));
    file.extend(bx64(b"free", &[]));
    file.extend(bx64(b"moov", moov));
    let h = read(&file).unwrap();
    assert_eq!(&h.ftyp[..], &src[ftyp_at - 8..ftyp_at + ftyp.len()]);
    assert_eq!(&h.moov[4..8], b"moov");
    assert_eq!(
        &h.moov[16..],
        moov,
        "the moov body, after its 16-byte header"
    );

    // Size 0: the box runs to the end of the file.
    let mut open_ended = src[..at - 8].to_vec();
    open_ended.extend(0u32.to_be_bytes());
    open_ended.extend(b"moov");
    open_ended.extend(moov);
    assert_eq!(&read(&open_ended).unwrap().moov[8..], moov);
    // An open-ended box before the moov hides it.
    let mut hidden = bx(b"ftyp", ftyp);
    hidden.extend([0, 0, 0, 0]);
    hidden.extend(b"mdat");
    hidden.extend(bx(b"moov", moov));
    assert!(matches!(read(&hidden), Err(Error::Malformed(_))));

    let largesize = |size: u64| {
        let mut f = bx(b"ftyp", ftyp);
        f.extend(1u32.to_be_bytes());
        f.extend(b"mdat");
        f.extend(size.to_be_bytes());
        f.extend([0; 32]);
        f.extend(bx(b"moov", moov));
        f
    };
    // A 64-bit size smaller than its own header, or one past the end.
    for size in [0, 1, 15] {
        assert!(
            matches!(read(&largesize(size)), Err(Error::Malformed(_))),
            "{size}"
        );
    }
    for size in [u64::MAX, u64::MAX / 2, 1 << 40] {
        assert!(
            matches!(read(&largesize(size)), Err(Error::Malformed(_))),
            "{size}"
        );
    }
    // A 64-bit header cut short.
    let mut cut = bx(b"ftyp", ftyp);
    cut.extend(1u32.to_be_bytes());
    cut.extend(b"mdat");
    cut.extend([0, 0, 0]);
    assert!(matches!(read(&cut), Err(Error::Malformed(_))));

    // Planning a file with 64-bit boxes is an answer, never a panic.
    let _ = plan(&file, &title("t"));
    let _ = plan(&largesize(u64::MAX), &title("t"));
}
