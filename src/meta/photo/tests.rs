//! Backend tests on synthetic images (nothing here reads a real photo).

use std::path::Path;

use super::testutil::*;
use crate::meta::{
    self, Format, MetaError, format_for,
    model::{CoverEdit, CoverEdits, CoverSlot, Field, Metadata, Snapshot},
    read_snapshot, write_edited,
};

fn same<T: PartialEq>(a: &T, b: &T, msg: &str) {
    assert!(a == b, "{msg}");
}

fn snap(p: &Path) -> Snapshot {
    read_snapshot(p).unwrap()
}

fn edit(src: &Path, dst: &Path, f: impl FnOnce(&mut Metadata)) -> Result<(), MetaError> {
    let mut want = snap(src).metadata;
    f(&mut want);
    write_edited(
        src,
        dst,
        &want,
        &CoverEdits::KEEP,
        &crate::meta::stage::Stager::new(),
    )
    .map(drop)
}

fn full() -> Metadata {
    Metadata {
        title: Some("A Title".into()),
        performers: vec!["Ann Example".into(), "Bo Example".into()],
        date: Some("2024-05-06".into()),
        tags: vec!["femboy".into(), "gay".into(), "two words".into()],
        description: Some("First line\nSecond line".into()),
        source: Some("https://example.com/post?id=1&x=2".into()),
    }
}

/// The XMP packet text of a written file.
fn packet(bytes: &[u8], jpeg: bool) -> String {
    if jpeg {
        let (segs, _) = jpeg_parts(bytes);
        let s = segs
            .iter()
            .find(|s| is_xmp_segment(s))
            .expect("xmp segment");
        String::from_utf8(s.1[29..].to_vec()).unwrap()
    } else {
        let c = png_chunks(bytes)
            .into_iter()
            .find(is_xmp_chunk)
            .expect("xmp chunk");
        String::from_utf8(c.1[22..].to_vec()).unwrap()
    }
}

// ---------------------------------------------------------------- reading

#[test]
fn jpeg_fallbacks_and_provenance() {
    let d = Dir::new();
    let p = d.file("a.jpg", &sample_jpeg());
    let s = snap(&p);
    let m = &s.metadata;
    assert_eq!(m.title.as_deref(), Some("xp title \u{1F49C}"));
    assert_eq!(s.provenance[&Field::Title], "exif:XPTitle");
    assert_eq!(m.performers, ["Exif Artist"]);
    assert_eq!(s.provenance[&Field::Performers], "exif:Artist");
    assert_eq!(m.date.as_deref(), Some("2021-03-04T05:06:07+02:00"));
    assert_eq!(s.provenance[&Field::Date], "exif:DateTimeOriginal");
    assert_eq!(m.tags, ["xpone", "xptwo"]);
    assert_eq!(
        m.description.as_deref(),
        Some("exif description"),
        "EXIF beats the JPEG comment"
    );
    assert_eq!(s.provenance[&Field::Description], "exif:ImageDescription");
    assert_eq!(m.source, None);
    assert_eq!(s.write_targets[&Field::Title], "dc:title");

    let i = &s.info;
    assert_eq!(
        (i.container.as_str(), i.width, i.height),
        ("JPEG", Some(48), Some(32))
    );
    assert!(i.streams.is_empty());
    assert_eq!(i.size, std::fs::metadata(&p).unwrap().len());
    assert_eq!(i.extra["Camera"], "ACME Cam 9");
    assert_eq!(i.extra["EXIF"], "yes");
    assert_eq!(i.extra["ICC profile"], "yes");
    assert_eq!(i.extra["DPI"], "300");
    assert!(i.extra["Orientation"].contains("90"), "{:?}", i.extra);
    assert!(
        i.extra.contains_key("Exposure") && i.extra.contains_key("Aperture"),
        "{:?}",
        i.extra
    );
    assert!(!i.extra.contains_key("XMP"));
}

#[test]
fn jpeg_comment_is_the_last_description_fallback() {
    let d = Dir::new();
    let j = insert_after_app0(
        &plain_jpeg(16, 16),
        &[jpeg_segment(0xFE, b"only a comment")],
    );
    let s = snap(&d.file("a.jpg", &j));
    assert_eq!(s.metadata.description.as_deref(), Some("only a comment"));
    assert_eq!(s.provenance[&Field::Description], "jpeg:Comment");
    assert_eq!(s.info.extra.get("DPI"), None);
}

