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
//! the content IDs or the signatures change, and For you ([`foryou`]) for
//! the home page, cached per user and kind. With `REC_DEBUG` on, admins see
//! each card's per-family scores ([`explain`]).

pub mod blend;
pub mod explain;
pub mod foryou;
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
    time::SystemTime,
};

use crate::{
    index::{FileId, FileRecord},
    library::Library,
    search::live::{follow_feed, updates},
    sections::section_of,
};

pub use blend::Weights;
pub use explain::Why;
pub use foryou::{Event, Signal, Tuning};
pub use metadata::FieldWeights;
pub use ranker::{ContentIds, ContentRanker, Corpus, Ranker};
pub use source::SignatureSource;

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
    /// For you: signal weights, fading, push-downs, discovery and the
    /// per-source cap (`REC_W_LOG` and the rest, see [`Tuning`]).
    pub tuning: Tuning,
    /// `REC_DEBUG` (`on`/`off`, default off): admins see each card's
    /// per-family scores and strongest shared feature.
    pub debug: bool,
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
        c.tuning = Tuning::from_vars(&get)?;
        if let Some(v) = get("REC_DEBUG") {
            c.debug = match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" | "" => false,
                _ => {
                    return Err(BadSetting {
                        var: "REC_DEBUG",
                        why: format!("{v:?} is not on or off"),
                    });
                }
            };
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

/// `REC_DEBUG` reasons for the cards of one page, by path.
pub type Reasons = HashMap<Arc<str>, Why>;

/// Who For you is for.
pub struct Viewer<'a> {
    /// The account, as a stable key (never shown or logged).
    pub user: &'a str,
    /// Changes whenever the user's votes or log change, so their list is
    /// rebuilt.
    pub revision: u64,
    /// Reads the user's signals; only called when the list is rebuilt.
    pub signals: &'a dyn Fn() -> Vec<Event>,
}

/// One ranked For you list.
#[derive(Debug)]
pub struct Ranked {
    /// Different for every list built, so a page cursor can tell whether
    /// the list it came from is still the one being served.
    pub token: u64,
    /// Whether this is the newest-first list rather than a personal one.
    pub newest: bool,
    pub files: Box<[Arc<str>]>,
}

/// A For you query: the user (`None`: newest), kind, and visible sections.
type ListKey = (Option<String>, crate::library::Kind, Option<Vec<String>>);

#[derive(Debug)]
struct Listed {
    versions: Versions,
    revision: u64,
    built: SystemTime,
    ranked: Arc<Ranked>,
}

/// The running app's recommender.
pub struct Recommender {
    corpus: RwLock<Corpus>,
    /// Bumped after every applied batch.
    generation: AtomicU64,
    signatures: Arc<dyn SignatureSource>,
    ids: Arc<dyn ContentIds>,
    weights: Weights,
    tuning: Tuning,
    debug: bool,
    cache: Mutex<Cache>,
    lists: Mutex<HashMap<ListKey, Listed>>,
    next_token: AtomicU64,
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
            tuning: config.tuning,
            debug: config.debug,
            cache: Mutex::default(),
            lists: Mutex::default(),
            next_token: AtomicU64::new(1),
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

