//! MP4 / M4V backend built on `mp4ameta` (iTunes-style `ilst` atoms).
//!
//! Reading uses `mp4ameta`. Writing uses `tagpatch::mp4`, which plans a new `ilst`
//! with a `free` atom after it as padding so later edits do not move any bytes;
//! the stager executes that plan on a staged copy of the file (a reflink where
//! the filesystem has them). Nothing is re-muxed or re-encoded, every atom we do
//! not touch is kept as is. Using a different parser (`mp4ameta`) to read the
//! result back makes the verification in `write_edited` independent of the writer.
//!
//! Read priority / canonical key per field (first key is the canonical write key):
//!
//! | field       | keys                                             |
//! |-------------|--------------------------------------------------|
//! | title       | `©nam`                                           |
//! | performers  | `©ART`, `aART`                                   |
//! | date        | `©day`                                           |
//! | tags        | `keyw`, `©gen`                                   |
//! | description | `desc`, `ldes`, `©cmt`                           |
//! | source      | `----:com.pornvault:source`, `purl`, `©url`      |
//!
//! Covers: the still is `----:com.pornvault:cover` (WebP, any size), then the
//! standard `covr`; the animated preview is `----:com.pornvault:preview`.
//! `covr` can only hold JPEG/PNG/BMP, so WebP pictures live in our own
//! freeform atoms; other players will not show them. See the notes in the
//! README. Pictures are sorted by what they are (see [`Covers::sort`]): an
//! animated WebP in the cover atom, as older versions wrote, is the preview.
//! Changing either rewrites both freeform atoms; `covr` is only removed when
//! the still is.

use std::{fs::File, path::Path};

use mp4ameta::{Data, DataIdent, Fourcc, Tag};

use super::super::{
    Format, Loaded, MetaError,
    cover::{info_of, sniff_mime},
    model::{Cover, CoverEdit, CoverEdits, Covers, Field},
    normalize::{Codec, Raw, RawWrite, Rule, Schema},
    stage::Stager,
};

pub struct Mp4;

const COVER_KEY: &str = "----:com.pornvault:cover";
const PREVIEW_KEY: &str = "----:com.pornvault:preview";

