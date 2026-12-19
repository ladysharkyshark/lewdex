//! Audio descriptors: framing, spectrum, onsets and the [`AudioExtractor`].

use std::f32::consts::TAU;
use std::fmt;
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};

use crate::layout::{AUDIO_LEN, AUDIO_RANGES};
use crate::mel::{BANDS, MFCCS, MelBank};
use crate::quant::quantise;
use crate::spectral::{self, FLOOR_DBFS, SILENCE_DBFS};
use crate::stats::RunningSet;

/// The sample rate the audio must have, in Hz (mono).
pub const SAMPLE_RATE: u32 = 16_000;
/// Samples per analysis window (32 ms).
pub(crate) const WINDOW: usize = 512;
/// Samples between the starts of consecutive windows (16 ms).
pub(crate) const HOP: usize = 256;
/// Bins in a window's spectrum.
pub(crate) const BINS: usize = WINDOW / 2 + 1;
/// Hz per spectrum bin.
#[expect(clippy::cast_precision_loss, reason = "exact small integers")]
pub(crate) const BIN_HZ: f32 = SAMPLE_RATE as f32 / WINDOW as f32;
/// The highest frequency represented, in Hz.
#[expect(clippy::cast_precision_loss, reason = "exact small integers")]
pub(crate) const NYQUIST: f32 = SAMPLE_RATE as f32 / 2.0;
/// Values measured per non-silent window: c1 to c13, centroid, rolloff,
/// flatness, zero-crossing rate and level.
pub(crate) const PER_WINDOW: usize = MFCCS + 5;

/// The periodic Hann window of 512 samples.
#[must_use]
pub fn hann() -> [f32; WINDOW] {
    #[expect(clippy::cast_precision_loss, reason = "n < 512")]
    std::array::from_fn(|n| 0.5 * (1.0 - (TAU * n as f32 / WINDOW as f32).cos()))
}

/// Cuts a stream of samples into half-overlapping windows of 512.
#[derive(Clone)]
pub(crate) struct Framer {
    buf: [f32; WINDOW],
    filled: usize,
}

impl fmt::Debug for Framer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Framer")
            .field("filled", &self.filled)
            .finish_non_exhaustive()
    }
}

impl Framer {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0.0; WINDOW],
            filled: 0,
        }
    }

    /// Adds samples; calls `on_window` for every complete window. A sample
    /// that is not finite counts as 0.
    pub(crate) fn push(&mut self, mut chunk: &[f32], mut on_window: impl FnMut(&[f32; WINDOW])) {
        while !chunk.is_empty() {
            let free = self.buf.get_mut(self.filled..).unwrap_or_default();
            let take = free.len().min(chunk.len());
            let (now, rest) = chunk.split_at(take);
            for (dst, &x) in free.iter_mut().zip(now) {
                *dst = if x.is_finite() { x } else { 0.0 };
            }
            chunk = rest;
            self.filled = self.filled.saturating_add(take);
            if self.filled == WINDOW {
                on_window(&self.buf);
                self.buf.copy_within(HOP.., 0);
                self.filled = WINDOW - HOP;
            }
        }
    }
}

/// A 512-point real FFT with its buffers, planned once.
pub struct Spectrum {
    fft: Arc<dyn RealToComplex<f32>>,
    input: Vec<f32>,
    output: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
}

impl fmt::Debug for Spectrum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spectrum").finish_non_exhaustive()
    }
}

impl Clone for Spectrum {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl Default for Spectrum {
    fn default() -> Self {
        Self::new()
    }
}

impl Spectrum {
    /// Plans the FFT and makes its buffers.
    #[must_use]
    pub fn new() -> Self {
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(WINDOW);
        let input = fft.make_input_vec();
        let output = fft.make_output_vec();
        let scratch = fft.make_scratch_vec();
        Self {
            fft,
            input,
            output,
            scratch,
        }
    }

    /// Windows `samples` with `window` and transforms them; leaves the
    /// complex spectrum in `self.output`.
    fn transform(&mut self, samples: &[f32; WINDOW], window: &[f32; WINDOW]) {
        for ((dst, x), w) in self.input.iter_mut().zip(samples).zip(window) {
            *dst = x * w;
        }
        // Only fails on wrong buffer lengths, which `new` rules out.
        if self
            .fft
            .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
            .is_err()
        {
            self.output.fill(Complex::new(0.0, 0.0));
        }
    }

