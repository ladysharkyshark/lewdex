//! Visual descriptors per frame and the [`VisualExtractor`].

use std::fmt;

use crate::colour::{self, HIST_BINS, LAYOUT_LEN};
use crate::edges::{self, EDGE_LEN};
use crate::layout::{VISUAL_LEN, VISUAL_RANGES};
use crate::quant::quantise;
use crate::stats::RunningSet;

/// Width of every frame, in pixels.
pub const FRAME_WIDTH: usize = 64;
/// Height of every frame, in pixels.
pub const FRAME_HEIGHT: usize = 40;
/// Pixels in a frame.
pub(crate) const PIXELS: usize = FRAME_WIDTH * FRAME_HEIGHT;
/// Bytes in a frame of packed RGB (`rgb24`), row by row from the top left.
pub const FRAME_BYTES: usize = PIXELS * 3;

/// Values measured per frame: histogram, layout, edges and tone.
pub(crate) const PER_FRAME: usize = HIST_BINS + LAYOUT_LEN + EDGE_LEN + TONE_LEN;
/// Brightness, contrast and saturation.
pub(crate) const TONE_LEN: usize = 3;

/// A frame of the wrong length was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSizeError {
    /// The length given.
    pub got: usize,
}

impl fmt::Display for FrameSizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a frame must be {FRAME_BYTES} bytes ({FRAME_WIDTH}×{FRAME_HEIGHT} rgb24), got {}",
            self.got
        )
    }
}

impl std::error::Error for FrameSizeError {}

/// Brightness (mean Y / 255), RMS contrast (spread of Y / 128) and mean
/// saturation (`(max - min) / max` per pixel) of a frame, given its RGB bytes
/// and its Y plane.
#[must_use]
pub fn tone(rgb: &[u8], luma: &[u8]) -> [f32; TONE_LEN] {
    if luma.is_empty() {
        return [0.0; TONE_LEN];
    }
    #[expect(clippy::cast_precision_loss, reason = "2,560 pixels")]
    let n = luma.len() as f64;
    let mean_y = luma.iter().map(|&y| f64::from(y)).sum::<f64>() / n;
    let var_y = luma
        .iter()
        .map(|&y| (f64::from(y) - mean_y).powi(2))
        .sum::<f64>()
        / n;
    let sat = rgb
        .chunks_exact(3)
        .map(|p| match p {
            &[r, g, b] => {
                let max = r.max(g).max(b);
                let min = r.min(g).min(b);
                if max == 0 {
                    0.0
                } else {
                    f64::from(max.abs_diff(min)) / f64::from(max)
                }
            }
            _ => 0.0,
        })
        .sum::<f64>()
        / n;
    #[expect(clippy::cast_possible_truncation, reason = "values in [0, 1]")]
    [
        (mean_y / 255.0) as f32,
        (var_y.sqrt() / 128.0) as f32,
        sat as f32,
    ]
}

/// Summarises a video's frames (or a photo, as one frame) as 115 bytes.
///
/// Every frame must be [`FRAME_WIDTH`] × [`FRAME_HEIGHT`] packed RGB, as
/// `ffmpeg -vf scale=64:40 -pix_fmt rgb24 -f rawvideo` writes it. Which frames
/// to sample is up to the caller (the app takes one keyframe every 20 s, at
/// least 32 and at most 128, spread over the whole file).
///
/// Each frame yields a 52-bin colour histogram, a 4×4 colour layout, 8 edge
/// orientation bins with edge density, and brightness, contrast and
/// saturation. The signature keeps the mean of all 112 over the frames, plus
/// the spread of the three tone values (0 for a photo).
///
/// ```
/// use mediasig::{FRAME_BYTES, Family, Signature, VisualExtractor};
///
/// let grey = [128u8; FRAME_BYTES];
/// let mut visual = VisualExtractor::new();
/// visual.push(&grey);
/// assert!(visual.push_frame(&grey[..10]).is_err());
/// let mut sig = Signature::EMPTY;
/// sig.set_visual(&visual);
/// assert!(sig.has(Family::Visual));
/// ```
#[derive(Clone)]
pub struct VisualExtractor {
    luma: [u8; PIXELS],
    stats: RunningSet<PER_FRAME>,
}

