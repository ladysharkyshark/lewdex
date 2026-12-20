//! For you (#66): each user's own ranking of every video, and of every
//! photo, built from their likes, dislikes, orgasm log and watch history.
//!
//! A user's taste is a profile per kind (plan: "Pornvault recommendations
//! plan"): the files they signalled, each weighted by what the signal was
//! (log +3, like +1, watched to the end +0.5, dislike −1.5) and faded by its age (120-day
//! half-life). Every visible file of that kind is then scored against the
//! profile with the same family blend as More like this, and:
//!
//! 1. files the user disliked are dropped;
//! 2. files they liked, watched, or logged in the last 14 days, are pushed
//!    down (×0.5);
//! 3. about a fifth of the slots go to discovery: recent additions the user
//!    hasn't voted on or logged, that score above the median, in an order
//!    seeded per user per day (none they watched);
//! 4. no page holds more than 3 files of one performer or one top-level
//!    studio.
//!
//! Users with no signals of a kind, and guests, get that kind's newest
//! additions instead. A profile is built in memory for one ranking and
//! dropped; nothing here stores, logs or prints a signal.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    time::{Duration, SystemTime},
};

use crate::{
    index::FileId,
    library::Kind,
    mediaid::MediaId,
    settings::{BadSetting, Vars},
};

use super::{
    blend::{Scores, Weights},
    explain::Why,
    metadata::MetaProfile,
    ranker::Corpus,
    source::SignatureSet,
};

/// Cards per For you page: each home section shows one page, and the
/// per-source cap counts within each.
pub const PAGE: usize = 24;

/// How long a user's ranked list is kept when nothing it depends on
/// changes.
pub const TTL: Duration = Duration::from_secs(10 * 60);

/// Discovery draws from this share of a kind's files, newest first.
const NEWEST_SHARE: f32 = 0.25;

/// What a user did with a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// An orgasm-log entry.
    Log,
    Like,
    Dislike,
    /// Played to the end (watch history, #52). How far into a video the
    /// user is doesn't count.
    Watched,
}

/// One signal: which content, what, and when.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub id: MediaId,
    pub signal: Signal,
    pub at: SystemTime,
}

impl fmt::Debug for Event {
    // Private to the user: nothing should print one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Event(..)")
    }
}

/// The For you settings, from environment variables.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tuning {
    /// `REC_W_LOG`: weight of each orgasm-log entry.
    pub log: f32,
    /// `REC_W_LIKE`.
    pub like: f32,
    /// `REC_W_DISLIKE` (negative: it points the profile away).
    pub dislike: f32,
    /// `REC_W_WATCHED`: weight of a video watched to the end.
    pub watched: f32,
    /// `REC_HALF_LIFE_DAYS`: a signal this old counts half.
    pub half_life_days: f32,
    /// `REC_RECENT_DAYS`: files logged this recently are pushed down.
    pub recent_days: f32,
    /// `REC_RECENT_FACTOR`: what their score is multiplied by.
    pub recent_factor: f32,
    /// `REC_LIKED_FACTOR`: what a liked file's score is multiplied by.
    pub liked_factor: f32,
    /// `REC_WATCHED_FACTOR`: what a watched video's score is multiplied by.
    pub watched_factor: f32,
    /// `REC_EXPLORE`: share of slots used for discovery, 0 to 1.
    pub explore: f32,
    /// `REC_MAX_PER_SOURCE`: cards per performer or top-level studio on
    /// one page.
    pub max_per_source: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            log: 3.0,
            like: 1.0,
            dislike: -1.5,
            watched: 0.5,
            half_life_days: 120.0,
            recent_days: 14.0,
            recent_factor: 0.5,
            liked_factor: 0.5,
            watched_factor: 0.5,
            explore: 0.2,
            max_per_source: 3,
        }
    }
}

impl Tuning {
    pub fn from_vars(vars: &Vars<'_>) -> Result<Tuning, BadSetting> {
        let d = Tuning::default();
        let num = |var: &'static str, default: f32, ok: fn(f32) -> bool, need: &'static str| {
            vars.get(var, default, |v| match v.parse::<f32>() {
                Ok(n) if n.is_finite() && ok(n) => Ok(n),
                _ => Err(format!("expected {need}")),
            })
        };
        let any = |_: f32| true;
        let fraction = |n: f32| (0.0..=1.0).contains(&n);
        Ok(Tuning {
            log: num("REC_W_LOG", d.log, any, "a number")?,
            like: num("REC_W_LIKE", d.like, any, "a number")?,
            dislike: num("REC_W_DISLIKE", d.dislike, any, "a number")?,
            watched: num("REC_W_WATCHED", d.watched, any, "a number")?,
            half_life_days: num(
                "REC_HALF_LIFE_DAYS",
                d.half_life_days,
                |n| n > 0.0,
                "a number above 0",
            )?,
            recent_days: num(
                "REC_RECENT_DAYS",
                d.recent_days,
                |n| n >= 0.0,
                "a number of at least 0",
            )?,
            recent_factor: num(
                "REC_RECENT_FACTOR",
                d.recent_factor,
                fraction,
                "a number from 0 to 1",
            )?,
            liked_factor: num(
                "REC_LIKED_FACTOR",
                d.liked_factor,
                fraction,
                "a number from 0 to 1",
            )?,
            watched_factor: num(
                "REC_WATCHED_FACTOR",
                d.watched_factor,
                fraction,
                "a number from 0 to 1",
            )?,
            explore: num("REC_EXPLORE", d.explore, fraction, "a number from 0 to 1")?,
            max_per_source: vars.count("REC_MAX_PER_SOURCE", d.max_per_source)?,
        })
    }

