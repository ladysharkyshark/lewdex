//! Where each value sits in a [`Signature`](crate::Signature), its range, and
//! the group it is weighted with.

use std::ops::Range as Span;

use crate::quant::Range;

/// Visual values: 112 per-frame means, then the spreads of brightness,
/// contrast and saturation.
pub const VISUAL_LEN: usize = 115;
/// Container values.
pub const CONTAINER_LEN: usize = 6;
/// Audio values: 18 means, 18 spreads, silence fraction, onset rate.
pub const AUDIO_LEN: usize = 38;
/// Bytes holding values (everything but the presence byte).
pub const DIMS: usize = VISUAL_LEN + CONTAINER_LEN + AUDIO_LEN;
/// Bytes in a signature: the values and one presence byte.
pub const SIGNATURE_LEN: usize = DIMS + 1;

/// Bytes of the visual family.
pub const VISUAL: Span<usize> = 0..VISUAL_LEN;
/// Bytes of the container family.
pub const CONTAINER: Span<usize> = VISUAL_LEN..VISUAL_LEN + CONTAINER_LEN;
/// Bytes of the audio family.
pub const AUDIO: Span<usize> = VISUAL_LEN + CONTAINER_LEN..DIMS;
/// The byte whose bits say which families are present.
pub const PRESENCE: usize = DIMS;

/// The version of this layout and its ranges. Any change to a range, an
/// order or a computation bumps it, and stored signatures with another
/// version must be recomputed.
pub const LAYOUT_VERSION: u16 = 1;

#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "const evaluation: a bad index fails the build"
)]
const fn fill<const N: usize>(mut out: [Range; N], at: usize, len: usize, r: Range) -> [Range; N] {
    let mut i = at;
    while i < at + len {
        out[i] = r;
        i += 1;
    }
    out
}

/// Ranges of the visual values.
pub(crate) const VISUAL_RANGES: [Range; VISUAL_LEN] = {
    let r = [Range::UNIT; VISUAL_LEN];
    let r = fill(r, 0, 52, Range::HISTOGRAM); // colour histogram
    // 52..100 colour layout and 108 edge density: UNIT
    let r = fill(r, 100, 8, Range::HISTOGRAM); // edge orientations
    // 109..112 brightness, contrast, saturation: UNIT
    fill(r, 112, 3, Range::UNIT_SPREAD) // their spreads
};

/// Ranges of the container values.
pub(crate) const CONTAINER_RANGES: [Range; CONTAINER_LEN] = [
    Range::linear(-1.0, 1.0), // ln aspect: 21:9 is 0.85
    Range::UNIT,              // portrait
    Range::linear(0.0, 10.0), // ln(1 + seconds): 10 is about 6 hours
    Range::linear(0.0, 2.0),  // fps / 60
    Range::UNIT,              // motion ratio
    Range::linear(0.0, 3.0),  // keyframe gap CV
];

/// Ranges of the audio values.
pub(crate) const AUDIO_RANGES: [Range; AUDIO_LEN] = {
    let r = [Range::UNIT; AUDIO_LEN];
    // Means: c1 to c13, then centroid, rolloff, flatness, ZCR (UNIT), level.
    // Measured on the test corpus (tones, noise, speech-like, music-like):
    // c1 from -14 to 91, c2 to 67, c3 to c6 within ±51, the rest within ±15.
    let r = fill(r, 0, 1, Range::linear(-60.0, 120.0));
    let r = fill(r, 1, 1, Range::linear(-60.0, 90.0));
    let r = fill(r, 2, 4, Range::linear(-60.0, 60.0));
    let r = fill(r, 6, 7, Range::linear(-30.0, 30.0));
    let r = fill(r, 17, 1, Range::linear(-80.0, 0.0));
    // Spreads, in the same order.
    // Spreads seen: c1 up to 55, c2 35, c3 16, the rest 12.
    let r = fill(r, 18, 1, Range::linear(0.0, 64.0));
    let r = fill(r, 19, 1, Range::linear(0.0, 40.0));
    let r = fill(r, 20, 11, Range::linear(0.0, 20.0));
    let r = fill(r, 31, 4, Range::UNIT_SPREAD);
    let r = fill(r, 35, 1, Range::linear(0.0, 40.0));
    // 36 silence fraction: UNIT. 37 onsets per second:
    fill(r, 37, 1, Range::linear(0.0, 10.0))
};

