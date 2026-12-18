//! Jpeg backend: XMP is read and written, EXIF and the JPEG comment are read-only
//! fallbacks. See the module docs of `photo` for the scheme.

use std::path::Path;

use crate::meta::stage::Stager;

use super::{
    super::{
        Format, Loaded, MetaError,
        model::{CoverEdits, Covers},
        normalize::{RawWrite, Schema},
    },
    common::{self, Kind},
    schema,
};

pub struct Jpeg;

impl Format for Jpeg {
    fn schema(&self) -> &'static Schema {
        &schema::JPEG
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError> {
        common::load(Kind::Jpeg, &schema::JPEG, path)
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
        common::save(Kind::Jpeg, &schema::JPEG, src, dst, writes, covers)
    }
}