    fn weight(&self, s: Signal) -> f32 {
        match s {
            Signal::Log => self.log,
            Signal::Like => self.like,
            Signal::Dislike => self.dislike,
            Signal::Watched => self.watched,
        }
    }

    /// `2^(−age / half-life)`; a signal from the future counts in full.
    fn fade(&self, at: SystemTime, now: SystemTime) -> f32 {
        let days = now
            .duration_since(at)
            .map_or(0.0, |d| d.as_secs_f32() / 86_400.0);
        (-days / self.half_life_days).exp2()
    }
}

/// Everything a ranking reads.
pub struct Inputs<'a> {
    pub corpus: &'a Corpus,
    pub kind: Kind,
    pub allow: &'a dyn Fn(&str) -> bool,
    /// This kind's signatures, if the store has any.
    pub signatures: Option<&'a SignatureSet>,
    pub weights: &'a Weights,
    pub tuning: &'a Tuning,
}

/// One user's taste for one kind, built in memory for one ranking.
struct Model {
    tastes: HashMap<MediaId, Taste>,
    profile: MetaProfile,
    /// Metadata cosines with the profile, for files sharing a feature.
    meta: HashMap<FileId, f32>,
    /// Every row's mediasig scores against the signature profile.
    sigs: Option<Vec<mediasig::Scores>>,
}

/// A candidate's place in one ranking.
struct Scored {
    score: f32,
    families: Scores,
    factor: f32,
    taste: Taste,
}

/// What one user did with one piece of content, summed over their signals.
#[derive(Clone, Copy, Debug, Default)]
struct Taste {
    /// Σ weight × fade.
    weight: f32,
    liked: bool,
    disliked: bool,
    /// Logged at least once inside the recent window.
    recent: bool,
    logged: bool,
    watched: bool,
}