    /// For you: every file of `kind` in the sections in `visible` (`None`:
    /// every section), ranked for `viewer`, or newest first for guests and
    /// for users with no signals of that kind.
    ///
    /// A personal list is kept until the library, the content IDs, the
    /// signatures or the user's signals change, or for [`foryou::TTL`]
    /// (so discovery and fading move on); a newest list until the library
    /// changes.
    pub fn for_you(
        &self,
        viewer: Option<&Viewer<'_>>,
        kind: crate::library::Kind,
        visible: Option<&[String]>,
        now: SystemTime,
    ) -> Arc<Ranked> {
        let versions = self.versions();
        let revision = viewer.map_or(0, |v| v.revision);
        let key: ListKey = (
            viewer.map(|v| v.user.to_owned()),
            kind,
            visible.map(<[String]>::to_vec),
        );
        {
            let lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(l) = lists.get(&key) {
                let fresh = now
                    .duration_since(l.built)
                    .map_or(true, |age| age < foryou::TTL);
                if l.versions == versions && l.revision == revision && (l.ranked.newest || fresh) {
                    return Arc::clone(&l.ranked);
                }
            }
        }
        let allow = |r: &str| {
            visible.is_none_or(|v| section_of(r).is_some_and(|s| v.iter().any(|x| x == s)))
        };
        let corpus = self.corpus.read().unwrap_or_else(|e| e.into_inner());
        let signatures = self.signatures.snapshot(kind);
        let inputs = foryou::Inputs {
            corpus: &corpus,
            kind,
            allow: &allow,
            signatures: signatures.as_deref(),
            ids: &*self.ids,
            weights: &self.weights,
            tuning: &self.tuning,
        };
        let personal = viewer.and_then(|v| {
            let events = (v.signals)();
            inputs.personal(&events, now, foryou::seed(v.user, now))
        });
        let newest = personal.is_none();
        let files: Box<[Arc<str>]> = personal
            .unwrap_or_else(|| inputs.newest())
            .into_iter()
            .filter_map(|f| corpus.rel(f).cloned())
            .collect();
        drop(corpus);
        let ranked = Arc::new(Ranked {
            token: self.next_token.fetch_add(1, Ordering::Relaxed),
            newest,
            files,
        });
        let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
        if lists.len() >= CACHE_CAP {
            lists.clear();
        }
        lists.insert(
            key,
            Listed {
                versions,
                revision,
                built: now,
                ranked: Arc::clone(&ranked),
            },
        );
        ranked
    }

    /// Whether `REC_DEBUG` is on. Callers show [`Why`]s to admins only.
    pub fn debug(&self) -> bool {
        self.debug
    }

    /// Why each of `picks` (More like this for `rel`) is there, by path;
    /// paths with no family in common with `rel` are left out.
    pub fn explain_like(&self, rel: &str, picks: &[Arc<str>]) -> Reasons {
        let corpus = self.corpus.read().unwrap_or_else(|e| e.into_inner());
        let Some(file) = corpus.id_of(rel) else {
            return Reasons::new();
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
        let (rels, ids): (Vec<&Arc<str>>, Vec<FileId>) = picks
            .iter()
            .filter_map(|r| Some((r, corpus.id_of(r)?)))
            .unzip();
        rels.into_iter()
            .zip(ranker.explain(file, &ids))
            .filter_map(|(r, why)| Some((Arc::clone(r), why?)))
            .collect()
    }

    /// Why each of `files` is where it is in `viewer`'s For you of `kind`,
    /// by path; empty when they get the newest list.
    pub fn explain_for_you(
        &self,
        viewer: &Viewer<'_>,
        kind: crate::library::Kind,
        files: &[Arc<str>],
        now: SystemTime,
    ) -> Reasons {
        let corpus = self.corpus.read().unwrap_or_else(|e| e.into_inner());
        let signatures = self.signatures.snapshot(kind);
        let inputs = foryou::Inputs {
            corpus: &corpus,
            kind,
            // Only ever asked about files the viewer was already shown.
            allow: &|_| true,
            signatures: signatures.as_deref(),
            ids: &*self.ids,
            weights: &self.weights,
            tuning: &self.tuning,
        };
        let (rels, ids): (Vec<&Arc<str>>, Vec<FileId>) = files
            .iter()
            .filter_map(|r| Some((r, corpus.id_of(r)?)))
            .unzip();
        let events = (viewer.signals)();
        let Some(whys) = inputs.explain(&events, now, &ids) else {
            return Reasons::new();
        };
        rels.into_iter()
            .zip(whys)
            .filter_map(|(r, why)| Some((Arc::clone(r), why?)))
            .collect()
    }
}
