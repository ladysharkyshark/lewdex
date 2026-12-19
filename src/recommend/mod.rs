//! Content-based recommendations (#65, plan: "Pornvault recommendations
//! plan").
//!
//! Every pair of files gets one score, blended from each similarity family
//! both have ([`blend`]): metadata ([`metadata`], TF-IDF over tags,
//! performers, studios, collections and title/description words) and
//! mediasig's visual, container and audio families, read from a
//! [`SignatureSource`] (the features store, #67). Families a file lacks are
//! skipped and the others fill their share. Nothing here is collaborative:
//! only what the files themselves say is compared.
//!
//! [`Recommender`] follows the catalogue like search does and answers
//! "More like this" for the item page, cached per file until the library,
//! the content IDs or the signatures change.

pub mod blend;
pub mod metadata;
pub mod ranker;
pub mod source;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    index::{FileId, FileRecord},
    library::Library,
    search::live::{follow_feed, updates},
    sections::section_of,
};

pub use blend::Weights;
pub use metadata::FieldWeights;
pub use ranker::{ContentIds, ContentRanker, Corpus, Ranker};
pub use source::{NoSignatures, SignatureSource};

/// Cards in "More like this".
pub const MORE_LIKE_THIS: usize = 24;

/// Cached answers kept before the cache starts over.
const CACHE_CAP: usize = 4096;

/// The recommender's settings, from environment variables. A value that is
/// set but can't be read stops startup with an error naming the variable.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Config {
    /// `REC_FAMILY_WEIGHTS`: metadata, visual, audio.
    pub families: Weights,
    /// `REC_FIELD_WEIGHTS`: tags, performers, studios, collections, title
    /// words, description words.
    pub fields: FieldWeights,
}

/// A recommender setting that is set but unusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadSetting {
    pub var: &'static str,
    pub why: String,
}

impl fmt::Display for BadSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.var, self.why)
    }
}

impl std::error::Error for BadSetting {}

impl Config {
    pub fn from_env() -> Result<Config, BadSetting> {
        Config::from_vars(|var| std::env::var(var).ok())
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Config, BadSetting> {
        let mut c = Config::default();
        if let Some(v) = get("REC_FAMILY_WEIGHTS") {
            c.families = Weights::parse(&v).map_err(|why| BadSetting {
                var: "REC_FAMILY_WEIGHTS",
                why,
            })?;
        }
        if let Some(v) = get("REC_FIELD_WEIGHTS") {
            c.fields = FieldWeights::parse(&v).map_err(|why| BadSetting {
                var: "REC_FIELD_WEIGHTS",
                why,
            })?;
        }
        Ok(c)
    }
}

/// What a cached answer was computed from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Versions {
    corpus: u64,
    signatures: u64,
    ids: u64,
}

/// A query: the file, and the sections the viewer may see (`None`: all).
type CacheKey = (FileId, Option<Vec<String>>);

#[derive(Debug, Default)]
struct Cache {
    versions: Option<Versions>,
    answers: HashMap<CacheKey, Arc<[Arc<str>]>>,
}

/// The running app's recommender.
pub struct Recommender {
    corpus: RwLock<Corpus>,
    /// Bumped after every applied batch.
    generation: AtomicU64,
    signatures: Arc<dyn SignatureSource>,
    ids: Arc<dyn ContentIds>,
    weights: Weights,
    cache: Mutex<Cache>,
}

impl fmt::Debug for Recommender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recommender")
            .field("generation", &self.generation)
            .field("weights", &self.weights)
            .finish_non_exhaustive()
    }
}

impl Recommender {
    pub fn new(
        config: Config,
        signatures: Arc<dyn SignatureSource>,
        ids: Arc<dyn ContentIds>,
    ) -> Self {
        Self {
            corpus: RwLock::new(Corpus::new(config.fields)),
            generation: AtomicU64::new(0),
            signatures,
            ids,
            weights: config.families,
            cache: Mutex::default(),
        }
    }

    /// Applies catalogue records (`None`: removed).
    pub fn apply(&self, updates: Vec<(FileId, Option<FileRecord>)>) {
        if updates.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        let changed = updates.len();
        let mut corpus = self.corpus.write().unwrap_or_else(|e| e.into_inner());
        corpus.apply(updates);
        let files = corpus.vectors.len();
        drop(corpus);
        self.generation.fetch_add(1, Ordering::Release);
        tracing::debug!(
            changed,
            files,
            elapsed_ms = started.elapsed().as_millis(),
            "recommender updated"
        );
    }

    /// Keeps the recommender in step with the catalogue: loads every file
    /// it has now (before returning, so the first page already has
    /// recommendations), then follows its change feed on a thread of its own.
    pub fn follow(self: &Arc<Self>, lib: &Arc<Library>) -> std::io::Result<()> {
        let (feed, records) = lib.index().subscribe_with(|t| {
            t.iter()
                .map(|(id, r)| (id, Some(r.clone())))
                .collect::<Vec<_>>()
        });
        self.apply(records);
        let (rec, lib) = (Arc::clone(self), Arc::downgrade(lib));
        std::thread::Builder::new()
            .name("recommender".into())
            .spawn(move || {
                follow_feed(
                    feed,
                    |batches| {
                        let lib = lib.upgrade()?;
                        Some(lib.index().with_files(|t| updates(t, batches)))
                    },
                    |u| rec.apply(u),
                );
            })?;
        Ok(())
    }

    fn versions(&self) -> Versions {
        Versions {
            corpus: self.generation.load(Ordering::Acquire),
            signatures: self.signatures.generation(),
            ids: self.ids.generation(),
        }
    }

    /// "More like this" for the file at `rel`: up to [`MORE_LIKE_THIS`]
    /// paths, best first, from the sections in `visible` (`None`: every
    /// section). Empty for a file the recommender doesn't know yet.
    pub fn more_like_this(&self, rel: &str, visible: Option<&[String]>) -> Arc<[Arc<str>]> {
        let versions = self.versions();
        let corpus = self.corpus.read().unwrap_or_else(|e| e.into_inner());
        let Some(file) = corpus.id_of(rel) else {
            return Arc::from([]);
        };
        let key: CacheKey = (file, visible.map(<[String]>::to_vec));
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.versions != Some(versions) {
                cache.versions = Some(versions);
                cache.answers.clear();
            }
            if let Some(hit) = cache.answers.get(&key) {
                return Arc::clone(hit);
            }
        }
        let allow = |r: &str| {
            visible.is_none_or(|v| section_of(r).is_some_and(|s| v.iter().any(|x| x == s)))
        };
        let signatures = corpus
            .vectors
            .kind(file)
            .and_then(|k| self.signatures.snapshot(k));
        let ranker = ContentRanker {
            corpus: &corpus,
            signatures: signatures.as_deref(),
            ids: &*self.ids,
            weights: &self.weights,
        };
        let answer: Arc<[Arc<str>]> = ranker
            .more_like_this(file, &allow, MORE_LIKE_THIS)
            .into_iter()
            .filter_map(|(id, _)| corpus.rel(id).cloned())
            .collect();
        drop(corpus);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.versions == Some(versions) {
            if cache.answers.len() >= CACHE_CAP {
                cache.answers.clear();
            }
            cache.answers.insert(key, Arc::clone(&answer));
        }
        answer
    }
}
