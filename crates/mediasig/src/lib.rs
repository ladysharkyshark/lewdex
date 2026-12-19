//! Compact visual and audio signatures for finding similar media, without
//! machine learning.
//!
//! `mediasig` turns a video's sampled frames, its audio and a few container
//! numbers into a 160-byte [`Signature`], and compares signatures with a
//! weighted cosine over library-standardised values. It is pure data
//! processing: it opens no files, runs no decoders and starts no threads. The
//! caller decodes (for example with ffmpeg) and hands over raw pixels and
//! samples.
//!
//! | Family | Bytes | From | What it describes |
//! |---|---|---|---|
//! | Visual | 115 | 64×40 RGB frames | colour histogram, colour layout, edge orientations and density, brightness, contrast, saturation |
//! | Container | 6 | geometry and packet sizes | aspect, orientation, duration, frame rate, motion and cut proxies |
//! | Audio | 38 | 16 kHz mono samples | MFCCs, spectral shape, loudness, silence, onset rate |
//!
//! The last byte says which families are present; a family that is missing
//! on either side of a comparison is left out of it rather than counted as a
//! mismatch.
//!
//! # Example
//!
//! ```
//! use mediasig::{AudioExtractor, ContainerStats, FRAME_BYTES, Index, Signature, VisualExtractor};
//!
//! // Extract: one extractor of each kind, reused across files.
//! let mut visual = VisualExtractor::new();
//! let mut audio = AudioExtractor::new();
//! let mut container = ContainerStats::new();
//!
//! let mut library = Vec::new();
//! for shade in [40u8, 90, 140, 200] {
//!     visual.reset();
//!     audio.reset();
//!     container.reset();
//!     let mut frame = [shade; FRAME_BYTES];
//!     frame[..FRAME_BYTES / 2].fill(255 - shade);
//!     visual.push(&frame);
//!     audio.push(&vec![f32::from(shade) / 400.0; 16_000]);
//!     container.geometry(1920, 1080, 30.0, 60.0 * f64::from(shade));
//!
//!     let mut sig = Signature::EMPTY;
//!     sig.set_visual(&visual);
//!     sig.set_audio(&audio);
//!     sig.set_container(&container);
//!     library.push(sig);
//! }
//!
//! // Compare: build the index once, then query it as often as needed.
//! let index: Index = library.into_iter().collect();
//! let query = index.query(&index.signatures()[1]);
//! let best: Vec<(f32, u32)> = index.rank::<2>(&query, |row| row == 1).into_sorted().collect();
//! assert_eq!(best.len(), 2);
//! ```
//!
//! # Layout
//!
//! | Bytes | Values |
//! |---|---|
//! | 0–51 | colour histogram: 4 grey bins, then 8 hues × 2 saturations × 3 values (√ of the fraction of pixels) |
//! | 52–99 | colour layout: mean Y, Cb, Cr of each cell of a 4×4 grid, in reading order |
//! | 100–107 | edge orientation histogram, bins centred on 0°, 22.5°, …, 157.5° (√ of the magnitude share) |
//! | 108 | edge density |
//! | 109–111 | brightness, contrast, saturation (means over frames) |
//! | 112–114 | their spreads over frames |
//! | 115–120 | ln aspect, portrait, ln(1 + seconds), fps / 60, motion ratio, keyframe-gap CV |
//! | 121–133 | MFCC c1–c13 means |
//! | 134–138 | centroid, rolloff, flatness, zero-crossing rate, level (means) |
//! | 139–156 | spreads of the 18 values above, in the same order |
//! | 157 | silence fraction |
//! | 158 | onsets per non-silent second |
//! | 159 | presence: bit 0 visual, bit 1 container, bit 2 audio |
//!
//! Each value is mapped into 0–255 over a fixed range. Ranges, order and
//! computations are versioned by [`LAYOUT_VERSION`]; recompute stored
//! signatures when it changes.
//!
//! # Performance
//!
//! Every per-frame and per-window buffer is a fixed-size array, set up once
//! per extractor; after the first file, extracting allocates nothing (a test
//! checks this). Ranking is one pass over the rows with precomputed `f32`
//! weights and a fixed-size heap. Nothing runs in parallel; the caller
//! decides about threads.
//!
//! Measured on one core of a shared x86-64 machine, built for the baseline
//! target (`cargo bench -p mediasig`):
//!
//! | Work | Time |
//! |---|---|
//! | one minute of 16 kHz audio | about 5 ms |
//! | 128 frames | about 4.3 ms |
//! | building an index of 100,000 signatures | about 21 ms |
//! | ranking 100,000 signatures | about 6 ms |
//!
//! Ranking is limited by converting bytes to floats rather than by memory;
//! building with `-C target-cpu=native` roughly halves that part.
//!
//! The maths behind every value is explained, with diagrams, in the
//! project's "mediasig: the math" document.