    /// The power spectrum of `samples` under `window`.
    pub fn power(
        &mut self,
        samples: &[f32; WINDOW],
        window: &[f32; WINDOW],
        power: &mut [f32; BINS],
    ) {
        self.transform(samples, window);
        for (p, c) in power.iter_mut().zip(&self.output) {
            *p = c.norm_sqr();
        }
    }

    /// The power and magnitude spectra of `samples` under `window`.
    pub fn power_and_magnitude(
        &mut self,
        samples: &[f32; WINDOW],
        window: &[f32; WINDOW],
        power: &mut [f32; BINS],
        mags: &mut [f32; BINS],
    ) {
        self.transform(samples, window);
        for ((p, m), c) in power.iter_mut().zip(mags.iter_mut()).zip(&self.output) {
            *p = c.norm_sqr();
            *m = p.sqrt();
        }
    }
}

/// Flux values the onset threshold averages over (about 256 ms).
const RECENT: usize = 16;
/// Added to the onset threshold so that near-silence never triggers.
const ONSET_FLOOR: f32 = 0.1;

/// Spectral-flux onset detection.
#[derive(Clone)]
pub struct Onsets {
    prev: [f32; BINS],
    recent: [f32; RECENT],
    recent_len: usize,
    recent_pos: usize,
    /// F(t-1) and F(t-2).
    f1: f32,
    f2: f32,
    seen: u64,
}

impl fmt::Debug for Onsets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Onsets")
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl Default for Onsets {
    fn default() -> Self {
        Self::new()
    }
}

impl Onsets {
    /// No windows seen.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prev: [0.0; BINS],
            recent: [0.0; RECENT],
            recent_len: 0,
            recent_pos: 0,
            f1: 0.0,
            f2: 0.0,
            seen: 0,
        }
    }

    /// Takes the next window's magnitudes (`None` for a silent window, as if
    /// all zero). Returns true when the window before it was an onset.
    pub fn push(&mut self, mags: Option<&[f32; BINS]>) -> bool {
        let flux = match mags {
            Some(mags) => {
                let mut rise = [0.0f32; BINS];
                for ((r, m), p) in rise.iter_mut().zip(mags).zip(&self.prev) {
                    *r = (m - p).max(0.0);
                }
                self.prev = *mags;
                crate::lanes::sum(&rise)
            }
            None => {
                self.prev = [0.0; BINS];
                0.0
            }
        };
        let onset = self.seen > 0 && {
            let mean = if self.recent_len == 0 {
                0.0
            } else {
                let sum: f32 = self.recent.iter().take(self.recent_len).sum();
                #[expect(clippy::cast_precision_loss, reason = "at most 16")]
                let len = self.recent_len as f32;
                sum / len
            };
            self.f1 > 1.5 * mean + ONSET_FLOOR && self.f1 >= self.f2 && self.f1 > flux
        };
        if self.seen > 0 {
            if let Some(slot) = self.recent.get_mut(self.recent_pos) {
                *slot = self.f1;
            }
            self.recent_pos = self.recent_pos.wrapping_add(1) % RECENT;
            self.recent_len = self.recent_len.saturating_add(1).min(RECENT);
        }
        self.f2 = self.f1;
        self.f1 = flux;
        self.seen = self.seen.saturating_add(1);
        onset
    }
}

/// Everything that happens to one window; kept apart from the [`Framer`] so
/// the framer's buffer can be borrowed while this is mutated.
#[derive(Debug, Clone)]
struct Analyser {
    hann: [f32; WINDOW],
    spectrum: Spectrum,
    mel: MelBank,
    onsets: Onsets,
    power: [f32; BINS],
    mags: [f32; BINS],
    stats: RunningSet<PER_WINDOW>,
    windows: u64,
    silent: u64,
    onset_count: u64,
}

impl Analyser {
    fn new() -> Self {
        Self {
            hann: hann(),
            spectrum: Spectrum::new(),
            mel: MelBank::new(),
            onsets: Onsets::new(),
            power: [0.0; BINS],
            mags: [0.0; BINS],
            stats: RunningSet::new(),
            windows: 0,
            silent: 0,
            onset_count: 0,
        }
    }

