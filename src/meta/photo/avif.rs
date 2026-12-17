//! Avif backend, declared but not implemented yet. The dispatcher never calls it
//! (`meta::is_implemented` is false for `.avif`). When implementing: reuse
//! `schema::AVIF`, `xmp` (XMP packet in the `XMP item`) and `exif`.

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

pub struct Avif;

impl Format for Avif {
    fn schema(&self) -> &'static Schema {
        &schema::AVIF
    }

    fn load(&self, _path: &Path) -> Result<Loaded, MetaError> {
        unimplemented!("avif metadata")
    }

    fn cover(&self, _path: &Path) -> Result<Option<Cover>, MetaError> {
        unimplemented!("avif metadata")
    }

    fn save(
        &self,
        _src: &Path,
        _dst: &Path,
        _writes: &[RawWrite],
        _cover: &CoverEdit,
        _stage: &Stager,
    ) -> Result<(), MetaError> {
        unimplemented!("avif metadata")
    }
}
