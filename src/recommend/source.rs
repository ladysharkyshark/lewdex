use std::{collections::HashMap, sync::Arc};

use crate::{library::Kind, mediaid::MediaId};

/// mediasig signatures of one kind, as they stand now.
#[derive(Debug, Clone)]
pub struct SignatureSet {
    pub index: mediasig::Index,
    pub row_of: HashMap<MediaId, u32>,
}

/// Where the recommender reads visual/container/audio signatures from.
pub trait SignatureSource: Send + Sync {
    /// None before the store has any signatures of this kind.
    fn snapshot(&self, kind: Kind) -> Option<Arc<SignatureSet>>;
    /// Bumped whenever any snapshot changes.
    fn generation(&self) -> u64;
}