    fn reset(&mut self) {
        self.onsets = Onsets::new();
        self.stats.reset();
        self.windows = 0;
        self.silent = 0;
        self.onset_count = 0;
    }

    fn window(&mut self, w: &[f32; WINDOW]) {
        self.windows = self.windows.saturating_add(1);
        let level = spectral::level_dbfs(w);
        if level < SILENCE_DBFS {
            self.silent = self.silent.saturating_add(1);
            if self.onsets.push(None) {
                self.onset_count = self.onset_count.saturating_add(1);
            }
            return;
        }
        self.spectrum
            .power_and_magnitude(w, &self.hann, &mut self.power, &mut self.mags);
        if self.onsets.push(Some(&self.mags)) {
            self.onset_count = self.onset_count.saturating_add(1);
        }
        let mut log_e = [0.0; BANDS];
        self.mel.log_energies(&self.power, &mut log_e);
        let mut c = [0.0; MFCCS];
        self.mel.mfcc(&log_e, &mut c);

        let mut v = [0.0f64; PER_WINDOW];
        for (dst, &x) in v.iter_mut().zip(&c) {
            *dst = f64::from(x);
        }
        let shape = [
            spectral::centroid(&self.power) / NYQUIST,
            spectral::rolloff(&self.power) / NYQUIST,
            spectral::flatness(&self.power),
            spectral::zero_crossing_rate(w),
            level,
        ];
        for (dst, &x) in v.iter_mut().skip(MFCCS).zip(&shape) {
            *dst = f64::from(x);
        }
        self.stats.push(&v);
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "f64 statistics are narrowed to f32 for quantisation"
    )]
    fn values(&self) -> [f32; AUDIO_LEN] {
        let mut out = [0.0f32; AUDIO_LEN];
        let means = self.stats.means();
        let spreads = self.stats.spreads();
        let (m, rest) = out.split_at_mut(PER_WINDOW);
        let (s, tail) = rest.split_at_mut(PER_WINDOW);
        for (dst, &x) in m.iter_mut().zip(means) {
            *dst = x as f32;
        }
        for (dst, &x) in s.iter_mut().zip(&spreads) {
            *dst = x as f32;
        }
        let loud = self.windows.saturating_sub(self.silent);
        if loud == 0 {
            // No sound at all: report the floor rather than a mean of nothing.
            if let Some(level) = m.last_mut() {
                *level = FLOOR_DBFS;
            }
        }
        if let [silence, onset_rate] = tail {
            *silence = if self.windows == 0 {
                0.0
            } else {
                self.silent as f32 / self.windows as f32
            };
            let loud_seconds = loud as f32 * HOP as f32 / SAMPLE_RATE as f32;
            *onset_rate = if loud == 0 {
                0.0
            } else {
                self.onset_count as f32 / loud_seconds
            };
        }
        out
    }
}

/// Summarises a file's audio as 38 bytes.
///
/// Feed it mono `f32` samples at 16 kHz ([`SAMPLE_RATE`]) in chunks of any
/// size, with [`push`](Self::push) or straight from a pipe of little-endian
/// bytes with [`push_le_bytes`](Self::push_le_bytes), then store the result
/// with [`Signature::set_audio`](crate::Signature::set_audio). Chunk
/// boundaries never change the result. After [`reset`](Self::reset) the same
/// extractor can be used for the next file without allocating.
///
/// The audio is cut into 32 ms windows every 16 ms. A window below -50 dBFS
/// counts only toward the silence fraction; every other window adds 13 MFCCs,
/// spectral centroid, rolloff, flatness, zero-crossing rate and level, whose
/// means and spreads are kept, and feeds the onset detector.
///
/// ```
/// use mediasig::{AudioExtractor, Signature};
///
/// let tone: Vec<f32> = (0..16_000)
///     .map(|n| (n as f32 * 440.0 / 16_000.0 * std::f32::consts::TAU).sin())
///     .collect();
/// let mut audio = AudioExtractor::new();
/// audio.push(&tone);
/// let mut sig = Signature::EMPTY;
/// sig.set_audio(&audio);
/// assert!(sig.has(mediasig::Family::Audio));
/// ```
#[derive(Debug, Clone)]
pub struct AudioExtractor {
    framer: Framer,
    carry: [u8; 4],
    carry_len: usize,
    analyser: Analyser,
}