#[test]
fn png_text_fallbacks_and_provenance() {
    let d = Dir::new();
    let p = d.file(
        "a.png",
        &insert_after_ihdr(
            &plain_png(40, 30),
            &[
                png_chunk(
                    b"pHYs",
                    &[&11811u32.to_be_bytes()[..], &11811u32.to_be_bytes(), &[1]].concat(),
                ),
                text_chunk("Title", "png title"),
                text_chunk("Author", "Png Author"),
                ztxt_chunk("Description", "compressed png description"),
                text_chunk("Source", "https://png.example/src"),
                itxt_chunk("Comment", "utf8 comment \u{4F60}\u{597D}"),
                text_chunk("Creation Time", "2019-02-03T04:05:06"),
            ],
        ),
    );
    let s = snap(&p);
    let m = &s.metadata;
    assert_eq!(
        (m.title.as_deref(), s.provenance[&Field::Title].as_str()),
        (Some("png title"), "png:Title")
    );
    assert_eq!(m.performers, ["Png Author"]);
    assert_eq!(m.description.as_deref(), Some("compressed png description"));
    assert_eq!(s.provenance[&Field::Description], "png:Description");
    assert_eq!(m.source.as_deref(), Some("https://png.example/src"));
    assert_eq!(
        m.date.as_deref(),
        Some("2019-02-03"),
        "zone-less time keeps the date only"
    );
    assert_eq!(s.provenance[&Field::Date], "png:Creation Time");
    assert!(m.tags.is_empty());
    let i = &s.info;
    assert_eq!(
        (i.container.as_str(), i.width, i.height),
        ("PNG", Some(40), Some(30))
    );
    assert_eq!(i.extra["Colour type"], "RGB");
    assert_eq!(i.extra["Bit depth"], "8");
    assert_eq!(i.extra["DPI"], "300");
    assert!(!i.extra.contains_key("EXIF"));
}

#[test]
fn png_comment_and_exif_chunk() {
    let d = Dir::new();
    let p = d.file("a.png", &sample_png());
    let s = snap(&p);
    // eXIf outranks png text.
    assert_eq!(s.provenance[&Field::Title], "exif:XPTitle");
    assert_eq!(s.provenance[&Field::Description], "exif:ImageDescription");
    assert_eq!(
        s.metadata.source.as_deref(),
        Some("https://png.example/src")
    );
    assert_eq!(s.info.extra["EXIF"], "yes");
    assert_eq!(s.info.extra["ICC profile"], "yes");

    let q = d.file(
        "b.png",
        &insert_after_ihdr(
            &plain_png(8, 8),
            &[itxt_chunk("Comment", "utf8 comment \u{4F60}\u{597D}")],
        ),
    );
    assert_eq!(
        snap(&q).metadata.description.as_deref(),
        Some("utf8 comment \u{4F60}\u{597D}")
    );
}

#[test]
fn junk_dates_and_sources_never_block_edits() {
    let d = Dir::new();
    let p = d.file(
        "a.png",
        &insert_after_ihdr(
            &plain_png(8, 8),
            &[
                text_chunk("Source", "Digital Camera"),
                text_chunk("Creation Time", "Mon, 02 Jan 2006 15:04:05 +0000"),
            ],
        ),
    );
    let m = snap(&p).metadata;
    assert_eq!((m.source, m.date), (None, None));
}

// ---------------------------------------------------------------- writing

fn check_write_roundtrip(name: &str, src_bytes: Vec<u8>, jpeg: bool) {
    let d = Dir::new();
    let src = d.file(name, &src_bytes);
    let dst = d.path(&format!("out-{name}"));
    let before = read(&src);
    let want = full();
    write_edited(
        &src,
        &dst,
        &want,
        &CoverEdits::KEEP,
        &crate::meta::stage::Stager::new(),
    )
    .unwrap();

    same(&read(&src), &before, "src must not be touched");
    let s = snap(&dst);
    assert_eq!(s.metadata, want);
    for f in Field::ALL {
        assert!(
            s.provenance[&f].starts_with("dc:"),
            "{f:?} read from {}",
            s.provenance[&f]
        );
    }
    assert_eq!(s.info.extra["XMP"], "yes");
    assert_eq!(pixels(&src), pixels(&dst), "decoded pixels differ");

    // The XMP shapes.
    let x = packet(&read(&dst), jpeg);
    let after = |tag: &str| {
        x[x.find(tag)
            .unwrap_or_else(|| panic!("{tag} missing in {x}"))..]
            .to_owned()
    };
    assert!(
        after("<dc:title>").starts_with("<dc:title>\n")
            || after("<dc:title>").contains("<rdf:Alt>"),
        "{x}"
    );
    assert!(after("<dc:title").contains("x-default"), "{x}");
    assert!(
        after("<dc:creator").trim_start().contains("<rdf:Seq>"),
        "{x}"
    );
    assert!(after("<dc:subject").contains("<rdf:Bag>"), "{x}");
    assert!(after("<dc:date").contains("<rdf:Seq>"), "{x}");
    assert!(after("<dc:description").contains("<rdf:Alt>"), "{x}");
}