impl Inputs<'_> {
    /// Every visible file of the kind, in no particular order.
    fn candidates(&self) -> Vec<FileId> {
        let v = &self.corpus.vectors;
        v.files_of(self.kind)
            .filter(|&f| self.corpus.rel(f).is_some_and(|r| (self.allow)(r)))
            .collect()
    }

    /// Newest first; ties by path so the order never flickers.
    fn sort_newest(&self, files: &mut [FileId]) {
        files.sort_by(|&a, &b| {
            self.corpus
                .added(b)
                .cmp(&self.corpus.added(a))
                .then_with(|| self.corpus.rel(a).cmp(&self.corpus.rel(b)))
        });
    }

    /// The kind's visible files, newest first: what guests and users with
    /// no signals see.
    pub fn newest(&self) -> Vec<FileId> {
        let mut out = self.candidates();
        self.sort_newest(&mut out);
        out
    }

    /// The user's taste for this kind, or `None` if none of their signals
    /// is about a file of this kind.
    fn model(&self, events: &[Event], now: SystemTime) -> Option<Model> {
        let tastes = self.tastes(events, now);
        // A signalled file of this kind (the first by path), for each
        // content ID that has one.
        let mut by_content: HashMap<MediaId, FileId> = HashMap::new();
        for f in self.corpus.vectors.files_of(self.kind) {
            let Some(id) = self.corpus.content(f).filter(|id| tastes.contains_key(id)) else {
                continue;
            };
            by_content
                .entry(id)
                .and_modify(|g| {
                    if self.corpus.rel(f) < self.corpus.rel(*g) {
                        *g = f;
                    }
                })
                .or_insert(f);
        }
        let signalled: Vec<(FileId, MediaId, Taste)> = tastes
            .iter()
            .filter_map(|(&id, &taste)| Some((*by_content.get(&id)?, id, taste)))
            .collect();
        if signalled.iter().all(|(_, _, t)| t.weight == 0.0) {
            return None;
        }

        let profile = self
            .corpus
            .vectors
            .profile(signalled.iter().map(|&(f, _, t)| (f, t.weight)));
        let meta = self.corpus.vectors.profile_scores(&profile);
        let sigs: Option<Vec<mediasig::Scores>> = self.signatures.and_then(|set| {
            let rows: Vec<_> = signalled
                .iter()
                .filter_map(|(_, id, t)| {
                    let row = *set.row_of.get(id)?;
                    Some((set.index.signatures().get(row as usize)?, t.weight))
                })
                .collect();
            if rows.is_empty() {
                return None;
            }
            let q = set.index.profile(rows);
            Some(set.index.scores(&q).collect())
        });
        Some(Model {
            tastes,
            profile,
            meta,
            sigs,
        })
    }

    /// One candidate against the user's taste, or `None` if they disliked
    /// it.
    fn score(&self, m: &Model, c: FileId) -> Option<Scored> {
        let id = self.corpus.content(c);
        let taste = id
            .and_then(|id| m.tastes.get(&id))
            .copied()
            .unwrap_or_default();
        if taste.disliked {
            return None;
        }
        let metadata = (!m.profile.is_empty() && self.corpus.vectors.has_vector(c))
            .then(|| m.meta.get(&c).copied().unwrap_or(0.0));
        let signatures = m
            .sigs
            .as_ref()
            .zip(self.signatures)
            .and_then(|(scores, set)| scores.get(*set.row_of.get(&id?)? as usize).copied())
            .unwrap_or_default();
        let families = Scores {
            metadata,
            signatures,
        };
        let mut score = families.blend(self.weights).unwrap_or(0.0);
        let mut factor = 1.0f32;
        if taste.liked {
            factor = factor.min(self.tuning.liked_factor);
        }
        if taste.recent {
            factor = factor.min(self.tuning.recent_factor);
        }
        if taste.watched {
            factor = factor.min(self.tuning.watched_factor);
        }
        // Pushing down a negative score would lift it.
        if score > 0.0 {
            score *= factor;
        } else {
            factor = 1.0;
        }
        Some(Scored {
            score,
            families,
            factor,
            taste,
        })
    }

    /// The user's ranking of the kind's visible files, or `None` if none of
    /// their signals is about a file of this kind (show [`Self::newest`]).
    /// `seed` orders discovery; pass the same one all day.
    pub fn personal(&self, events: &[Event], now: SystemTime, seed: u64) -> Option<Vec<FileId>> {
        let model = self.model(events, now)?;
        let mut scored: Vec<(FileId, f32, Taste)> = self
            .candidates()
            .into_iter()
            .filter_map(|c| {
                let s = self.score(&model, c)?;
                Some((c, s.score, s.taste))
            })
            .collect();

        let pool = self.discovery(&scored, seed);
        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| self.corpus.added(b.0).cmp(&self.corpus.added(a.0)))
                .then_with(|| self.corpus.rel(a.0).cmp(&self.corpus.rel(b.0)))
        });
        let ranked: Vec<FileId> = scored.into_iter().map(|(f, _, _)| f).collect();
        let merged = interleave(&ranked, &pool, self.tuning.explore);
        Some(cap_per_source(
            &merged,
            |f| self.corpus.sources(f),
            self.tuning.max_per_source,
            PAGE,
        ))
    }

    /// Why each of `files` scores what it does for the user (`REC_DEBUG`),
    /// or `None` if they have no signals of this kind.
    pub fn explain(
        &self,
        events: &[Event],
        now: SystemTime,
        files: &[FileId],
    ) -> Option<Vec<Option<Why>>> {
        let model = self.model(events, now)?;
        Some(
            files
                .iter()
                .map(|&c| {
                    let s = self.score(&model, c)?;
                    let shared = self.corpus.vectors.strongest_in_profile(&model.profile, c);
                    Some(Why::new(
                        s.score,
                        s.families,
                        s.factor,
                        shared,
                        self.weights,
                    ))
                })
                .collect(),
        )
    }

    /// Signals summed per content ID.
    fn tastes(&self, events: &[Event], now: SystemTime) -> HashMap<MediaId, Taste> {
        let recent = Duration::from_secs_f32(self.tuning.recent_days * 86_400.0);
        let mut out: HashMap<MediaId, Taste> = HashMap::new();
        for e in events {
            let t = out.entry(e.id).or_default();
            t.weight += self.tuning.weight(e.signal) * self.tuning.fade(e.at, now);
            match e.signal {
                Signal::Like => t.liked = true,
                Signal::Dislike => t.disliked = true,
                Signal::Watched => t.watched = true,
                Signal::Log => {
                    t.logged = true;
                    if now.duration_since(e.at).map_or(true, |age| age <= recent) {
                        t.recent = true;
                    }
                }
            }
        }
        out
    }

    /// Discovery picks, in the order they fill their slots: among the
    /// newest quarter of the candidates, those the user never voted on,
    /// logged or watched that score above the median, shuffled by `seed`.
    fn discovery(&self, scored: &[(FileId, f32, Taste)], seed: u64) -> Vec<FileId> {
        if scored.is_empty() {
            return Vec::new();
        }
        let mut scores: Vec<f32> = scored.iter().map(|s| s.1).collect();
        scores.sort_by(f32::total_cmp);
        let median = scores[scores.len() / 2];
        let mut newest: Vec<FileId> = scored.iter().map(|s| s.0).collect();
        self.sort_newest(&mut newest);
        let keep = ((newest.len() as f32 * NEWEST_SHARE).ceil() as usize).max(1);
        let newest: HashSet<FileId> = newest.into_iter().take(keep).collect();
        let mut pool: Vec<FileId> = scored
            .iter()
            .filter(|(f, s, t)| {
                newest.contains(f)
                    && *s > median
                    && !t.liked
                    && !t.disliked
                    && !t.logged
                    && !t.watched
            })
            .map(|s| s.0)
            .collect();
        // Shuffle a fixed order, so the seed alone decides the result.
        pool.sort_by(|&a, &b| self.corpus.rel(a).cmp(&self.corpus.rel(b)));
        shuffle(&mut pool, seed);
        pool
    }
}

