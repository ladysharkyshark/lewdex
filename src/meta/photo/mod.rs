//! Photo backends. JPEG and PNG are implemented; WebP and AVIF are declared stubs.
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

pub mod avif;
pub mod jpeg;
pub mod png;
pub mod webp;

mod common;
mod exif;
mod jpegscan;
mod pngscan;
mod schema;
mod xmp;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;
