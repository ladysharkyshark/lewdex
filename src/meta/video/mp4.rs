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
//! Cover: `----:com.pornvault:cover` (WebP, any size), then the standard `covr`.
//! `covr` can only hold JPEG/PNG/BMP, so WebP covers live in our own freeform atom;
//! other players will not show them. See the notes in the README.

use std::{fs::File, path::Path};

use mp4ameta::{Data, DataIdent, Fourcc, Tag};

use super::super::{
    Format, Loaded, MetaError,
    cover::{info_of, sniff_mime},
    model::{Cover, CoverEdit, Field},
    normalize::{Codec, Raw, RawWrite, Rule, Schema},
    stage::Stager,
};

pub struct Mp4;

const COVER_KEY: &str = "----:com.pornvault:cover";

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
        let cover = find_cover(&tag).and_then(|c| info_of(&c.bytes));
        let info = super::info::mp4(path, &tag)?;
        Ok(Loaded { raw, info, cover })
    }

    fn cover(&self, path: &Path) -> Result<Option<Cover>, MetaError> {
        Ok(find_cover(&read_tag(path)?))
    }

    fn save(
        &self,
        src: &Path,
        dst: &Path,
        writes: &[RawWrite],
        cover: &CoverEdit,
        stage: &Stager,
    ) -> Result<(), MetaError> {
        save(src, dst, writes, cover, stage)
    }
}

/// The `tagpatch` edit for planned writes and a cover change.
fn edit_for(writes: &[RawWrite], cover: &CoverEdit) -> tagpatch::mp4::Edit {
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
    match cover {
        CoverEdit::Keep => {}
        CoverEdit::Remove => {
            edit.remove(COVER_KEY).remove("covr");
        }
        CoverEdit::Set(c) => {
            edit.set_binary(COVER_KEY, c.bytes.clone());
        }
    }
    edit
}

fn save(
    src: &Path,
    dst: &Path,
    writes: &[RawWrite],
    cover: &CoverEdit,
    stage: &Stager,
) -> Result<(), MetaError> {
    let edit = edit_for(writes, cover);
    let plan = tagpatch::mp4::plan(
        &mut File::open(src)?,
        &edit,
        &tagpatch::mp4::Options::default(),
    )?;
    stage.execute(&plan, src, dst)
}

fn find_cover(tag: &Tag) -> Option<Cover> {
    let ours = ident(COVER_KEY)?;
    for d in tag.data_of(&ours) {
        if let Data::Reserved(bytes) = d
            && let Some(mime) = sniff_mime(bytes)
        {
            return Some(Cover {
                mime: mime.to_owned(),
                bytes: bytes.clone(),
            });
        }
    }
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
    use std::{fs, process::Command};

    /// A box with a 32-bit size.
    fn put_box(typ: &[u8; 4], body: &[u8]) -> Option<Vec<u8>> {
        let mut v = u32::try_from(body.len() + 8).ok()?.to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        Some(v)
    }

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
