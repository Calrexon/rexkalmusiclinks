//! Peak limiter at the end of the re-encoding path (ours; Lavaplayer has none and hard-clips).
//!
//! Volume above 100 or a bass boost pushes peaks past full scale; clamping them to ±1 squares
//! the waveform off (audible crackle). Instead the gain is turned down just enough: a stereo-linked
//! peak envelope with instant attack (no lookahead, so no added delay) and an exponential release;
//! while the envelope is above the threshold the gain is `threshold / envelope`. Peaks never pass
//! the threshold, and the gain changes slowly enough (release ~80 ms) not to distort the waveform.
//! Below the threshold the signal passes **unchanged**, bit for bit.

use super::{CHANNELS, RATE};

/// Output peak ceiling (≈ −0.45 dBFS; leaves room for the Opus encoder's overshoot).
const THRESHOLD: f32 = 0.95;
/// Release time constant.
const RELEASE_S: f32 = 0.08;

#[derive(Debug, Clone)]
pub struct Limiter {
    envelope: f32,
    release: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    pub fn new() -> Self {
        Limiter {
            envelope: 0.0,
            release: (-1.0 / (RELEASE_S * RATE as f32)).exp(),
        }
    }

    pub fn reset(&mut self) {
        self.envelope = 0.0;
    }

    /// Limits interleaved two-channel PCM in place.
    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let peak = frame.iter().fold(0f32, |m, x| m.max(x.abs()));
            self.envelope = if peak > self.envelope {
                peak
            } else {
                peak.max(self.envelope * self.release)
            };
            if self.envelope > THRESHOLD {
                let gain = THRESHOLD / self.envelope;
                for x in frame {
                    *x *= gain;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine};

    /// Total harmonic distortion of a `hz` sine in the left channel (energy outside the
    /// fundamental / total), after the first `skip` seconds.
    fn thd(v: &[f32], hz: f64, skip: f64) -> f64 {
        let v = &v[(48_000.0 * skip) as usize * 2..];
        let total: f64 = v
            .iter()
            .step_by(2)
            .map(|x| f64::from(*x).powi(2))
            .sum::<f64>()
            / (v.len() / 2) as f64;
        let fundamental = amplitude(v, hz).powi(2) / 2.0;
        ((total - fundamental).max(0.0) / total).sqrt()
    }

    #[test]
    fn quiet_signal_passes_unchanged() {
        let input = sine(440.0, 0.9, 0.5);
        let mut out = input.clone();
        Limiter::new().process(&mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn loud_signal_is_capped_without_hard_clipping() {
        // A sine at 3× full scale, like volume 300.
        let input = sine(1000.0, 3.0, 1.0);
        let mut limited = input.clone();
        Limiter::new().process(&mut limited);
        let peak = limited.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak <= THRESHOLD + 1e-6, "peak {peak}");
        let clipped: Vec<f32> = input.iter().map(|x| x.clamp(-1.0, 1.0)).collect();
        let (t_lim, t_clip) = (thd(&limited, 1000.0, 0.1), thd(&clipped, 1000.0, 0.1));
        assert!(t_lim < 0.02, "limiter THD {t_lim}");
        assert!(t_clip > 0.2, "hard clip THD {t_clip}");
    }

    #[test]
    fn gain_recovers_after_a_peak() {
        let mut v = sine(1000.0, 3.0, 0.05);
        v.extend(sine(1000.0, 0.5, 1.0));
        Limiter::new().process(&mut v);
        // One second later the quiet part is back at (almost) full level.
        let tail = &v[v.len() - 9600..];
        assert!((amplitude(tail, 1000.0) - 0.5).abs() < 0.01);
    }
}
