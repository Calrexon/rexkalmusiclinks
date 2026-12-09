//! Lavalink v4 audio filters (M9, [I]): parsing of the `filters` object ([`FilterConfig`]), the
//! 48 kHz two-channel PCM chain ([`PcmChain`], in Lavalink's order) and
//! the Opus-to-Opus re-encoding path ([`FilterPath`]; the player volume is applied here too).
//!
//! The goal is to sound the same as Lavalink (Lavaplayer + lavadsp); the semantics and order,
//! with their sources, are in the respective files.

pub mod ambience;
pub mod chain;
pub mod config;
pub mod effects;
pub mod equalizer;
pub mod limiter;
pub mod path;
pub mod rotation;
pub mod timescale;

pub use chain::PcmChain;
pub use config::{FilterConfig, TimescaleConfig};
pub use path::{FilterPath, volume_gain};

/// Sample rate of the chain (Discord).
pub const RATE: u32 = 48_000;
pub(crate) const CHANNELS: usize = 2;

/// Test helpers (sine generation, amplitude and frequency measurement).
#[cfg(test)]
pub(crate) mod testing {
    /// The same sine on both channels (interleaved).
    pub fn sine(hz: f64, amplitude: f64, seconds: f64) -> Vec<f32> {
        let n = (48_000.0 * seconds) as usize;
        (0..n)
            .flat_map(|i| {
                let x = (amplitude * (2.0 * std::f64::consts::PI * hz * i as f64 / 48_000.0).sin())
                    as f32;
                [x, x]
            })
            .collect()
    }

    /// Amplitude of the `hz` component in the left channel (Goertzel; the window is trimmed to a
    /// whole number of cycles).
    pub fn amplitude(v: &[f32], hz: f64) -> f64 {
        let total = v.len() / 2;
        let cycles = (total as f64 * hz / 48_000.0).floor();
        let n = ((cycles * 48_000.0 / hz).round() as usize).clamp(1, total);
        let w = 2.0 * std::f64::consts::PI * hz / 48_000.0;
        let (mut s1, mut s2) = (0f64, 0f64);
        for i in 0..n {
            let s = f64::from(v[i * 2]) + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2).sqrt() * 2.0 / n as f64
    }

    /// Frequency from the zero crossings of the left channel (average time between upward
    /// crossings).
    pub fn zero_crossing_hz(v: &[f32]) -> f64 {
        let left: Vec<f64> = v.iter().step_by(2).map(|x| f64::from(*x)).collect();
        let mut crossings = Vec::new();
        for i in 1..left.len() {
            if left[i - 1] < 0.0 && left[i] >= 0.0 {
                // Exact moment by linear interpolation.
                let t = (i - 1) as f64 + left[i - 1] / (left[i - 1] - left[i]);
                crossings.push(t);
            }
        }
        let (first, last) = (crossings[0], crossings[crossings.len() - 1]);
        (crossings.len() - 1) as f64 * 48_000.0 / (last - first)
    }
}