impl fmt::Debug for VisualExtractor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisualExtractor")
            .field("frames", &self.frames())
            .finish_non_exhaustive()
    }
}

impl Default for VisualExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualExtractor {
    /// A new extractor.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            luma: [0; PIXELS],
            stats: RunningSet::new(),
        }
    }

    /// Forgets the current file.
    pub fn reset(&mut self) {
        self.stats.reset();
    }

    /// Adds one frame.
    pub fn push(&mut self, frame: &[u8; FRAME_BYTES]) {
        let mut v = [0.0f32; PER_FRAME];
        frame_values(frame, &mut self.luma, &mut v);
        self.stats.push(&v.map(f64::from));
    }

    /// Adds one frame given as a slice.
    ///
    /// # Errors
    ///
    /// [`FrameSizeError`] if `frame` is not exactly [`FRAME_BYTES`] long; the
    /// frame is then ignored.
    pub fn push_frame(&mut self, frame: &[u8]) -> Result<(), FrameSizeError> {
        let frame: &[u8; FRAME_BYTES] = frame
            .try_into()
            .map_err(|_| FrameSizeError { got: frame.len() })?;
        self.push(frame);
        Ok(())
    }

    /// The number of frames added.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.stats.count()
    }

    /// The 115 values before quantisation, in signature order.
    #[doc(hidden)]
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "f64 statistics narrowed to f32"
    )]
    pub fn raw_values(&self) -> [f32; VISUAL_LEN] {
        let mut out = [0.0f32; VISUAL_LEN];
        let (means, spreads) = out.split_at_mut(PER_FRAME);
        for (o, &m) in means.iter_mut().zip(self.stats.means()) {
            *o = m as f32;
        }
        let all = self.stats.spreads();
        for (o, &s) in spreads
            .iter_mut()
            .zip(all.iter().skip(PER_FRAME - TONE_LEN))
        {
            *o = s as f32;
        }
        out
    }

    /// The 115 quantised values, or `None` without frames.
    pub(crate) fn bytes(&self) -> Option<[u8; VISUAL_LEN]> {
        if self.frames() == 0 {
            return None;
        }
        let values = self.raw_values();
        let mut out = [0; VISUAL_LEN];
        for ((o, &v), &r) in out.iter_mut().zip(&values).zip(&VISUAL_RANGES) {
            *o = quantise(v, r);
        }
        Some(out)
    }
}

/// The 112 per-frame values, in signature order.
fn frame_values(frame: &[u8; FRAME_BYTES], luma: &mut [u8; PIXELS], v: &mut [f32; PER_FRAME]) {
    for (y, px) in luma.iter_mut().zip(frame.chunks_exact(3)) {
        if let &[r, g, b] = px {
            *y = colour::ycbcr(r, g, b).0;
        }
    }
    let (hist, rest) = v.split_at_mut(HIST_BINS);
    let (lay, rest) = rest.split_at_mut(LAYOUT_LEN);
    let (edge, tone_out) = rest.split_at_mut(EDGE_LEN);
    if let (Ok(hist), Ok(lay), Ok(edge)) = (
        <&mut [f32; HIST_BINS]>::try_from(hist),
        <&mut [f32; LAYOUT_LEN]>::try_from(lay),
        <&mut [f32; EDGE_LEN]>::try_from(edge),
    ) {
        colour::histogram(frame, hist);
        colour::layout(frame, lay);
        edges::edges(luma, edge);
    }
    for (o, t) in tone_out.iter_mut().zip(tone(frame, luma)) {
        *o = t;
    }
}