pub static SCHEMA: Schema = Schema {
    name: "mp4",
    rules: &[
        Rule {
            field: Field::Title,
            read: &["©nam"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Performers,
            read: &["©ART", "aART"],
            codec: Codec::List,
        },
        Rule {
            field: Field::Date,
            read: &["©day"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Tags,
            read: &["keyw", "©gen"],
            codec: Codec::List,
        },
        Rule {
            field: Field::Description,
            read: &["desc", "ldes", "©cmt"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Source,
            read: &["----:com.pornvault:source", "purl", "©url"],
            codec: Codec::Text,
        },
    ],
};

/// `©nam` -> `Fourcc`, `----:mean:name` -> freeform. Keys come from `SCHEMA`.
fn ident(key: &str) -> Option<DataIdent> {
    if let Some(rest) = key.strip_prefix("----:") {
        let (mean, name) = rest.split_once(':')?;
        return Some(DataIdent::freeform(mean.to_owned(), name.to_owned()));
    }
    let bytes: Vec<u8> = key
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect::<Option<_>>()?;
    Some(DataIdent::Fourcc(Fourcc(<[u8; 4]>::try_from(bytes).ok()?)))
}

fn key_of(id: &DataIdent) -> String {
    match id {
        DataIdent::Fourcc(f) => f.to_string(),
        DataIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
    }
}

fn read_tag(path: &Path) -> Result<Tag, MetaError> {
    Tag::read_from_path(path).map_err(|e| MetaError::Parse(e.to_string()))
}

impl Format for Mp4 {
    fn schema(&self) -> &'static Schema {
        &SCHEMA
    }

    fn supports_cover(&self) -> bool {
        true
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError> {
        let tag = read_tag(path)?;
        let mut raw = Raw::new();
        for (id, data) in tag.data() {
            let value = match data {
                Data::Utf8(s) | Data::Utf16(s) => s.clone(),
                _ => continue,
            };
            raw.entry(key_of(id)).or_default().push(value);
        }
        let covers = find_covers(&tag);
        let info_of = |c: Option<&Cover>| c.and_then(|c| info_of(&c.bytes));
        let info = super::info::mp4(path, &tag)?;
        Ok(Loaded {
            raw,
            info,
            cover: info_of(covers.still.as_ref()),
            preview: info_of(covers.preview.as_ref()),
        })
    }

    fn covers(&self, path: &Path) -> Result<Covers, MetaError> {
        Ok(find_covers(&read_tag(path)?))
    }

    fn save(
        &self,
        src: &Path,
        dst: &Path,
        writes: &[RawWrite],
        covers: &CoverEdits,
        stage: &Stager,
    ) -> Result<(), MetaError> {
        save(src, dst, writes, covers, stage)
    }
}

/// The `tagpatch` edit for planned writes and a cover change. `ours` is what
/// the file's freeform atoms hold now (not `covr`).
fn edit_for(writes: &[RawWrite], covers: &CoverEdits, ours: Covers) -> tagpatch::mp4::Edit {
    let mut edit = tagpatch::mp4::Edit::new();
    for w in writes {
        match &w.values {
            Some(values) if !values.is_empty() => {
                edit.set_text(w.key, values.iter().cloned());
            }
            _ => {
                edit.remove(w.key);
                for k in w.also_remove {
                    edit.remove(k);
                }
            }
        }
    }
    if covers.is_keep() {
        return edit;
    }
    if matches!(covers.still, CoverEdit::Remove) {
        edit.remove("covr");
    }
    let after = ours.after(covers);
    for (key, c) in [(COVER_KEY, after.still), (PREVIEW_KEY, after.preview)] {
        match c {
            Some(c) => edit.set_binary(key, c.bytes),
            None => edit.remove(key),
        };
    }
    edit
}

fn save(
    src: &Path,
    dst: &Path,
    writes: &[RawWrite],
    covers: &CoverEdits,
    stage: &Stager,
) -> Result<(), MetaError> {
    let ours = if covers.is_keep() {
        Covers::default()
    } else {
        freeform_covers(&read_tag(src)?)
    };
    let edit = edit_for(writes, covers, ours);
    let plan = tagpatch::mp4::plan(
        &mut File::open(src)?,
        &edit,
        &tagpatch::mp4::Options::default(),
    )?;
    stage.execute(&plan, src, dst)
}

/// The pictures in our freeform atoms, the preview's first.
fn freeform_covers(tag: &Tag) -> Covers {
    let found = [PREVIEW_KEY, COVER_KEY]
        .into_iter()
        .filter_map(ident)
        .flat_map(|id| {
            tag.data_of(&id)
                .filter_map(|d| match d {
                    Data::Reserved(bytes) => sniff_mime(bytes).map(|mime| Cover {
                        mime: mime.to_owned(),
                        bytes: bytes.clone(),
                    }),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    Covers::sort(found)
}

/// The file's pictures: ours, with `covr` as the still if we have none.
fn find_covers(tag: &Tag) -> Covers {
    let mut covers = freeform_covers(tag);
    if covers.still.is_none() {
        covers.still = covr(tag);
    }
    covers
}

fn covr(tag: &Tag) -> Option<Cover> {
    let art = tag.artwork()?;
    let mime = match art.fmt {
        mp4ameta::ImgFmt::Jpeg => "image/jpeg",
        mp4ameta::ImgFmt::Png => "image/png",
        mp4ameta::ImgFmt::Bmp => return None,
    };
    Some(Cover {
        mime: mime.to_owned(),
        bytes: art.data.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::stage::PATCH_BLOCK;
    use crate::testutil::{have_ffmpeg, scratch};
    use std::{fs, process::Command};

    /// A box with a 32-bit size.
    fn put_box(typ: &[u8; 4], body: &[u8]) -> Option<Vec<u8>> {
        let mut v = u32::try_from(body.len() + 8).ok()?.to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        Some(v)
    }

    struct Dir(tempfile::TempDir);
    impl Dir {
        fn new() -> Dir {
            Dir(scratch())
        }
        fn p(&self, n: &str) -> std::path::PathBuf {
            self.0.path().join(n)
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

    fn edit(from: &Path, to: &Path, writes: &[RawWrite], cover: &CoverEdits, st: &Stager) {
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
            let d = Dir::new();
            let (a, b, c) = (d.p("a.mp4"), d.p("b.mp4"), d.p("c.mp4"));
            clip(&a, true, true);
            let long = "A rather longer title than the one before, so the tag atom has to grow";
            edit(&a, &b, &[rw("©nam", &[long])], &CoverEdits::KEEP, &st);
            assert!(decodes(&b), "chunk offsets must still point at the samples");
            assert_eq!(title(&b).as_deref(), Some(long));
            // the artist and comment that were there before are untouched
            let tag = mp4ameta::Tag::read_from_path(&b).unwrap();
            assert_eq!(tag.artist(), Some("Someone"));
            assert_eq!(tag.comment(), Some("old note"));
            assert!(fs::metadata(&b).unwrap().len() > fs::metadata(&a).unwrap().len());

            // second edit: different text, fits the padding -> same size, a block or two differ
            edit(&b, &c, &[rw("©nam", &["Short"])], &CoverEdits::KEEP, &st);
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
        let d = Dir::new();
        let (a, b) = (d.p("a.mp4"), d.p("b.mp4"));
        clip(&a, false, true);
        let tops = tagpatch::mp4::top_level_boxes(&mut File::open(&a).unwrap()).unwrap();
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
            &CoverEdits::KEEP,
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
            let d = Dir::new();
            let (a, b) = (d.p("a.mp4"), d.p("b.mp4"));
            clip(&a, fast, false);
            assert!(mp4ameta::Tag::read_from_path(&a).unwrap().title().is_none());
            edit(
                &a,
                &b,
                &[rw("©nam", &["Brand new"]), rw("desc", &["d"])],
                &CoverEdits::KEEP,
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
        let d = Dir::new();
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
            &CoverEdits::still(CoverEdit::Set(cover.clone())),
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
        edit(
            &b,
            &c,
            &[clear],
            &CoverEdits::still(CoverEdit::Remove),
            &Stager::new(),
        );
        assert!(decodes(&c));
        let t = mp4ameta::Tag::read_from_path(&c).unwrap();
        assert!(t.comment().is_none());
        assert!(t.data_of(&cov).next().is_none());
        assert_eq!(t.title(), Some("Old"), "unrelated items survive");

        // a no-op edit leaves the bytes alone
        edit(&c, &e, &[], &CoverEdits::KEEP, &Stager::new());
        assert_eq!(fs::read(&c).unwrap(), fs::read(&e).unwrap());
    }

    #[test]
    fn still_and_preview_are_stored_side_by_side() {
        if !have_ffmpeg() {
            return;
        }
        let d = Dir::new();
        let src = d.p("a.mp4");
        clip(&src, true, true);
        let anim = d.p("anim.webp");
        let made = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=1:size=64x48:rate=5")
            .args(["-loop", "0"])
            .arg(&anim)
            .status()
            .unwrap();
        assert!(made.success());
        let preview = Cover {
            mime: "image/webp".into(),
            bytes: fs::read(&anim).unwrap(),
        };
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 8));
        let still = Cover {
            mime: "image/webp".into(),
            bytes: crate::meta::cover::encode_webp(&img).unwrap(),
        };
        let st = Stager::new();

        let (b, c, e) = (d.p("b.mp4"), d.p("c.mp4"), d.p("e.mp4"));
        edit(
            &src,
            &b,
            &[],
            &CoverEdits::preview(CoverEdit::Set(preview.clone())),
            &st,
        );
        edit(
            &b,
            &c,
            &[],
            &CoverEdits::still(CoverEdit::Set(still.clone())),
            &st,
        );
        assert!(decodes(&c));
        let covers = Mp4.covers(&c).unwrap();
        assert_eq!(covers.still.unwrap().bytes, still.bytes);
        assert_eq!(covers.preview.unwrap().bytes, preview.bytes);
        edit(&c, &e, &[], &CoverEdits::preview(CoverEdit::Remove), &st);
        let covers = Mp4.covers(&e).unwrap();
        assert_eq!(covers.still.unwrap().bytes, still.bytes);
        assert!(covers.preview.is_none());

        // Older versions stored the preview in the cover atom.
        let (old, moved) = (d.p("old.mp4"), d.p("moved.mp4"));
        let mut legacy = tagpatch::mp4::Edit::new();
        legacy.set_binary(COVER_KEY, preview.bytes.clone());
        let plan = tagpatch::mp4::plan(
            &mut File::open(&src).unwrap(),
            &legacy,
            &tagpatch::mp4::Options::default(),
        )
        .unwrap();
        st.execute(&plan, &src, &old).unwrap();
        let loaded = Mp4.load(&old).unwrap();
        assert!(loaded.cover.is_none());
        assert!(loaded.preview.unwrap().animated);
        edit(
            &old,
            &moved,
            &[],
            &CoverEdits::still(CoverEdit::Set(still.clone())),
            &st,
        );
        let t = mp4ameta::Tag::read_from_path(&moved).unwrap();
        let atom = |name: &'static str| {
            let id = mp4ameta::DataIdent::freeform("com.pornvault", name);
            t.data_of(&id).next().cloned()
        };
        assert!(matches!(atom("cover"), Some(mp4ameta::Data::Reserved(x)) if x == still.bytes));
        assert!(matches!(atom("preview"), Some(mp4ameta::Data::Reserved(x)) if x == preview.bytes));
    }

    #[test]
    fn unsupported_layouts_are_refused_instead_of_corrupted() {
        let d = Dir::new();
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
            &CoverEdits::KEEP,
            &Stager::new(),
        )
        .unwrap_err();
        assert!(matches!(err, MetaError::Unsupported(_)), "{err}");
        assert!(!d.p("y.mp4").exists());
    }
}