impl Default for AudioExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioExtractor {
    /// A new extractor. This plans the FFT and builds the filter bank; reuse
    /// it across files with [`reset`](Self::reset).
    #[must_use]
    pub fn new() -> Self {
        Self {
            framer: Framer::new(),
            carry: [0; 4],
            carry_len: 0,
            analyser: Analyser::new(),
        }
    }

    /// Forgets the current file.
    pub fn reset(&mut self) {
        self.framer = Framer::new();
        self.carry_len = 0;
        self.analyser.reset();
    }

    /// Adds samples: mono, 16 kHz, nominally in `[-1, 1]`. Samples that are
    /// not finite count as 0.
    pub fn push(&mut self, samples: &[f32]) {
        let analyser = &mut self.analyser;
        self.framer.push(samples, |w| analyser.window(w));
    }

    /// Adds samples given as little-endian `f32` bytes, as `ffmpeg -f f32le`
    /// writes them. A sample split across two calls is put back together.
    pub fn push_le_bytes(&mut self, mut bytes: &[u8]) {
        if self.carry_len > 0 {
            let need = 4usize.saturating_sub(self.carry_len);
            let take = need.min(bytes.len());
            let (head, rest) = bytes.split_at(take);
            if let Some(dst) = self
                .carry
                .get_mut(self.carry_len..self.carry_len.saturating_add(take))
            {
                dst.copy_from_slice(head);
            }
            self.carry_len = self.carry_len.saturating_add(take);
            bytes = rest;
            if self.carry_len < 4 {
                return;
            }
            let sample = f32::from_le_bytes(self.carry);
            self.carry_len = 0;
            self.push(&[sample]);
        }
        let chunks = bytes.chunks_exact(4);
        let tail = chunks.remainder();
        let mut buf = [0.0f32; HOP];
        let mut len = 0;
        for chunk in chunks {
            if let (Ok(b), Some(dst)) = (<[u8; 4]>::try_from(chunk), buf.get_mut(len)) {
                *dst = f32::from_le_bytes(b);
                len = len.saturating_add(1);
            }
            if len == HOP {
                self.push(&buf);
                len = 0;
            }
        }
        self.push(buf.get(..len).unwrap_or_default());
        if let Some(dst) = self.carry.get_mut(..tail.len()) {
            dst.copy_from_slice(tail);
            self.carry_len = tail.len();
        }
    }

    /// The number of 32 ms windows analysed so far. With none, the file has
    /// no audio signature.
    #[must_use]
    pub fn windows(&self) -> u64 {
        self.analyser.windows
    }

    /// The 38 quantised values, or `None` if not one window was analysed.
    pub(crate) fn bytes(&self) -> Option<[u8; AUDIO_LEN]> {
        if self.analyser.windows == 0 {
            return None;
        }
        let values = self.analyser.values();
        let mut out = [0; AUDIO_LEN];
        for ((o, &v), &r) in out.iter_mut().zip(&values).zip(&AUDIO_RANGES) {
            *o = quantise(v, r);
        }
        Some(out)
    }

    /// The 38 values before quantisation, in signature order. For tuning
    /// ranges and for tests.
    #[doc(hidden)]
    #[must_use]
    pub fn raw_values(&self) -> [f32; AUDIO_LEN] {
        self.analyser.values()
    }
}

impl Extend<f32> for AudioExtractor {
    fn extend<I: IntoIterator<Item = f32>>(&mut self, iter: I) {
        let mut buf = [0.0f32; HOP];
        let mut len = 0;
        for x in iter {
            if let Some(dst) = buf.get_mut(len) {
                *dst = x;
                len = len.saturating_add(1);
            }
            if len == HOP {
                self.push(&buf);
                len = 0;
            }
        }
        self.push(buf.get(..len).unwrap_or_default());
    }
}

impl<'a> Extend<&'a [f32]> for AudioExtractor {
    fn extend<I: IntoIterator<Item = &'a [f32]>>(&mut self, iter: I) {
        for chunk in iter {
            self.push(chunk);
        }
    }
}