impl<'a> Extend<&'a [u8; FRAME_BYTES]> for VisualExtractor {
    fn extend<I: IntoIterator<Item = &'a [u8; FRAME_BYTES]>>(&mut self, iter: I) {
        for frame in iter {
            self.push(frame);
        }
    }
}

impl<'a> FromIterator<&'a [u8; FRAME_BYTES]> for VisualExtractor {
    fn from_iter<I: IntoIterator<Item = &'a [u8; FRAME_BYTES]>>(iter: I) -> Self {
        let mut out = Self::new();
        out.extend(iter);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsig;

    fn arr(f: &[u8]) -> &[u8; FRAME_BYTES] {
        f.try_into().unwrap()
    }

    #[test]
    fn tone_values() {
        let grey = testsig::solid([128; 3]);
        let luma: Vec<u8> = vec![128; PIXELS];
        let t = tone(&grey, &luma);
        assert!(
            (t[0] - 0.502).abs() < 1e-3 && t[1] == 0.0 && t[2] == 0.0,
            "{t:?}"
        );
        let half = testsig::halves([255; 3], [0; 3]);
        let luma: Vec<u8> = half.chunks_exact(3).map(|p| p[0]).collect();
        let t = tone(&half, &luma);
        assert!((t[1] - 0.996).abs() < 1e-3, "{t:?}");
        let red = testsig::solid([200, 0, 0]);
        assert_eq!(tone(&red, &[60; PIXELS])[2], 1.0);
    }

    #[test]
    fn same_frame_twice_is_the_same_signature() {
        let f = testsig::scene(0, 1);
        let mut once = VisualExtractor::new();
        once.push(arr(&f));
        let mut twice = VisualExtractor::new();
        twice.push(arr(&f));
        twice.push(arr(&f));
        assert_eq!(once.bytes(), twice.bytes());
        assert_eq!(twice.frames(), 2);
    }

    #[test]
    fn wrong_size() {
        let mut v = VisualExtractor::new();
        assert_eq!(v.push_frame(&[0; 10]), Err(FrameSizeError { got: 10 }));
        assert_eq!(
            v.push_frame(&vec![0; FRAME_BYTES + 3]),
            Err(FrameSizeError {
                got: FRAME_BYTES + 3
            })
        );
        assert_eq!(v.frames(), 0);
        assert!(v.bytes().is_none());
        assert!(v.push_frame(&testsig::solid([1, 2, 3])).is_ok());
        assert!(v.bytes().is_some());
        assert!(FrameSizeError { got: 1 }.to_string().contains("7680"));
    }

    #[test]
    fn per_frame_layout() {
        let mut lu = [0; PIXELS];
        let mut v = [0.0; PER_FRAME];
        frame_values(arr(&testsig::solid([255, 0, 0])), &mut lu, &mut v);
        assert_eq!(v[9], 1.0, "histogram bin for red");
        assert!((v[52] - 76.0 / 255.0).abs() < 1e-6, "layout Y of red");
        assert_eq!(v[100..109], [0.0; 9], "no edges");
        assert_eq!(v[111], 1.0, "saturation");
    }

    #[test]
    fn spreads_follow_lighting() {
        let steady: VisualExtractor = [testsig::solid([100; 3]), testsig::solid([100; 3])]
            .iter()
            .map(|f| arr(f))
            .collect();
        let flicker: VisualExtractor = [testsig::solid([20; 3]), testsig::solid([220; 3])]
            .iter()
            .map(|f| arr(f))
            .collect();
        assert_eq!(steady.raw_values()[112], 0.0);
        assert!(flicker.raw_values()[112] > 0.3);
    }

    #[test]
    fn different_scenes_differ() {
        let a: VisualExtractor = testsig::video(8, 1).iter().map(|f| arr(f)).collect();
        let b: VisualExtractor = testsig::video(8, 2).iter().map(|f| arr(f)).collect();
        assert_ne!(a.bytes(), b.bytes());
    }
}