/// The discovery seed for `user` on the UTC day of `now`.
pub fn seed(user: &str, now: SystemTime) -> u64 {
    let day = crate::clock::unix_secs(now) / 86_400;
    let mut bytes = Vec::with_capacity(user.len() + 8);
    bytes.extend_from_slice(user.as_bytes());
    bytes.extend_from_slice(&day.to_le_bytes());
    xxhash_rust::xxh3::xxh3_64(&bytes)
}

/// SplitMix64: a tiny, well-mixed generator; plenty for a shuffle.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Fisher–Yates.
fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = seed;
    for i in (1..items.len()).rev() {
        let j = (next(&mut state) % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}

/// Whether slot `i` (from 0) is a discovery slot when a share `explore` of
/// slots are: evenly spread, so 0.2 makes every fifth slot one.
pub fn is_discovery_slot(i: usize, explore: f32) -> bool {
    let at = |n: usize| (n as f64 * f64::from(explore)).floor();
    at(i + 1) > at(i)
}

/// `ranked` with `pool` dealt into the discovery slots. Each file appears
/// once: a pick already placed is skipped, and once the pool runs out the
/// ranking fills every slot.
fn interleave(ranked: &[FileId], pool: &[FileId], explore: f32) -> Vec<FileId> {
    let mut used: HashSet<FileId> = HashSet::with_capacity(ranked.len());
    let mut out = Vec::with_capacity(ranked.len());
    let (mut r, mut p) = (ranked.iter(), pool.iter());
    while out.len() < ranked.len() {
        let from_pool = if is_discovery_slot(out.len(), explore) {
            p.by_ref().find(|f| !used.contains(*f))
        } else {
            None
        };
        let pick = from_pool.or_else(|| r.by_ref().find(|f| !used.contains(*f)));
        let Some(&f) = pick else { break };
        used.insert(f);
        out.push(f);
    }
    out
}

/// Reorders `files` so no page of `page` holds more than `cap` files
/// sharing a source. A file that would break the cap waits for the next
/// page, where it goes first; when nothing else is left, files are placed
/// anyway, so every file still appears exactly once.
pub fn cap_per_source<'s>(
    files: &[FileId],
    sources: impl Fn(FileId) -> &'s [Box<str>],
    cap: usize,
    page: usize,
) -> Vec<FileId> {
    let mut out = Vec::with_capacity(files.len());
    let mut waiting: Vec<FileId> = Vec::new();
    let mut rest = files.iter().copied();
    while out.len() < files.len() {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut placed = 0;
        let fits = |f: FileId, counts: &HashMap<&str, usize>| {
            sources(f)
                .iter()
                .all(|s| counts.get(&**s).copied().unwrap_or(0) < cap)
        };
        let place = |f: FileId, counts: &mut HashMap<&'s str, usize>, out: &mut Vec<FileId>| {
            for s in sources(f) {
                *counts.entry(&**s).or_default() += 1;
            }
            out.push(f);
        };
        let mut still_waiting = Vec::new();
        for f in std::mem::take(&mut waiting) {
            if placed < page && fits(f, &counts) {
                place(f, &mut counts, &mut out);
                placed += 1;
            } else {
                still_waiting.push(f);
            }
        }
        waiting = still_waiting;
        while placed < page {
            let Some(f) = rest.next() else { break };
            if fits(f, &counts) {
                place(f, &mut counts, &mut out);
                placed += 1;
            } else {
                waiting.push(f);
            }
        }
        if placed < page {
            // Nothing else left: the cap can't be kept, place what waits.
            let n = (page - placed).min(waiting.len());
            out.extend(waiting.drain(..n));
        }
    }
    out
}