/// A group of dimensions that shares one weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Group {
    /// The 52-bin colour histogram.
    ColourHistogram,
    /// The 4×4 YCbCr grid.
    ColourLayout,
    /// Edge orientations and density.
    Edges,
    /// Brightness, contrast and saturation, with their spreads.
    Tone,
    /// The six container values.
    Container,
    /// Means and spreads of c1 to c13.
    Mfcc,
    /// Means and spreads of centroid, rolloff, flatness and ZCR.
    Spectral,
    /// Level mean and spread, silence fraction, onset rate.
    Dynamics,
}

impl Group {
    /// Every group, in order.
    pub const ALL: [Self; 8] = [
        Self::ColourHistogram,
        Self::ColourLayout,
        Self::Edges,
        Self::Tone,
        Self::Container,
        Self::Mfcc,
        Self::Spectral,
        Self::Dynamics,
    ];
}

/// The group of every value byte.
#[expect(
    clippy::indexing_slicing,
    reason = "const evaluation: a bad index fails the build"
)]
pub(crate) const GROUP_OF: [Group; DIMS] = {
    let mut g = [Group::ColourHistogram; DIMS];
    let mut i = 0;
    while i < DIMS {
        g[i] = match i {
            0..52 => Group::ColourHistogram,
            52..100 => Group::ColourLayout,
            100..109 => Group::Edges,
            109..115 => Group::Tone,
            115..121 => Group::Container,
            // Audio, offset 121: means 0..18, spreads 18..36, then 36, 37.
            121..=133 | 139..=151 => Group::Mfcc,
            134..=137 | 152..=155 => Group::Spectral,
            _ => Group::Dynamics,
        };
        i += 1;
    }
    g
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_tile_the_signature() {
        assert_eq!(VISUAL.end, CONTAINER.start);
        assert_eq!(CONTAINER.end, AUDIO.start);
        assert_eq!(AUDIO.end, PRESENCE);
        assert_eq!(SIGNATURE_LEN, 160);
    }

    #[test]
    fn ranges_are_sane() {
        for r in VISUAL_RANGES
            .iter()
            .chain(&CONTAINER_RANGES)
            .chain(&AUDIO_RANGES)
        {
            assert!(r.hi > r.lo, "{r:?}");
        }
        assert_eq!(VISUAL_RANGES[51], Range::HISTOGRAM);
        assert_eq!(VISUAL_RANGES[52], Range::UNIT);
        assert_eq!(VISUAL_RANGES[107], Range::HISTOGRAM);
        assert_eq!(VISUAL_RANGES[108], Range::UNIT);
        assert_eq!(VISUAL_RANGES[114], Range::UNIT_SPREAD);
        assert_eq!(AUDIO_RANGES[13], Range::UNIT);
        assert_eq!(AUDIO_RANGES[36], Range::UNIT);
    }

    #[test]
    fn groups() {
        let count = |g: Group| GROUP_OF.iter().filter(|&&x| x == g).count();
        assert_eq!(count(Group::ColourHistogram), 52);
        assert_eq!(count(Group::ColourLayout), 48);
        assert_eq!(count(Group::Edges), 9);
        assert_eq!(count(Group::Tone), 6);
        assert_eq!(count(Group::Container), 6);
        assert_eq!(count(Group::Mfcc), 26);
        assert_eq!(count(Group::Spectral), 8);
        assert_eq!(count(Group::Dynamics), 4);
        assert_eq!(GROUP_OF[121 + 17], Group::Dynamics);
        assert_eq!(GROUP_OF[121 + 35], Group::Dynamics);
        assert_eq!(GROUP_OF[121 + 13], Group::Spectral);
    }
}