#![forbid(unsafe_code)]
#![deny(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_errors_doc
)]
// Nothing a caller passes in may make the library panic: indexing and
// arithmetic that could overflow are checked, or bounded and marked so.
// Tests may panic freely.
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
    )
)]

mod audio;
mod colour;
mod container;
mod edges;
mod lanes;
mod layout;
mod mel;
mod quant;
mod sim;
mod spectral;
mod stats;
mod visual;

#[cfg(test)]
#[path = "../fixtures/mod.rs"]
mod testsig;

pub use audio::{AudioExtractor, SAMPLE_RATE};
pub use container::ContainerStats;
pub use layout::{Group, LAYOUT_VERSION, SIGNATURE_LEN};
pub use sim::{Index, Query, Scores, TopK, Weights};
pub use visual::{FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH, FrameSizeError, VisualExtractor};

use layout::{AUDIO, CONTAINER, PRESENCE, VISUAL};

/// Building blocks exposed for benchmarks and tuning. Not part of the stable
/// API: anything here may change without notice.
#[doc(hidden)]
pub mod internals {
    pub use crate::audio::{Onsets, Spectrum, hann};
    pub use crate::colour::{Scan, hsv_bin, scan, ycbcr};
    pub use crate::edges::{edges, orientation_bin, sobel};
    pub use crate::mel::{MelBank, hz, mel};
    pub use crate::quant::{Range, Shape, dequantise, quantise};
    pub use crate::spectral::{centroid, flatness, level_dbfs, rolloff, zero_crossing_rate};
    pub use crate::stats::{Running, RunningSet};
}

/// A part of a signature that can be present or missing on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Family {
    /// What the frames look like.
    Visual,
    /// Geometry, duration and packet statistics.
    Container,
    /// What the audio sounds like.
    Audio,
}

impl Family {
    /// Every family, in order.
    pub const ALL: [Self; 3] = [Self::Visual, Self::Container, Self::Audio];

    /// This family's bit in the presence byte.
    #[must_use]
    pub const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A file's 160-byte summary: 159 quantised values and a presence byte.
///
/// Signatures are plain bytes, meant to be stored as they are (for example
/// back to back in one file keyed by content ID) together with
/// [`LAYOUT_VERSION`]. Build one with [`Signature::EMPTY`] and the `set_`
/// methods, or restore one with [`Signature::from_bytes`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Signature([u8; SIGNATURE_LEN]);

impl std::fmt::Debug for Signature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let families: Vec<Family> = Family::ALL
            .into_iter()
            .filter(|&fam| self.has(fam))
            .collect();
        f.debug_struct("Signature")
            .field("families", &families)
            .finish_non_exhaustive()
    }
}

impl Default for Signature {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Signature {
    /// No families present.
    pub const EMPTY: Self = Self([0; SIGNATURE_LEN]);