impl FromIterator<f32> for AudioExtractor {
    fn from_iter<I: IntoIterator<Item = f32>>(iter: I) -> Self {
        let mut out = Self::new();
        out.extend(iter);
        out
    }
}

impl<'a> FromIterator<&'a [f32]> for AudioExtractor {
    fn from_iter<I: IntoIterator<Item = &'a [f32]>>(iter: I) -> Self {
        let mut out = Self::new();
        out.extend(iter);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsig;
    use proptest::prelude::*;

    #[test]
    fn hann_shape() {
        let w = hann();
        assert_eq!(w[0], 0.0);
        assert!((w[256] - 1.0).abs() < 1e-6);
        for k in 1..WINDOW {
            assert!((w[k] - w[WINDOW - k]).abs() < 1e-6, "{k}");
        }
        // Half-overlapping periodic Hann windows add up to exactly 1.
        for k in 0..HOP {
            assert!((w[k] + w[k + HOP] - 1.0).abs() < 1e-6);
        }
    }

    fn windows_of(chunks: &[&[f32]]) -> Vec<[f32; WINDOW]> {
        let mut framer = Framer::new();
        let mut out = Vec::new();
        for chunk in chunks {
            framer.push(chunk, |w| out.push(*w));
        }
        out
    }

    #[test]
    fn framer_positions() {
        let samples: Vec<f32> = (0..1024).map(|i| i as f32).collect();
        let ws = windows_of(&[&samples]);
        assert_eq!(ws.len(), 3);
        for (i, w) in ws.iter().enumerate() {
            assert_eq!(w[0], (i * HOP) as f32);
            assert_eq!(w[511], (i * HOP + 511) as f32);
        }
        assert!(windows_of(&[&samples[..511]]).is_empty());
    }

    #[test]
    fn framer_sanitises() {
        let mut samples = vec![0.5f32; 512];
        samples[3] = f32::NAN;
        samples[4] = f32::INFINITY;
        let ws = windows_of(&[&samples]);
        assert_eq!(ws[0][3], 0.0);
        assert_eq!(ws[0][4], 0.0);
        assert_eq!(ws[0][5], 0.5);
    }

    proptest! {
        #[test]
        fn framer_ignores_chunking(cuts in proptest::collection::vec(0usize..5000, 0..20)) {
            let samples: Vec<f32> = (0..5000).map(|i| i as f32).collect();
            let mut cuts = cuts;
            cuts.push(0);
            cuts.push(5000);
            cuts.sort_unstable();
            let chunks: Vec<&[f32]> = cuts.windows(2).map(|c| &samples[c[0]..c[1]]).collect();
            prop_assert_eq!(windows_of(&chunks), windows_of(&[&samples]));
        }
    }

