//! Video container backends. Only MP4 and Matroska are supported; the byte-level
//! work lives in the `tagpatch` crate.
pub mod info;
pub mod mkv;
pub mod mp4;
