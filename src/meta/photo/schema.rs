//! Read-priority tables. The first key of every rule is the canonical write key and
//! must stay an XMP key (`dc:*`), see the module docs of `photo`.

use super::super::{
    model::Field,
    normalize::{Codec, Rule, Schema},
};

macro_rules! rules {
    ($title:expr, $perf:expr, $date:expr, $tags:expr, $desc:expr, $src:expr) => {
        &[
            Rule {
                field: Field::Title,
                read: $title,
                codec: Codec::Text,
            },
            Rule {
                field: Field::Performers,
                read: $perf,
                codec: Codec::List,
            },
            Rule {
                field: Field::Date,
                read: $date,
                codec: Codec::Text,
            },
            Rule {
                field: Field::Tags,
                read: $tags,
                codec: Codec::List,
            },
            Rule {
                field: Field::Description,
                read: $desc,
                codec: Codec::Text,
            },
            Rule {
                field: Field::Source,
                read: $src,
                codec: Codec::Text,
            },
        ]
    };
}

pub static JPEG: Schema = Schema {
    name: "jpeg",
    rules: rules!(
        &["dc:title", "exif:XPTitle"],
        &["dc:creator", "exif:Artist", "exif:XPAuthor"],
        &[
            "dc:date",
            "photoshop:DateCreated",
            "xmp:CreateDate",
            "exif:DateTimeOriginal"
        ],
        &["dc:subject", "exif:XPKeywords"],
        &[
            "dc:description",
            "exif:ImageDescription",
            "exif:XPComment",
            "jpeg:Comment"
        ],
        &["dc:source"]
    ),
};

pub static PNG: Schema = Schema {
    name: "png",
    rules: rules!(
        &["dc:title", "exif:XPTitle", "png:Title"],
        &["dc:creator", "exif:Artist", "exif:XPAuthor", "png:Author"],
        &[
            "dc:date",
            "photoshop:DateCreated",
            "xmp:CreateDate",
            "exif:DateTimeOriginal",
            "png:Creation Time"
        ],
        &["dc:subject", "exif:XPKeywords"],
        &[
            "dc:description",
            "exif:ImageDescription",
            "exif:XPComment",
            "png:Description",
            "png:Comment"
        ],
        &["dc:source", "png:Source"]
    ),
};

/// WebP carries EXIF and XMP chunks, no text chunks.
pub static WEBP: Schema = Schema {
    name: "webp",
    rules: rules!(
        &["dc:title", "exif:XPTitle"],
        &["dc:creator", "exif:Artist", "exif:XPAuthor"],
        &[
            "dc:date",
            "photoshop:DateCreated",
            "xmp:CreateDate",
            "exif:DateTimeOriginal"
        ],
        &["dc:subject", "exif:XPKeywords"],
        &["dc:description", "exif:ImageDescription", "exif:XPComment"],
        &["dc:source"]
    ),
};

/// AVIF carries EXIF and XMP items.
pub static AVIF: Schema = Schema {
    name: "avif",
    rules: rules!(
        &["dc:title", "exif:XPTitle"],
        &["dc:creator", "exif:Artist", "exif:XPAuthor"],
        &[
            "dc:date",
            "photoshop:DateCreated",
            "xmp:CreateDate",
            "exif:DateTimeOriginal"
        ],
        &["dc:subject", "exif:XPKeywords"],
        &["dc:description", "exif:ImageDescription", "exif:XPComment"],
        &["dc:source"]
    ),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_are_consistent_and_write_to_xmp() {
        for s in [&JPEG, &PNG, &WEBP, &AVIF] {
            s.check().unwrap();
            for k in s.canonical_keys() {
                assert!(
                    k.starts_with("dc:"),
                    "{}: canonical key {k} is not XMP",
                    s.name
                );
            }
        }
    }
}