#[test]
fn jpeg_write_roundtrip() {
    check_write_roundtrip("a.jpg", sample_jpeg(), true);
}

#[test]
fn png_write_roundtrip() {
    check_write_roundtrip("a.png", sample_png(), false);
}

#[test]
fn jpeg_other_segments_survive_byte_identical() {
    let d = Dir::new();
    let src = d.file("a.jpg", &sample_jpeg());
    let dst = d.path("o.jpg");
    edit(&src, &dst, |m| *m = full()).unwrap();
    let (a, a_tail) = jpeg_parts(&read(&src));
    let (b, b_tail) = jpeg_parts(&read(&dst));
    let b_no_xmp: Vec<_> = b.iter().filter(|s| !is_xmp_segment(s)).cloned().collect();
    same(
        &a,
        &b_no_xmp,
        "every non-XMP segment (JFIF, EXIF, ICC, COM, tables) unchanged and in order",
    );
    same(&a_tail, &b_tail, "scan data identical");
    assert_eq!(b.iter().filter(|s| is_xmp_segment(s)).count(), 1);
    // The EXIF is still readable from the new file.
    assert_eq!(snap(&dst).info.extra["Camera"], "ACME Cam 9");
}

#[test]
fn png_other_chunks_survive_byte_identical() {
    let d = Dir::new();
    let src = d.file("a.png", &sample_png());
    let dst = d.path("o.png");
    edit(&src, &dst, |m| *m = full()).unwrap();
    let a = png_chunks(&read(&src));
    let b = png_chunks(&read(&dst));
    let b_no_xmp: Vec<_> = b.iter().filter(|c| !is_xmp_chunk(c)).cloned().collect();
    same(
        &a,
        &b_no_xmp,
        "tEXt / zTXt / iTXt / pHYs / gAMA / iCCP / eXIf / IDAT unchanged and in order",
    );
    assert_eq!(b.iter().filter(|c| is_xmp_chunk(c)).count(), 1);
    assert!(a.iter().any(|(k, _)| k == b"pHYs") && a.iter().any(|(k, _)| k == b"iCCP"));
}