    /// A signature from stored bytes. Unknown presence bits are cleared.
    #[must_use]
    pub const fn from_bytes(mut bytes: [u8; SIGNATURE_LEN]) -> Self {
        bytes[PRESENCE] &= 0b111;
        Self(bytes)
    }

    /// The bytes to store.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; SIGNATURE_LEN] {
        &self.0
    }

    /// True if `family` is present.
    #[must_use]
    pub const fn has(&self, family: Family) -> bool {
        self.0[PRESENCE] & family.bit() != 0
    }

    fn set(&mut self, family: Family, span: std::ops::Range<usize>, bytes: Option<&[u8]>) {
        let presence = self.0.get(PRESENCE).copied().unwrap_or(0);
        let target = self.0.get_mut(span).unwrap_or_default();
        match bytes {
            Some(b) if b.len() == target.len() => {
                target.copy_from_slice(b);
                self.store_presence(presence | family.bit());
            }
            _ => {
                target.fill(0);
                self.store_presence(presence & !family.bit());
            }
        }
    }

    fn store_presence(&mut self, p: u8) {
        if let Some(slot) = self.0.get_mut(PRESENCE) {
            *slot = p;
        }
    }

    /// Stores the visual values; marks the family missing if no frame was
    /// added.
    pub fn set_visual(&mut self, visual: &VisualExtractor) {
        self.set(
            Family::Visual,
            VISUAL,
            visual.bytes().as_ref().map(<[u8; _]>::as_slice),
        );
    }

    /// Stores the container values; marks the family missing if no geometry
    /// was given.
    pub fn set_container(&mut self, container: &ContainerStats) {
        self.set(
            Family::Container,
            CONTAINER,
            container.bytes().as_ref().map(<[u8; _]>::as_slice),
        );
    }

    /// Stores the audio values; marks the family missing if not one 32 ms
    /// window was analysed.
    pub fn set_audio(&mut self, audio: &AudioExtractor) {
        self.set(
            Family::Audio,
            AUDIO,
            audio.bytes().as_ref().map(<[u8; _]>::as_slice),
        );
    }

    /// Marks a family missing and clears its bytes.
    pub fn clear(&mut self, family: Family) {
        let span = match family {
            Family::Visual => VISUAL,
            Family::Container => CONTAINER,
            Family::Audio => AUDIO,
        };
        self.set(family, span, None);
    }
}

impl From<[u8; SIGNATURE_LEN]> for Signature {
    fn from(bytes: [u8; SIGNATURE_LEN]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl AsRef<[u8]> for Signature {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence() {
        let mut s = Signature::EMPTY;
        assert!(Family::ALL.iter().all(|&f| !s.has(f)));
        let mut c = ContainerStats::new();
        s.set_container(&c);
        assert!(!s.has(Family::Container));
        c.geometry(4, 3, 0.0, 0.0);
        s.set_container(&c);
        assert!(s.has(Family::Container) && !s.has(Family::Visual));
        assert_ne!(s.as_bytes()[CONTAINER.start], 0);
        s.clear(Family::Container);
        assert_eq!(s, Signature::EMPTY);
        let raw = Signature::from_bytes([0xff; SIGNATURE_LEN]);
        assert_eq!(raw.as_bytes()[PRESENCE], 0b111);
        assert_eq!(
            format!("{raw:?}"),
            "Signature { families: [Visual, Container, Audio], .. }"
        );
    }

    #[test]
    fn empty_extractors_clear_families() {
        let mut s = Signature::from_bytes([7; SIGNATURE_LEN]);
        s.set_visual(&VisualExtractor::new());
        s.set_audio(&AudioExtractor::new());
        assert!(!s.has(Family::Visual) && !s.has(Family::Audio));
        assert!(s.as_bytes()[VISUAL].iter().all(|&b| b == 0));
        assert!(s.as_bytes()[AUDIO].iter().all(|&b| b == 0));
        assert!(s.has(Family::Container));
    }
}
