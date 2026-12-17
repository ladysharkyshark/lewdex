//! Webp backend, declared but not implemented yet. The dispatcher never calls it
//! (`meta::is_implemented` is false for `.webp`). When implementing: reuse
//! `schema::WEBP`, `xmp` (XMP packet in the `XMP `) and `exif`.

use std::path::Path;

use crate::meta::stage::Stager;

use super::{
    super::{
        Format, Loaded, MetaError,
        model::{Cover, CoverEdit},
        normalize::{RawWrite, Schema},
    },
    schema,
};

pub struct Webp;

impl Format for Webp {
    fn schema(&self) -> &'static Schema {
        &schema::WEBP
    }

    fn load(&self, _path: &Path) -> Result<Loaded, MetaError> {
        unimplemented!("webp metadata")
    }

    fn cover(&self, _path: &Path) -> Result<Option<Cover>, MetaError> {
        unimplemented!("webp metadata")
    }

    fn save(
        &self,
        _src: &Path,
        _dst: &Path,
        _writes: &[RawWrite],
        _cover: &CoverEdit,
        _stage: &Stager,
    ) -> Result<(), MetaError> {
        unimplemented!("webp metadata")
    }
}
