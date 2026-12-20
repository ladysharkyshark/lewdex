//! Matroska planning, checked against synthetic files with an independent reader.

mod common;

use std::io::Cursor;

use common::*;
use tagpatch::{
    Error, Plan,
    mkv::{self, Edit, NewAttachment, Options, TagsRead},
};

fn plan(file: &[u8], edit: &Edit) -> Result<Plan, Error> {
    mkv::plan(&mut Cursor::new(file), edit, &Options::default())
}

fn edited(file: &[u8], edit: &Edit) -> Vec<u8> {
    let out = apply(&plan(file, edit).unwrap(), file);
    check_mkv(&out);
    out
}

fn set(key: &str, values: &[&str]) -> Edit {
    let mut e = Edit::new();
    e.tags.set(key, values.iter().copied());
    e
}

fn new_att(name: &str, mime: &str, data: &[u8]) -> NewAttachment {
    NewAttachment {
        name: name.into(),
        media_type: mime.into(),
        description: None,
        data: data.to_vec(),
    }
}

/// The Cluster bytes of `file`, after checking that the file holds together.
fn clusters(file: &[u8]) -> Vec<Vec<u8>> {
    check_mkv(file)
}

/// Ids of the Segment's children, in order.
fn layout(file: &[u8]) -> Vec<u32> {
    segment(file).2.iter().map(|e| e.id).collect()
}

#[test]
fn synthetic_files_are_well_formed() {
    for spec in [
        MkvSpec::default(),
        MkvSpec {
            cues_first: true,
            tags_crc: true,
            ..MkvSpec::default()
        },
        MkvSpec {
            seekhead: false,
            cues: false,
            tags: None,
            ..MkvSpec::default()
        },
    ] {
        let f = build_mkv(&spec);
        assert_eq!(clusters(&f).len(), spec.clusters);
    }
}

