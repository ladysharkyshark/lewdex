//! Container-level proxies from packet sizes and keyframe flags.

use crate::layout::{CONTAINER_LEN, CONTAINER_RANGES};
use crate::quant::quantise;
use crate::stats::RunningSet;

/// Six numbers about a video that come from its container, not its pixels:
/// aspect, orientation, duration, frame rate, a motion proxy and a cut proxy.
///
/// Feed it the geometry once and then every video packet's size, keyframe
/// flag and presentation time (for example from `ffprobe -show_packets`);
/// nothing is decoded and no list of packets is kept.
///
/// - Aspect: `ln(width / height)`, so 16:9 and 9:16 are equally far from
///   square.
/// - Orientation: 1 for portrait, 0 otherwise.
/// - Duration: `ln(1 + seconds)`.
/// - Frame rate: fps / 60.
/// - Motion: mean size of non-key packets over mean size of keyframes. Little
///   movement makes inter frames tiny.
/// - Cuts: coefficient of variation of the gaps between keyframes. Encoders
///   that put a keyframe at every scene cut space them unevenly in edited
///   footage.
///
/// For a photo, give the geometry with a frame rate and duration of 0 and no
/// packets; the last four values are then a constant 0, which scoring
/// ignores among photos.
///
/// ```
/// use mediasig::ContainerStats;
///
/// let mut c = ContainerStats::new();
/// c.geometry(1920, 1080, 30.0, 600.0);
/// for i in 0..300 {
///     let key = i % 60 == 0;
///     c.packet(if key { 50_000 } else { 5_000 }, key, f64::from(i) / 30.0);
/// }
/// let v = c.values().unwrap();
/// assert!((v[0] - (16.0f32 / 9.0).ln()).abs() < 1e-6);
/// assert!((v[4] - 0.1).abs() < 1e-6);
/// assert_eq!(v[5], 0.0);
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContainerStats {
    geometry: Option<[f64; 4]>,
    key_size: RunningSet<1>,
    other_size: RunningSet<1>,
    gaps: RunningSet<1>,
    last_key: Option<f64>,
}

impl ContainerStats {
    /// Nothing known yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            geometry: None,
            key_size: RunningSet::new(),
            other_size: RunningSet::new(),
            gaps: RunningSet::new(),
            last_key: None,
        }
    }

    /// Forgets the current file.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Sets the frame size, frame rate and duration. Without this the file
    /// has no container signature.
    pub fn geometry(&mut self, width: u32, height: u32, fps: f64, seconds: f64) {
        let finite = |x: f64| if x.is_finite() { x.max(0.0) } else { 0.0 };
        self.geometry = Some([
            f64::from(width),
            f64::from(height),
            finite(fps),
            finite(seconds),
        ]);
    }

    /// Adds one video packet. Packets should come in presentation order;
    /// a keyframe that goes backwards in time is not counted as a gap.
    pub fn packet(&mut self, size: u32, key: bool, time: f64) {
        if key {
            self.key_size.push(&[f64::from(size)]);
            if let Some(last) = self.last_key {
                let gap = time - last;
                if gap.is_finite() && gap > 0.0 {
                    self.gaps.push(&[gap]);
                }
            }
            if time.is_finite() {
                self.last_key = Some(time);
            }
        } else {
            self.other_size.push(&[f64::from(size)]);
        }
    }

    /// The six values, or `None` without geometry.
    #[must_use]
    #[expect(clippy::cast_possible_truncation, reason = "f64 narrowed to f32")]
    pub fn values(&self) -> Option<[f32; CONTAINER_LEN]> {
        let [w, h, fps, seconds] = self.geometry?;
        let aspect = if w > 0.0 && h > 0.0 {
            (w / h).ln()
        } else {
            0.0
        };
        let vertical = if h > w { 1.0 } else { 0.0 };
        let duration = seconds.ln_1p();
        let motion = if self.key_size.count() > 0
            && self.other_size.count() > 0
            && self.key_size.means()[0] > 0.0
        {
            self.other_size.means()[0] / self.key_size.means()[0]
        } else {
            0.0
        };
        let cuts = if self.gaps.count() > 0 && self.gaps.means()[0] > 0.0 {
            self.gaps.spreads()[0] / self.gaps.means()[0]
        } else {
            0.0
        };
        Some([aspect, vertical, duration, fps / 60.0, motion, cuts].map(|v| v as f32))
    }

    /// The six quantised values, or `None` without geometry.
    pub(crate) fn bytes(&self) -> Option<[u8; CONTAINER_LEN]> {
        let values = self.values()?;
        let mut out = [0; CONTAINER_LEN];
        for ((o, &v), &r) in out.iter_mut().zip(&values).zip(&CONTAINER_RANGES) {
            *o = quantise(v, r);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry() {
        let mut c = ContainerStats::new();
        assert!(c.values().is_none());
        c.geometry(1920, 1080, 30.0, 0.0);
        let v = c.values().unwrap();
        assert!((v[0] - 0.575).abs() < 1e-3 && v[1] == 0.0 && v[2] == 0.0 && v[3] == 0.5);
        c.geometry(1080, 1920, 60.0, (10f64).exp() - 1.0);
        let v = c.values().unwrap();
        assert!(
            (v[0] + 0.575).abs() < 1e-3 && v[1] == 1.0 && (v[2] - 10.0).abs() < 1e-5 && v[3] == 1.0
        );
        c.geometry(0, 0, f64::NAN, f64::INFINITY);
        assert_eq!(c.values().unwrap(), [0.0; 6]);
    }

    #[test]
    fn regular_keyframes_have_no_cuts() {
        let mut c = ContainerStats::new();
        c.geometry(640, 480, 25.0, 100.0);
        for i in 0..50 {
            c.packet(1000, true, f64::from(i) * 2.0);
        }
        assert_eq!(c.values().unwrap()[5], 0.0);
        assert_eq!(
            c.values().unwrap()[4],
            0.0,
            "no inter frames, no motion value"
        );
    }

    #[test]
    fn irregular_keyframes_score() {
        let mut c = ContainerStats::new();
        c.geometry(640, 480, 25.0, 100.0);
        let mut t = 0.0;
        for gap in [5.0, 8.0, 3.0, 11.0] {
            c.packet(1000, true, t);
            t += gap;
        }
        c.packet(1000, true, t);
        let cv = c.values().unwrap()[5];
        // Gaps 5, 8, 3, 11: mean 6.75, spread about 3.03.
        assert!((cv - 0.449).abs() < 1e-3, "{cv}");
    }

    #[test]
    fn calm_versus_busy() {
        let motion = |other: u32| {
            let mut c = ContainerStats::new();
            c.geometry(1280, 720, 30.0, 10.0);
            for i in 0..120u32 {
                let key = i % 30 == 0;
                c.packet(if key { 40_000 } else { other }, key, f64::from(i) / 30.0);
            }
            c.values().unwrap()[4]
        };
        assert!((motion(4_000) - 0.1).abs() < 1e-6);
        assert!(motion(30_000) > 0.7);
    }

    #[test]
    fn backwards_time_is_not_a_gap() {
        let mut c = ContainerStats::new();
        c.geometry(10, 10, 1.0, 1.0);
        c.packet(1, true, 4.0);
        c.packet(1, true, 2.0);
        c.packet(1, true, f64::NAN);
        c.packet(1, true, 6.0);
        assert_eq!(c.gaps.count(), 1);
    }
}
