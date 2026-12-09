//! Rotation / "8D" (Lavalink `rotation`): the audio moves back and forth between left and right
//! at the `rotation_hz` frequency. Same meaning as lavadsp `RotationPcmAudioFilter`: for every
//! sample `s = sin(x)`, `left ·= (1 + s)/2`, `right ·= (1 − s)/2`, `x += 2π·hz/48000`. The
//! channels are not mixed; the **sum** of the two gains is always 1 (not the power: in the middle
//! both channels are 0.5).

use super::{CHANNELS, RATE};

pub struct Rotation {
    step: f64,
    x: f64,
}

impl Rotation {
    pub fn new(hz: f64) -> Self {
        Rotation {
            step: 2.0 * std::f64::consts::PI * hz / f64::from(RATE),
            x: 0.0,
        }
    }

    /// Processes two-channel, interleaved PCM in place. As in lavadsp, the angle is not reset on
    /// seek.
    pub fn process(&mut self, pcm: &mut [f32]) {
        for pair in pcm.chunks_exact_mut(CHANNELS) {
            let s = self.x.sin();
            pair[0] *= ((1.0 + s) / 2.0) as f32;
            pair[1] *= ((1.0 - s) / 2.0) as f32;
            self.x += self.step;
        }
        // So that precision is not lost in long playback (lavadsp does not wrap; same result).
        self.x %= 2.0 * std::f64::consts::PI;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_right_gain_change() {
        let hz = 2.0;
        let mut d = Rotation::new(hz);
        // Constant (DC) two-channel input: the output is directly the channel gain.
        let mut v = vec![1f32; 48_000 * 2];
        // In irregular pieces.
        for p in v.chunks_mut(2 * 777) {
            d.process(p);
        }
        let left: Vec<f32> = v.iter().step_by(2).copied().collect();
        let right: Vec<f32> = v.iter().skip(1).step_by(2).copied().collect();
        // The sum is always 1 (lavadsp: the sum of the gains is constant).
        for (l, r) in left.iter().zip(&right) {
            assert!((l + r - 1.0).abs() < 1e-5, "{l} + {r}");
        }
        // 2 full cycles in 1 s: the left channel rises to 1 twice (quarter cycle moments) and
        // falls to 0 twice.
        let peak = |i: usize| left[i];
        let quarter = 48_000 / (4 * hz as usize);
        assert!((peak(quarter) - 1.0).abs() < 1e-4);
        assert!(peak(3 * quarter).abs() < 1e-4);
        assert!((peak(5 * quarter) - 1.0).abs() < 1e-4);
        assert!(peak(7 * quarter).abs() < 1e-4);
        assert!((peak(0) - 0.5).abs() < 1e-6, "in the middle at the start");
        // Number of peaks = 2 (1 s, 2 Hz).
        let peaks = (1..left.len() - 1)
            .filter(|&i| left[i] > left[i - 1] && left[i] >= left[i + 1] && left[i] > 0.99)
            .count();
        assert_eq!(peaks, 2);
    }
}