#[test]
fn resaving_does_not_grow_or_duplicate() {
    for (name, bytes, jpeg) in [
        ("a.jpg", sample_jpeg(), true),
        ("a.png", sample_png(), false),
    ] {
        let d = Dir::new();
        let p0 = d.file(name, &bytes);
        let p1 = d.path(&format!("1-{name}"));
        edit(&p0, &p1, |m| *m = full()).unwrap();

        // Same content again: nothing to write, byte-identical copy.
        let p2 = d.path(&format!("2-{name}"));
        edit(&p1, &p2, |_| {}).unwrap();
        same(&read(&p1), &read(&p2), "no-op edit is a verbatim copy");

        // Change, then change back, repeatedly: stable size, no duplicated items.
        let mut cur = p1.clone();
        for i in 0..4 {
            let next = d.path(&format!("n{i}-{name}"));
            edit(&cur, &next, |m| {
                if i % 2 == 0 {
                    m.tags.push("extra".into());
                    m.performers.push("Cy".into());
                    m.title = Some("Other".into());
                } else {
                    m.tags = full().tags;
                    m.performers = full().performers;
                    m.title = full().title;
                }
            })
            .unwrap();
            cur = next;
        }
        assert_eq!(snap(&cur).metadata, full());
        assert_eq!(read(&cur).len(), read(&p1).len(), "size must be stable");
        let x = packet(&read(&cur), jpeg);
        assert_eq!(x.matches("<rdf:li>femboy</rdf:li>").count(), 1, "{x}");
        assert_eq!(x.matches("Ann Example").count(), 1, "{x}");
        assert_eq!(x.matches("<?xpacket begin").count(), 1);
        if jpeg {
            assert_eq!(
                jpeg_parts(&read(&cur))
                    .0
                    .iter()
                    .filter(|s| is_xmp_segment(s))
                    .count(),
                1
            );
        } else {
            assert_eq!(
                png_chunks(&read(&cur))
                    .iter()
                    .filter(|c| is_xmp_chunk(c))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn unicode_and_xml_specials_survive() {
    for (name, bytes, jpeg) in [
        ("a.jpg", plain_jpeg(16, 16), true),
        ("a.png", plain_png(16, 16), false),
    ] {
        let d = Dir::new();
        let src = d.file(name, &bytes);
        let dst = d.path(&format!("o-{name}"));
        let want = Metadata {
            title: Some("Zo\u{eb} \u{1F49C} <b>\"q\"</b> & 'a' ]]> \u{4F60}\u{597D}".into()),
            performers: vec![
                "Zo\u{eb} \u{1F49C}".into(),
                "A & B <c>".into(),
                "\u{65E5}\u{672C}\u{8A9E}".into(),
            ],
            date: Some("2020-01-02T03:04:05+09:00".into()),
            tags: vec![
                "\u{65E5}\u{672C}\u{8A9E}".into(),
                "a<b&c".into(),
                "\u{1F49C}".into(),
            ],
            description: Some("<p>line one</p>\n\tindented & \"quoted\"".into()),
            source: Some("https://example.com/?a=1&b=<2>#frag".into()),
        };
        write_edited(
            &src,
            &dst,
            &want,
            &CoverEdits::KEEP,
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        let got = snap(&dst).metadata;
        assert_eq!(got, want);
        // Valid UTF-8 / XML in the file, and a second pass reads the same.
        let x = packet(&read(&dst), jpeg);
        assert!(x.contains("&lt;b&gt;") || x.contains("&lt;b>"), "{x}");
        assert_eq!(pixels(&src), pixels(&dst));
    }
}

#[test]
fn control_characters_are_refused() {
    let d = Dir::new();
    let src = d.file("a.png", &plain_png(8, 8));
    let e = edit(&src, &d.path("o.png"), |m| {
        m.title = Some("bad \u{1} title".into())
    })
    .unwrap_err();
    assert!(matches!(e, MetaError::Invalid(_)), "{e}");
}

// ---------------------------------------------------------------- clearing

#[test]
fn clearing_fields() {
    let d = Dir::new();
    let src = d.file("a.png", &plain_png(8, 8));
    let one = d.path("1.png");
    edit(&src, &one, |m| *m = full()).unwrap();

    let two = d.path("2.png");
    edit(&one, &two, |m| {
        m.title = None;
        m.tags.clear();
        m.source = None;
        m.date = None;
    })
    .unwrap();
    let s = snap(&two);
    assert_eq!(s.metadata.title, None);
    assert!(s.metadata.tags.is_empty());
    assert_eq!(s.metadata.source, None);
    assert_eq!(s.metadata.date, None);
    assert_eq!(
        s.metadata.performers,
        full().performers,
        "untouched fields stay"
    );
    let x = packet(&read(&two), false);
    for gone in ["dc:title", "dc:subject", "dc:source", "dc:date"] {
        assert!(!x.contains(gone), "{gone} still in {x}");
    }

    // Clear everything: still a valid file with an (empty) packet.
    let three = d.path("3.png");
    edit(&two, &three, |m| *m = Metadata::default()).unwrap();
    assert_eq!(snap(&three).metadata, Metadata::default());
    assert_eq!(pixels(&src), pixels(&three));
}

#[test]
fn clearing_a_field_with_a_read_only_fallback_is_refused_clearly() {
    let d = Dir::new();
    let src = d.file("a.jpg", &sample_jpeg());
    let e = edit(&src, &d.path("o.jpg"), |m| m.title = None).unwrap_err();
    match e {
        MetaError::Invalid(m) => assert!(m.contains("exif:XPTitle"), "{m}"),
        e => panic!("{e}"),
    }
    assert!(!d.path("o.jpg").exists());

    // Writing a value shadows the fallback (and leaves it in the file).
    let one = d.path("1.jpg");
    edit(&src, &one, |m| m.title = Some("Mine".into())).unwrap();
    let s = snap(&one);
    assert_eq!(
        (
            s.metadata.title.as_deref(),
            s.provenance[&Field::Title].as_str()
        ),
        (Some("Mine"), "dc:title")
    );
    let (a, _) = jpeg_parts(&read(&src));
    let (b, _) = jpeg_parts(&read(&one));
    assert!(a.iter().all(|s| b.contains(s)));
    // Now it can be cleared again only if the fallback is gone: it is not.
    assert!(edit(&one, &d.path("2.jpg"), |m| m.title = None).is_err());
}

#[test]
fn clearing_a_junk_fallback_is_allowed() {
    let d = Dir::new();
    let src = d.file(
        "a.png",
        &insert_after_ihdr(&plain_png(8, 8), &[text_chunk("Source", "Digital Camera")]),
    );
    let one = d.path("1.png");
    edit(&src, &one, |m| m.source = Some("https://a.example/".into())).unwrap();
    edit(&one, &d.path("2.png"), |m| m.source = None).unwrap();
}

// ---------------------------------------------------------------- foreign XMP

const FOREIGN: &str = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" xmlns:xmpMM="http://ns.adobe.com/xap/1.0/mm/" xmlns:stEvt="http://ns.adobe.com/xap/1.0/sType/ResourceEvent#" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" xmp:CreatorTool="Foreign Tool 1.0" xmp:CreateDate="2017-06-07T08:09:10" photoshop:DateCreated="2018-01-02" crs:Exposure2012="+0.50"><dc:format>image/png</dc:format><dc:title>plain old title</dc:title><dc:subject><rdf:Seq><rdf:li>seqtag</rdf:li></rdf:Seq></dc:subject><xmpMM:History><rdf:Seq><rdf:li rdf:parseType="Resource"><stEvt:action>saved</stEvt:action><stEvt:when>2018-01-02T03:04:05Z</stEvt:when></rdf:li></rdf:Seq></xmpMM:History></rdf:Description></rdf:RDF></x:xmpmeta>
<?xpacket end="w"?>"#;

fn with_foreign_xmp(jpeg: bool) -> Vec<u8> {
    if jpeg {
        let mut p = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        p.extend(FOREIGN.as_bytes());
        insert_after_app0(&sample_jpeg(), &[jpeg_segment(0xE1, &p)])
    } else {
        let mut p = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        p.extend(FOREIGN.as_bytes());
        insert_after_ihdr(&sample_png(), &[png_chunk(b"iTXt", &p)])
    }
}

#[test]
fn foreign_xmp_properties_survive() {
    for (name, jpeg) in [("a.jpg", true), ("a.png", false)] {
        let d = Dir::new();
        let src = d.file(name, &with_foreign_xmp(jpeg));
        let s = snap(&src);
        // Plain-string dc:title and Seq dc:subject are readable.
        assert_eq!(s.metadata.title.as_deref(), Some("plain old title"));
        assert_eq!(s.provenance[&Field::Title], "dc:title");
        assert_eq!(s.metadata.tags, ["seqtag"]);
        assert_eq!(
            s.metadata.date.as_deref(),
            Some("2018-01-02"),
            "photoshop:DateCreated is read"
        );
        assert_eq!(s.provenance[&Field::Date], "photoshop:DateCreated");

        let dst = d.path(&format!("o-{name}"));
        edit(&src, &dst, |m| {
            m.title = Some("New".into());
            m.tags = vec!["a".into(), "b".into()];
            m.date = Some("2024-01-01".into());
        })
        .unwrap();
        let s = snap(&dst);
        assert_eq!(s.metadata.date.as_deref(), Some("2024-01-01"));
        assert_eq!(s.provenance[&Field::Date], "dc:date");
        let x = packet(&read(&dst), jpeg);
        // Canonical forms replaced the odd ones.
        let title = &x[x.find("<dc:title").unwrap()..];
        assert!(
            title.contains("x-default") && !title.contains("plain old title"),
            "{x}"
        );
        let subj = &x[x.find("<dc:subject").unwrap()..];
        assert!(
            subj.contains("<rdf:Bag>") && !subj.contains("seqtag"),
            "{x}"
        );
        // Foreign properties kept.
        for keep in [
            "Foreign Tool 1.0",
            "image/png",
            "+0.50",
            "saved",
            "2018-01-02T03:04:05Z",
            "2017-06-07T08:09:10",
            "2018-01-02",
        ] {
            assert!(x.contains(keep), "{keep} lost: {x}");
        }
        assert!(x.contains("History") && x.contains("Exposure2012"), "{x}");

        // Clearing the date also removes the XMP fallbacks (not the EXIF one).
        let cleared = d.path(&format!("c-{name}"));
        let e = edit(&dst, &cleared, |m| m.date = None);
        // EXIF DateTimeOriginal is a read-only fallback here, so this must be refused...
        assert!(matches!(e, Err(MetaError::Invalid(_))), "{e:?}");
    }
}

#[test]
fn clearing_date_removes_xmp_fallbacks() {
    for (name, jpeg) in [("a.jpg", true), ("a.png", false)] {
        let d = Dir::new();
        // Same foreign XMP but no EXIF: build from plain images.
        let base = if jpeg {
            plain_jpeg(16, 16)
        } else {
            plain_png(16, 16)
        };
        let bytes = if jpeg {
            let mut p = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
            p.extend(FOREIGN.as_bytes());
            insert_after_app0(&base, &[jpeg_segment(0xE1, &p)])
        } else {
            let mut p = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
            p.extend(FOREIGN.as_bytes());
            insert_after_ihdr(&base, &[png_chunk(b"iTXt", &p)])
        };
        let src = d.file(name, &bytes);
        let one = d.path(&format!("1-{name}"));
        edit(&src, &one, |m| m.date = Some("2024-01-01".into())).unwrap();
        let two = d.path(&format!("2-{name}"));
        edit(&one, &two, |m| m.date = None).unwrap();
        assert_eq!(snap(&two).metadata.date, None);
        let x = packet(&read(&two), jpeg);
        assert!(
            !x.contains("DateCreated") && !x.contains("CreateDate"),
            "{x}"
        );
        assert!(x.contains("Foreign Tool 1.0"), "{x}");
    }
}

#[test]
fn unreadable_xmp_blocks_writes_but_not_reads() {
    let d = Dir::new();
    let mut p = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    p.extend(b"<?xpacket begin=\"\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF><broken");
    let j = insert_after_app0(&sample_jpeg(), &[jpeg_segment(0xE1, &p)]);
    let src = d.file("a.jpg", &j);
    let s = snap(&src);
    assert_eq!(s.info.extra["XMP"], "unreadable");
    assert_eq!(s.metadata.description.as_deref(), Some("exif description"));
    let e = edit(&src, &d.path("o.jpg"), |m| {
        m.source = Some("https://x.example/".into())
    })
    .unwrap_err();
    assert!(matches!(e, MetaError::Parse(_)), "{e}");
    same(&read(&src), &j, "src untouched");
}

// ---------------------------------------------------------------- misc

#[test]
fn photos_have_no_cover() {
    let d = Dir::new();
    let src = d.file("a.png", &plain_png(8, 8));
    let f = format_for(&src).unwrap();
    assert!(!f.supports_cover());
    assert!(f.cover(&src, CoverSlot::Still).unwrap().is_none());
    let dst = d.path("o.png");
    let cover = meta::model::Cover {
        mime: "image/png".into(),
        bytes: plain_png(4, 4),
    };
    for c in [
        CoverEdits::still(CoverEdit::Remove),
        CoverEdits::still(CoverEdit::Set(cover)),
    ] {
        assert!(matches!(
            f.save(&src, &dst, &[], &c, &crate::meta::stage::Stager::new()),
            Err(MetaError::Invalid(_))
        ));
        assert!(matches!(
            write_edited(
                &src,
                &dst,
                &Metadata::default(),
                &c,
                &crate::meta::stage::Stager::new()
            ),
            Err(MetaError::Invalid(_))
        ));
    }
    assert!(!dst.exists());
}

#[test]
fn metadata_less_images_load_and_save() {
    let d = Dir::new();
    for (name, bytes) in [("a.jpg", plain_jpeg(20, 10)), ("a.png", plain_png(20, 10))] {
        let src = d.file(name, &bytes);
        let s = snap(&src);
        assert_eq!(s.metadata, Metadata::default());
        assert_eq!((s.info.width, s.info.height), (Some(20), Some(10)));
        let dst = d.path(&format!("o-{name}"));
        edit(&src, &dst, |m| m.title = Some("T".into())).unwrap();
        assert_eq!(snap(&dst).metadata.title.as_deref(), Some("T"));
        assert_eq!(pixels(&src), pixels(&dst));
        // Clearing in a file that has no XMP is a verbatim copy.
        let nop = d.path(&format!("n-{name}"));
        write_edited(
            &src,
            &nop,
            &Metadata::default(),
            &CoverEdits::KEEP,
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        same(&read(&src), &read(&nop), "verbatim copy");
    }
}

#[test]
fn corrupt_files_error_instead_of_panicking() {
    let d = Dir::new();
    let j = sample_jpeg();
    let p = sample_png();
    for (name, bytes) in [
        ("empty.jpg", Vec::new()),
        ("trunc.jpg", j[..j.len() / 3].to_vec()),
        ("garbage.png", b"definitely not a png".to_vec()),
        ("trunc.png", p[..p.len() / 2].to_vec()),
    ] {
        let f = d.file(name, &bytes);
        let r = std::panic::catch_unwind(|| read_snapshot(&f));
        assert!(r.is_ok(), "{name} panicked");
    }
}

#[test]
fn webp_and_avif_are_declared_but_unimplemented() {
    use crate::meta::photo::{avif::Avif, webp::Webp};
    for p in ["x.webp", "x.avif"] {
        assert!(format_for(Path::new(p)).is_some());
        assert!(!meta::is_implemented(Path::new(p)));
    }
    Webp.schema().check().unwrap();
    Avif.schema().check().unwrap();
    assert!(std::panic::catch_unwind(|| Webp.load(Path::new("x.webp"))).is_err());
    assert!(
        std::panic::catch_unwind(|| Avif.cover(Path::new("x.avif"), CoverSlot::Still)).is_err()
    );
    assert!(matches!(
        read_snapshot(Path::new("x.webp")),
        Err(MetaError::Unsupported(_))
    ));
}

mod damage {
    use proptest::prelude::*;

    use super::*;

    /// A change to a file: overwrite, insert or delete bytes at a position
    /// given as a fraction of the length, or cut the file there.
    #[derive(Clone, Debug)]
    enum Hurt {
        Set(f64, u8),
        Insert(f64, Vec<u8>),
        Remove(f64, usize),
        Truncate(f64),
    }

    fn hurt() -> impl Strategy<Value = Hurt> {
        prop_oneof![
            (0.0..1.0, any::<u8>()).prop_map(|(at, b)| Hurt::Set(at, b)),
            (0.0..1.0, prop::collection::vec(any::<u8>(), 1..16))
                .prop_map(|(at, b)| Hurt::Insert(at, b)),
            (0.0..1.0, 1usize..64).prop_map(|(at, n)| Hurt::Remove(at, n)),
            (0.0..1.0).prop_map(Hurt::Truncate),
        ]
    }

    fn apply(mut bytes: Vec<u8>, hurts: &[Hurt]) -> Vec<u8> {
        for h in hurts {
            let at = |f: f64| ((bytes.len() as f64) * f) as usize;
            match h {
                Hurt::Set(f, b) => {
                    let i = at(*f);
                    if let Some(x) = bytes.get_mut(i) {
                        *x = *b;
                    }
                }
                Hurt::Insert(f, b) => {
                    let i = at(*f);
                    bytes.splice(i..i, b.iter().copied());
                }
                Hurt::Remove(f, n) => {
                    let i = at(*f);
                    let end = (i + n).min(bytes.len());
                    bytes.drain(i..end);
                }
                Hurt::Truncate(f) => bytes.truncate(at(*f)),
            }
        }
        bytes
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]

        #[test]
        fn damaged_photos_are_errors_not_panics(
            jpeg in any::<bool>(),
            hurts in prop::collection::vec(hurt(), 1..6),
        ) {
            let d = Dir::new();
            let (name, src) = if jpeg {
                ("x.jpg", sample_jpeg())
            } else {
                ("x.png", sample_png())
            };
            let f = d.file(name, &apply(src, &hurts));
            // Reading may fail; it must not panic.
            if read_snapshot(&f).is_ok() {
                // A file that reads must also survive an edit attempt.
                let _ = edit(&f, &d.path("out"), |m| m.title = Some("t".into()));
            }
        }
    }
}