    #[test]
    fn spectrum_peaks() {
        let mut s = Spectrum::new();
        let mut p = [0.0; BINS];
        s.power(&testsig::sine_window(1000.0, 1.0), &hann(), &mut p);
        let peak = p
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, _)| k);
        assert_eq!(peak, Some(32));
        s.power(&[1.0; WINDOW], &hann(), &mut p);
        let peak = p
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, _)| k);
        assert_eq!(peak, Some(0));
    }

    fn count_onsets(samples: &[f32]) -> u64 {
        let mut a = AudioExtractor::new();
        a.push(samples);
        a.analyser.onset_count
    }

    #[test]
    fn clicks_are_onsets() {
        let n = count_onsets(&testsig::clicks(10.0, 0.5));
        assert!((19..=21).contains(&n), "{n}");
    }

    #[test]
    fn steady_tone_has_one_onset() {
        // Only its start.
        assert_eq!(count_onsets(&testsig::tone(5.0, 440.0, 0.5)), 1);
    }

    #[test]
    fn silence() {
        let mut a = AudioExtractor::new();
        a.push(&testsig::silence(3.0));
        let v = a.raw_values();
        assert_eq!(v[36], 1.0, "silence fraction");
        assert_eq!(v[37], 0.0, "onset rate");
        assert_eq!(v[17], FLOOR_DBFS, "level mean");
        let b = a.bytes().unwrap();
        assert_eq!(b[36], 255);
        assert_eq!(b[17], 0);
    }

    #[test]
    fn nothing_is_no_signature() {
        let mut a = AudioExtractor::new();
        assert!(a.bytes().is_none());
        a.push(&[0.1; 511]);
        assert!(a.bytes().is_none());
        a.push(&[0.1]);
        assert_eq!(a.windows(), 1);
        assert!(a.bytes().is_some());
    }

    #[test]
    fn different_sounds_differ() {
        let corpus = testsig::audio_corpus(4.0);
        let sigs: Vec<[u8; AUDIO_LEN]> = corpus
            .iter()
            .map(|(_, s)| {
                let mut a = AudioExtractor::new();
                a.push(s);
                a.bytes().unwrap()
            })
            .collect();
        for i in 0..sigs.len() {
            for j in i + 1..sigs.len() {
                assert_ne!(sigs[i], sigs[j], "{} vs {}", corpus[i].0, corpus[j].0);
            }
        }
    }

    #[test]
    fn corpus_fits_the_ranges() {
        let mut clips = testsig::audio_corpus(6.0);
        clips.push(("mixed", testsig::mixed_clip(40.0)));
        for (name, clip) in &clips {
            let mut a = AudioExtractor::new();
            a.push(clip);
            for (i, (v, r)) in a.raw_values().iter().zip(&AUDIO_RANGES).enumerate() {
                // Isolated clicks in silence make an absurd onset rate.
                if *name == "clicks" && i == 37 {
                    continue;
                }
                assert!(
                    (r.lo..=r.hi).contains(v),
                    "{name}: value {i} = {v} outside {r:?}"
                );
            }
        }
    }

    #[test]
    fn noise_is_flatter_than_a_tone() {
        let flat = |s: &[f32]| {
            let mut a = AudioExtractor::new();
            a.push(s);
            a.raw_values()[15]
        };
        let noise = flat(&testsig::white_noise(2.0, 0.3, 9));
        let tone = flat(&testsig::tone(2.0, 440.0, 0.5));
        assert!(noise > 0.4 && tone < 0.05, "{noise} {tone}");
    }

    #[test]
    fn reset_starts_over() {
        let speech = testsig::speechlike(3.0, 4);
        let mut a = AudioExtractor::new();
        a.push(&speech);
        let first = a.bytes();
        a.push(&testsig::white_noise(2.0, 0.5, 1));
        a.reset();
        a.push(&speech);
        assert_eq!(a.bytes(), first);
    }

    #[test]
    fn iterator_forms_agree() {
        let music = testsig::musiclike(2.0, 5);
        let mut a = AudioExtractor::new();
        a.push(&music);
        let from_samples: AudioExtractor = music.iter().copied().collect();
        let from_chunks: AudioExtractor = music.chunks(1000).collect();
        assert_eq!(from_samples.bytes(), a.bytes());
        assert_eq!(from_chunks.bytes(), a.bytes());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]
        #[test]
        fn chunking_never_changes_bytes(cuts in proptest::collection::vec(0usize..48_000, 0..12)) {
            let speech = testsig::speechlike(1.0, 6);
            let bytes = testsig::f32le(&speech);
            let mut whole = AudioExtractor::new();
            whole.push(&speech);

            let mut cuts = cuts;
            cuts.extend([0, 16_000]);
            cuts.sort_unstable();
            let mut by_samples = AudioExtractor::new();
            let mut by_bytes = AudioExtractor::new();
            for c in cuts.windows(2) {
                let (a, b) = (c[0].min(16_000), c[1].min(16_000));
                by_samples.push(&speech[a..b]);
            }
            // Byte cuts fall anywhere, including inside a sample.
            let mut byte_cuts: Vec<usize> = cuts.iter().map(|c| (c * 4 / 3).min(bytes.len())).collect();
            byte_cuts.push(bytes.len());
            byte_cuts.sort_unstable();
            let mut at = 0;
            for &c in &byte_cuts {
                by_bytes.push_le_bytes(&bytes[at..c]);
                at = c;
            }
            prop_assert_eq!(by_samples.bytes(), whole.bytes());
            prop_assert_eq!(by_bytes.bytes(), whole.bytes());
        }
    }
}
