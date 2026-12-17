//! MP4 / M4V backend built on `mp4ameta` (iTunes-style `ilst` atoms).
//!
//! Reading uses `mp4ameta`. Writing is `mp4_write`: it patches the `ilst` atom on a
//! staged copy of the file (a reflink where the filesystem has them), keeping a
//! `free` atom after it as padding so later edits do not move any bytes.
//! Nothing is re-muxed or re-encoded, every atom we do not touch is kept as is.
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

use std::path::Path;

use mp4ameta::{Data, DataIdent, Fourcc, Tag};

use super::super::{
    Format, Loaded, MetaError,
    cover::{info_of, sniff_mime},
    model::{Cover, CoverEdit, Field},
    normalize::{Codec, Raw, RawWrite, Rule, Schema},
    stage::Stager,
};

pub struct Mp4;

pub(super) const COVER_KEY: &str = "----:com.pornvault:cover";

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
        super::mp4_write::save(src, dst, writes, cover, stage)
    }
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
