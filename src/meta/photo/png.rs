//! Png backend: XMP is read and written, EXIF, PNG text chunks are read-only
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

pub struct Png;

impl Format for Png {
    fn schema(&self) -> &'static Schema {
        &schema::PNG
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError> {
        common::load(Kind::Png, &schema::PNG, path)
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
        common::save(Kind::Png, &schema::PNG, src, dst, writes, covers)
    }
}
