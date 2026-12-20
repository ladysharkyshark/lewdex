//! The photo backend, [`Photo`], for JPEG and PNG. WebP and AVIF are not
//! implemented: they come back to [`crate::meta::format_for`] when they are.
//!
//! # Scheme
//!
//! **XMP is the canonical, and only written, scheme.** It is the one standard that
//! holds all six fields (title, several performers, a date, a tag list, a
//! description and a URL) and it lives in every photo container we care about
//! (JPEG APP1, PNG `iTXt` `XML:com.adobe.xmp`, WebP `XMP ` chunk, AVIF/HEIF item).
//! EXIF has no tag list and no URL and PNG only recently got an `eXIf` chunk, so
//! EXIF, PNG text chunks and the JPEG comment are **read-only fallbacks**.
//!
//! | field       | keys, highest read priority first (first = canonical write key)                      |
//! |-------------|--------------------------------------------------------------------------------------|
//! | title       | `dc:title`, `exif:XPTitle`, `png:Title`                                              |
//! | performers  | `dc:creator`, `exif:Artist`, `exif:XPAuthor`, `png:Author`                           |
//! | date        | `dc:date`, `photoshop:DateCreated`, `xmp:CreateDate`, `exif:DateTimeOriginal`, `png:Creation Time` |
//! | tags        | `dc:subject`, `exif:XPKeywords`                                                      |
//! | description | `dc:description`, `exif:ImageDescription`, `exif:XPComment`, `png:Description`, `png:Comment`, `jpeg:Comment` |
//! | source      | `dc:source`, `png:Source`                                                            |
//!
//! XMP shapes written: `dc:title` / `dc:description` an `rdf:Alt` with one
//! `x-default` item (other languages are replaced), `dc:creator` an `rdf:Seq`,
//! `dc:subject` an `rdf:Bag`, `dc:date` an `rdf:Seq` of one date (that is what the
//! XMP spec defines for `dc:date`), `dc:source` a plain string.
//!
//! # Writing
//!
//! `save` loads the existing XMP packet, changes only our `dc:*` properties and
//! lets `xmpkit` write a **new file** at `dst`: every other JPEG segment / PNG
//! chunk (EXIF, ICC, `tEXt`, `pHYs`, ...) and the image data are copied through
//! unchanged, and `src` is never touched. When nothing changes the file is copied
//! verbatim. A packet that cannot be parsed, or that would not fit a JPEG APP1
//! segment (extended XMP is not written by `xmpkit`), makes `save` fail rather
//! than lose data.
//!
//! # Fallbacks are read-only
//!
//! A cleared field removes the canonical `dc:*` property and the XMP-namespace
//! fallbacks (`photoshop:DateCreated`, `xmp:CreateDate`). EXIF / PNG text / JPEG
//! comment values are never deleted. If such a read-only key still holds a usable
//! value, the field could not really be cleared (it would reappear with that key as
//! its provenance), so `save` returns `MetaError::Invalid` naming the key instead
//! of letting the caller's read-back verification fail obscurely. Writing a new
//! value always works: `dc:*` outranks every fallback.
//!
//! Dates: `dc:date` holds the date as given (`YYYY`, `YYYY-MM`, `YYYY-MM-DD` or an
//! RFC 3339 date-time). When reading fallbacks, EXIF `YYYY:MM:DD HH:MM:SS` is
//! converted (with `OffsetTimeOriginal` when present); a time of day without a zone
//! cannot be a valid app date, so only its calendar date is kept.
//!
//! Values that the edit API would reject (`valid_date`, `valid_url`) are skipped
//! while reading, so an unrelated edit is never blocked by a junk `png:Source`
//! (such as `Digital Camera`) or a free-form PNG `Creation Time`.
//!
//! Photos have no cover art (`supports_cover` is false).

use std::path::Path;

use super::{
    Format, Loaded, MetaError,
    model::{CoverEdits, Covers},
    normalize::{RawWrite, Schema},
    stage::Stager,
};

mod common;
mod exif;
mod jpegscan;
pub(crate) mod pngscan;
mod schema;
mod xmp;

/// One photo container: XMP is read and written, EXIF, PNG text chunks and
/// the JPEG comment are read-only fallbacks (see the module docs).
pub struct Photo {
    kind: common::Kind,
    schema: &'static Schema,
}

pub static JPEG: Photo = Photo {
    kind: common::Kind::Jpeg,
    schema: &schema::JPEG,
};

pub static PNG: Photo = Photo {
    kind: common::Kind::Png,
    schema: &schema::PNG,
};

impl Format for Photo {
    fn schema(&self) -> &'static Schema {
        self.schema
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError> {
        common::load(self.kind, self.schema, path)
    }

    fn covers(&self, _path: &Path) -> Result<Covers, MetaError> {
        Ok(Covers::default())
    }

    fn save(
        &self,
        src: &Path,
        dst: &Path,
        writes: &[RawWrite],
        covers: &CoverEdits,
        stage: &Stager,
    ) -> Result<(), MetaError> {
        // These files are rewritten whole (small, and the XMP segment shifts the rest).
        stage.ensure_space_like(src, dst)?;
        common::save(self.kind, self.schema, src, dst, writes, covers)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;