#[test]
fn a_tag_edit_that_fits_a_void_is_in_place() {
    let spec = MkvSpec {
        tags_pad: 600,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let p = plan(&src, &set("TITLE", &["New title"])).unwrap();
    assert!(p.is_in_place());
    assert_eq!(p.len(), src.len() as u64);
    let out = apply(&p, &src);
    assert_eq!(level50(&out, "TITLE"), ["New title"]);
    assert_eq!(level50(&out, "ARTIST"), ["Someone"]);
    assert_eq!(clusters(&out), clusters(&src));
    // outside the Tags footprint (Tags + the Void behind it) nothing changed;
    // SeekHead and Cues are rebuilt, but with the same bytes
    let (_, _, kids) = segment(&src);
    let tags = kids.iter().position(|e| e.id == ids::TAGS).unwrap();
    let (from, to) = (kids[tags].start, kids[tags + 1].end);
    assert_eq!(kids[tags + 1].id, ids::VOID);
    assert_eq!(out[..from], src[..from]);
    assert_eq!(out[to..], src[to..]);
}

#[test]
fn growing_tags_without_room_rewrites_and_remaps_positions() {
    let src = build_mkv(&MkvSpec::default());
    let long = "v".repeat(5000);
    let p = plan(&src, &set("DESCRIPTION", &[&long])).unwrap();
    assert!(!p.is_in_place());
    let out = apply(&p, &src);
    assert_eq!(level50(&out, "DESCRIPTION"), [long.as_str()]);
    // Cues and SeekHead re-pointed (check_mkv), media untouched
    assert_eq!(clusters(&out), clusters(&src));
    // the padding makes the next growth fit
    let p2 = plan(&out, &set("COMMENT", &["a comment"])).unwrap();
    assert!(p2.is_in_place());
    let out2 = apply(&p2, &out);
    assert_eq!(level50(&out2, "COMMENT"), ["a comment"]);
    assert_eq!(level50(&out2, "DESCRIPTION"), [long.as_str()]);
}

#[test]
fn cues_in_front_of_the_clusters_are_remapped_too() {
    let spec = MkvSpec {
        cues_first: true,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let out = edited(&src, &set("TITLE", &["x".repeat(3000).as_str()]));
    assert_eq!(clusters(&out), clusters(&src));
}

#[test]
fn tags_are_created_before_the_first_cluster_when_missing() {
    let spec = MkvSpec {
        tags: None,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let out = edited(&src, &set("title", &["Made"])); // keys are upper-cased
    assert_eq!(level50(&out, "TITLE"), ["Made"]);
    let l = layout(&out);
    let tags = l.iter().position(|i| *i == ids::TAGS).unwrap();
    let first_cluster = l.iter().position(|i| *i == ids::CLUSTER).unwrap();
    assert!(tags < first_cluster);
    assert_eq!(clusters(&out), clusters(&src));
}

#[test]
fn a_seekhead_is_created_when_missing() {
    let spec = MkvSpec {
        seekhead: false,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let out = edited(&src, &set("TITLE", &["t"]));
    assert_eq!(layout(&out)[0], ids::SEEKHEAD);
    assert_eq!(clusters(&out), clusters(&src));
}

#[test]
fn multiple_values_become_multiple_simple_tags() {
    let src = build_mkv(&MkvSpec::default());
    let out = edited(&src, &set("ARTIST", &["A", "B", "C"]));
    assert_eq!(level50(&out, "ARTIST"), ["A", "B", "C"]);
    let out = edited(&out, &set("ARTIST", &["D"]));
    assert_eq!(level50(&out, "ARTIST"), ["D"]);
}

#[test]
fn clear_removes_a_key_from_every_global_tag_but_not_track_tags() {
    let spec = MkvSpec {
        tags: Some(vec![
            tag(50, None, &[("TITLE", "a"), ("ARTIST", "x")]),
            tag(30, None, &[("ARTIST", "y"), ("GENRE", "g")]),
            tag(50, Some(7), &[("ARTIST", "track"), ("BPS", "1000")]),
        ]),
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let mut e = Edit::new();
    e.tags.clear("artist");
    let out = edited(&src, &e);
    for (_, simple) in global_tags(&out) {
        assert!(simple.iter().all(|(n, _)| n != "ARTIST"));
    }
    assert_eq!(level50(&out, "TITLE"), ["a"]);
    // the track tag is untouched
    let mut tr = TagsRead::default();
    let (_, _, kids) = segment(&out);
    let t = kids.iter().find(|e| e.id == ids::TAGS).unwrap();
    tr.add_tags_body(&out[t.body..t.end]);
    assert_eq!(tr.track_bps.get(&7), Some(&1000));
    let n = out.windows(5).filter(|w| *w == b"track").count();
    assert_eq!(n, 1);
}

#[test]
fn set_only_touches_the_level_50_tag() {
    let spec = MkvSpec {
        tags: Some(vec![
            tag(30, None, &[("TITLE", "album")]),
            tag(50, None, &[("TITLE", "movie")]),
        ]),
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let out = edited(&src, &set("TITLE", &["new"]));
    let g = global_tags(&out);
    assert_eq!(g[0], (30, vec![("TITLE".into(), "album".into())]));
    assert_eq!(g[1], (50, vec![("TITLE".into(), "new".into())]));
}

#[test]
fn a_level_50_tag_is_added_when_only_others_exist() {
    let spec = MkvSpec {
        tags: Some(vec![tag(30, None, &[("TITLE", "album")])]),
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let out = edited(&src, &set("TITLE", &["movie"]));
    assert_eq!(level50(&out, "TITLE"), ["movie"]);
    assert!(global_tags(&out).iter().any(|(l, _)| *l == 30));
}

#[test]
fn tags_with_a_crc_get_a_fresh_crc() {
    let spec = MkvSpec {
        tags_crc: true,
        tags_pad: 400,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    // in place and rewritten: check_mkv validates the CRC in both
    let out = edited(&src, &set("TITLE", &["fits"]));
    assert_eq!(level50(&out, "TITLE"), ["fits"]);
    let out = edited(&out, &set("TITLE", &["y".repeat(4000).as_str()]));
    assert_eq!(level50(&out, "TITLE").len(), 1);
}

#[test]
fn the_segment_title_can_be_cleared() {
    let src = build_mkv(&MkvSpec::default());
    assert_eq!(segment_title(&src).as_deref(), Some("Segment title"));
    let mut e = Edit::new();
    e.clear_segment_title();
    let out = edited(&src, &e);
    assert_eq!(segment_title(&out), None);
    assert_eq!(level50(&out, "TITLE"), ["Old"]);
    assert_eq!(clusters(&out), clusters(&src));
    // nothing to clear: the plan is a no-op
    let p = plan(&out, &e).unwrap();
    assert!(p.is_in_place());
    assert_eq!(apply(&p, &out), out);
}

#[test]
fn the_same_edit_twice_is_a_byte_identical_no_op() {
    let src = build_mkv(&MkvSpec::default());
    let e = set("TITLE", &["same"]);
    let once = edited(&src, &e);
    let p = plan(&once, &e).unwrap();
    assert!(p.is_in_place());
    assert_eq!(apply(&p, &once), once);
}

#[test]
fn attachments_are_added_and_removed() {
    let src = build_mkv(&MkvSpec::default());
    let mut e = Edit::new();
    e.add_attachment(new_att("cover.jpg", "image/jpeg", &[1, 2, 3, 4]))
        .add_attachment(new_att("notes.txt", "text/plain", b"hello"));
    let out = edited(&src, &e);
    let a = attachments(&out);
    assert_eq!(a.len(), 2);
    assert_eq!(
        a[0],
        ("cover.jpg".into(), "image/jpeg".into(), vec![1, 2, 3, 4])
    );
    assert_eq!(a[1].0, "notes.txt");
    assert_eq!(clusters(&out), clusters(&src));
    // UIDs are distinct and non-zero
    let (_, _, kids) = segment(&out);
    let att = kids.iter().find(|e| e.id == ids::ATTACHMENTS).unwrap();
    let uids: Vec<u64> = kids_of(&out, att)
        .iter()
        .map(|f| be(&out, &child(&out, f, ids::FILE_UID).unwrap()))
        .collect();
    assert_eq!(uids.len(), 2);
    assert!(uids[0] != uids[1] && uids.iter().all(|u| *u != 0));

    let mut rm = Edit::new();
    rm.remove_attachments(|f| f.name == "cover.jpg");
    let out2 = edited(&out, &rm);
    let a = attachments(&out2);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].0, "notes.txt");

    // removing the last one leaves a Void, not an empty Attachments
    let mut rm_all = Edit::new();
    rm_all.remove_attachments(|_| true);
    let p = plan(&out2, &rm_all).unwrap();
    assert!(p.is_in_place());
    let out3 = apply(&p, &out2);
    check_mkv(&out3);
    assert!(attachments(&out3).is_empty());
    assert!(!layout(&out3).contains(&ids::ATTACHMENTS));
}

fn kids_of(data: &[u8], e: &E) -> Vec<E> {
    kids(data, e)
        .into_iter()
        .filter(|k| k.id == ids::ATTACHED_FILE)
        .collect()
}

#[test]
fn existing_attachments_are_copied_and_crc_recomputed() {
    let big: Vec<u8> = (0..50_000u32).map(|i| (i % 253) as u8).collect();
    let spec = MkvSpec {
        attachments: Some(vec![
            attached_file("a.bin", "application/octet-stream", 11, &big),
            attached_file("b.png", "image/png", 12, b"png"),
        ]),
        attachments_crc: true,
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let mut e = Edit::new();
    e.remove_attachments(|f| f.uid == Some(12))
        .add_attachment(new_att("c.webp", "image/webp", b"webp"));
    let out = edited(&src, &e); // check_mkv validates the CRC
    let a = attachments(&out);
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].0, "c.webp");
    assert_eq!(
        a[1],
        ("a.bin".into(), "application/octet-stream".into(), big)
    );
    // the new UID avoids the existing one
    let (_, _, k) = segment(&out);
    let att = k.iter().find(|e| e.id == ids::ATTACHMENTS).unwrap();
    let first = kids_of(&out, att)[0];
    assert_ne!(be(&out, &child(&out, &first, ids::FILE_UID).unwrap()), 11);
}

#[test]
fn reading_attachments_back() {
    let spec = MkvSpec {
        attachments: Some(vec![attached_file("x.png", "image/png", 5, b"PNGDATA")]),
        ..MkvSpec::default()
    };
    let src = build_mkv(&spec);
    let mut r = Cursor::new(&src);
    let lay = mkv::scan_file(&mut r, src.len() as u64).unwrap();
    let e = *lay
        .children
        .iter()
        .find(|e| e.id == ids::ATTACHMENTS)
        .unwrap();
    let atts = mkv::read_attachments(&mut r, e).unwrap();
    assert!(!atts.has_crc);
    let f = atts.files[0].as_ref().unwrap();
    assert_eq!(
        (f.name.as_str(), f.mime.as_str(), f.uid),
        ("x.png", "image/png", Some(5))
    );
    assert_eq!(
        mkv::read_file_data(&mut r, f, 1024).unwrap().unwrap(),
        b"PNGDATA"
    );
    assert!(
        mkv::read_file_data(&mut r, f, 3).is_err(),
        "limit is enforced"
    );
}

#[test]
fn invalid_attachments_are_rejected() {
    let src = build_mkv(&MkvSpec::default());
    for (n, m) in [("", "image/png"), ("a.png", "")] {
        let mut e = Edit::new();
        e.add_attachment(new_att(n, m, b"x"));
        assert!(matches!(plan(&src, &e), Err(Error::InvalidEdit(_))));
    }
}

#[test]
fn an_unknown_size_cluster_gets_an_explicit_size() {
    let spec = MkvSpec {
        cues: false,
        ..MkvSpec::default()
    };
    let mut src = build_mkv(&spec);
    let (seg, _, kids) = segment(&src);
    let last = *kids.iter().rev().find(|e| e.id == ids::CLUSTER).unwrap();
    let before = clusters(&src);
    // the size field sits between the 4-byte id and the body
    let size_at = last.start + 4;
    let width = last.body - size_at;
    for b in &mut src[size_at..last.body] {
        *b = 0xFF;
    }
    src[size_at] = 0xFF >> (width - 1);
    let _ = seg;
    let p = plan(&src, &set("TITLE", &["t".repeat(3000).as_str()])).unwrap();
    let out = apply(&p, &src);
    assert_eq!(clusters(&out), before);
}

#[test]
fn unknown_size_segment_is_handled() {
    let mut src = build_mkv(&MkvSpec::default());
    let (seg, _, _) = segment(&src);
    // 8-byte unknown size
    src[seg.start + 4..seg.body].copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    let before = {
        let mut fixed = src.clone();
        fixed[seg.start + 4..seg.body].copy_from_slice(&vint((seg.end - seg.body) as u64, 8));
        clusters(&fixed)
    };
    let out = apply(&plan(&src, &set("TITLE", &["n"])).unwrap(), &src);
    assert_eq!(check_mkv(&out), before);
    assert_eq!(level50(&out, "TITLE"), ["n"]);
}

#[test]
fn trailing_top_level_elements_are_kept() {
    let mut src = build_mkv(&MkvSpec::default());
    let tail = void(40);
    src.extend_from_slice(&tail);
    let p = plan(&src, &set("TITLE", &["k".repeat(2000).as_str()])).unwrap();
    let out = apply(&p, &src);
    assert!(out.ends_with(&tail));
    let body = &out[..out.len() - tail.len()];
    check_mkv(body);
}

#[test]
fn damaged_and_unsupported_files_are_refused() {
    let src = build_mkv(&MkvSpec::default());
    let mut two = src.clone();
    let (seg, _, _) = segment(&src);
    two.extend_from_slice(&src[seg.start..]);
    let mut junk = src.clone();
    let (_, _, kids) = segment(&src);
    junk[kids[2].start] = 0x00; // an invalid id inside the Segment
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("not ebml", b"RIFF....WEBPVP8 ".to_vec()),
        ("truncated", src[..src.len() - 10].to_vec()),
        ("two segments", two),
        ("junk", junk),
        (
            "header only",
            el(ids::EBML, &text(ids::DOC_TYPE, "matroska")),
        ),
    ];
    for (what, c) in cases {
        match plan(&c, &set("TITLE", &["t"])) {
            Err(Error::Malformed(_) | Error::Unsupported(_)) => {}
            other => panic!("{what}: expected an error, got {other:?}"),
        }
    }
}

#[test]
fn padding_option_is_validated_and_used() {
    let src = build_mkv(&MkvSpec::default());
    let e = set("TITLE", &["p".repeat(2000).as_str()]);
    let bad = Options {
        padding: 1,
        ..Options::default()
    };
    assert!(matches!(
        mkv::plan(&mut Cursor::new(&src), &e, &bad),
        Err(Error::InvalidEdit(_))
    ));
    let small = Options {
        padding: 100,
        ..Options::default()
    };
    let p = mkv::plan(&mut Cursor::new(&src), &e, &small).unwrap();
    let out = apply(&p, &src);
    check_mkv(&out);
    let (_, _, kids) = segment(&out);
    let after_tags = kids
        .iter()
        .skip_while(|k| k.id != ids::TAGS)
        .nth(1)
        .unwrap();
    assert_eq!(after_tags.id, ids::VOID);
    assert_eq!(after_tags.end - after_tags.start, 100);
}

#[test]
fn mem_limit_refuses_large_elements() {
    let src = build_mkv(&MkvSpec::default());
    let tiny = Options {
        mem_limit: 8,
        ..Options::default()
    };
    assert!(mkv::plan(&mut Cursor::new(&src), &set("TITLE", &["t"]), &tiny).is_err());
}

#[test]
fn reading_tags_prefers_level_50() {
    let mut r = TagsRead::default();
    let body = [
        tag(30, None, &[("TITLE", "album"), ("GENRE", "g")]),
        tag(50, None, &[("TITLE", "movie"), ("GENRE", " ")]),
        tag(50, Some(3), &[("BPS", "42")]),
    ]
    .concat();
    r.add_tags_body(&body);
    assert_eq!(r.track_bps.get(&3), Some(&42));
    let v = r.into_values();
    assert_eq!(v["TITLE"], ["movie"]);
    assert_eq!(v["GENRE"], ["g"], "a blank level-50 value falls back");
}

#[test]
fn the_plan_refuses_a_changed_source() {
    let src = build_mkv(&MkvSpec::default());
    let p = plan(&src, &set("TITLE", &["q".repeat(3000).as_str()])).unwrap();
    let mut shorter = src.clone();
    shorter.pop();
    let mut out = Vec::new();
    assert!(p.write_to(&mut Cursor::new(&shorter), &mut out).is_err());
}

#[test]
fn many_edits_in_a_row_keep_the_file_consistent() {
    let mut f = build_mkv(&MkvSpec {
        attachments: Some(vec![attached_file("a", "x/y", 1, b"a")]),
        tags_crc: true,
        attachments_crc: true,
        ..MkvSpec::default()
    });
    let media = clusters(&f);
    let mut rng = Rng::new(0xA11C_E5ED);
    for i in 0..60 {
        let mut e = Edit::new();
        match i % 5 {
            0 => {
                e.tags.set("TITLE", ["t".repeat(rng.below(3000))]);
            }
            1 => {
                e.tags.clear("ARTIST");
            }
            2 => {
                e.add_attachment(new_att(&format!("f{i}"), "x/y", &vec![9; rng.below(5000)]));
            }
            3 => {
                let n = format!("f{}", i - 1);
                e.remove_attachments(move |f| f.name == n);
            }
            _ => {
                e.tags.set("COMMENT", [format!("{i}"), "two".into()]);
            }
        }
        f = edited(&f, &e);
        assert_eq!(clusters(&f), media, "edit {i}");
    }
}

#[test]
fn random_damage_never_panics() {
    let src = build_mkv(&MkvSpec {
        attachments: Some(vec![attached_file("a", "x/y", 1, &[3; 300])]),
        tags_pad: 50,
        ..MkvSpec::default()
    });
    let mut rng = Rng::new(0x5EED_0000_4D4B_5600);
    for i in 0..3000 {
        let bad = mutate(&src, &mut rng);
        let mut e = Edit::new();
        match i % 3 {
            0 => {
                e.tags.set("TITLE", ["x".repeat(rng.below(3000))]);
            }
            1 => {
                e.remove_attachments(|_| true);
            }
            _ => {
                e.clear_segment_title()
                    .add_attachment(new_att("n", "a/b", &[1; 10]));
            }
        }
        if let Ok(p) = plan(&bad, &e) {
            let out = rewrite(&p, &bad);
            if p.is_in_place() {
                assert_eq!(patch(&p, &bad), out);
            }
        }
        let mut r = Cursor::new(&bad);
        if let Ok(lay) = mkv::scan_file(&mut r, bad.len() as u64) {
            for c in &lay.children {
                if c.id == ids::ATTACHMENTS
                    && let Ok(a) = mkv::read_attachments(&mut r, *c)
                {
                    for f in a.files.iter().flatten() {
                        let _ = mkv::read_file_data(&mut r, f, 1 << 20);
                    }
                }
            }
        }
        let mut t = TagsRead::default();
        t.add_tags_body(&bad);
    }
}

#[test]
fn the_output_scans_with_attachments_in_order() {
    let src = build_mkv(&MkvSpec {
        attachments: Some(vec![attached_file("a", "x/y", 1, b"abc")]),
        ..MkvSpec::default()
    });
    let mut e = Edit::new();
    e.tags.set("TITLE", ["Indie"]);
    e.add_attachment(new_att("b", "x/z", b"defg"));
    let out = edited(&src, &e);
    let mut r = Cursor::new(&out);
    let layout = mkv::scan_file(&mut r, out.len() as u64).unwrap();
    assert_eq!(layout.damaged, None);
    let clusters = layout
        .children
        .iter()
        .filter(|c| c.id == mkv::ebml::id::CLUSTER);
    assert_eq!(clusters.count(), 5);
    let att = layout
        .children
        .iter()
        .find(|c| c.id == mkv::ebml::id::ATTACHMENTS)
        .unwrap();
    let names: Vec<String> = mkv::read_attachments(&mut r, *att)
        .unwrap()
        .files
        .into_iter()
        .flatten()
        .map(|f| f.name)
        .collect();
    assert_eq!(names, ["b", "a"]);
}
