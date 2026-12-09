//! 15-band equalizer (Lavalink `equalizer`). The same math as Lavaplayer's: each band is a
//! second order band-pass filter; output `clamp(4 · (x/4 + Σ gain_b · band_b(x)), ±1)` =
//! `clamp(x + 4·Σ gain_b · band_b(x), ±1)`. Since the filter gain is 1 at the band centre, a gain
//! of 0.25 doubles that band and −0.25 mutes it (the meaning in the documentation).
//!
//! The band layout and filter form match Lavaplayer's equalizer for compatibility; the
//! coefficients are computed here from the filter design (see [`coefficients`]).
//! Since all bands see the same input, the input history is kept once per channel.

use std::sync::OnceLock;

use super::{CHANNELS, RATE};

pub const BAND_COUNT: usize = 15;

/// The 15 standard band centres (Hz), the same as Lavalink's documented band frequencies.
pub(crate) const BAND_CENTERS: [f64; BAND_COUNT] = [
    25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1000.0, 1600.0, 2500.0, 4000.0, 6300.0,
    10000.0, 16000.0,
];

/// Coefficients of one band: `y[n] = alpha·(x[n] − x[n−2]) + gamma·y[n−1] − beta·y[n−2]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Coef {
    pub beta: f32,
    pub alpha: f32,
    pub gamma: f32,
}

/// Designs one band: a 2/3-octave second order band-pass with peak gain exactly 1 at `f0`,
/// whose lower −3 dB edge (|H|² = 1/2) is at `f0·2^(−1/3)`.
///
/// With θ0 = 2π·f0/fs, θe = θ0·2^(−1/3) and
/// H(z) = α(1 − z⁻²) / (1 − γz⁻¹ + βz⁻²), α = (1 − β)/2, γ = (1 + β)·cos θ0:
/// |H(θ)|² = (1−β)²sin²θ / ((1+β)²(cos θ − cos θ0)² + (1−β)²sin²θ); setting it to 1/2 at θe gives
/// β = (sin θe − d) / (sin θe + d), d = |cos θe − cos θ0|. `d` is computed as
/// 2·|sin((θe+θ0)/2)·sin((θe−θ0)/2)| to avoid cancellation in the low bands.
///
/// Returns `(beta, alpha, gamma)` in full precision.
fn design(f0: f64, fs: f64) -> (f64, f64, f64) {
    let t0 = 2.0 * std::f64::consts::PI * f0 / fs;
    let te = t0 * 2f64.powf(-1.0 / 3.0);
    let d = (2.0 * ((te + t0) / 2.0).sin() * ((te - t0) / 2.0).sin()).abs();
    let s = te.sin();
    let beta = (s - d) / (s + d);
    (beta, (1.0 - beta) / 2.0, (1.0 + beta) * t0.cos())
}

/// The coefficients of the 15 bands at 48 kHz (the f64 design rounded to f32), computed once.
pub(crate) fn coefficients() -> &'static [Coef; BAND_COUNT] {
    static COEFFICIENTS: OnceLock<[Coef; BAND_COUNT]> = OnceLock::new();
    COEFFICIENTS.get_or_init(|| {
        BAND_CENTERS.map(|f0| {
            let (beta, alpha, gamma) = design(f0, f64::from(RATE));
            #[allow(clippy::cast_possible_truncation)]
            Coef {
                beta: beta as f32,
                alpha: alpha as f32,
                gamma: gamma as f32,
            }
        })
    })
}

#[derive(Clone, Copy, Default)]
struct BandState {
    y1: f32,
    y2: f32,
}

#[derive(Clone, Copy, Default)]
struct ChannelState {
    x1: f32,
    x2: f32,
    band: [BandState; BAND_COUNT],
}

pub struct Equalizer {
    /// Only the bands with a non-zero gain (a zero band contributes nothing to the output).
    bands: Vec<(usize, f32, Coef)>,
    channels: [ChannelState; CHANNELS],
}

impl Equalizer {
    /// `gains`: −0.25…1 per band (the caller clamps).
    pub fn new(gains: &[f32; BAND_COUNT]) -> Self {
        let coefficients = coefficients();
        let bands = gains
            .iter()
            .enumerate()
            .filter(|(_, g)| **g != 0.0)
            .map(|(i, g)| (i, *g, coefficients[i]))
            .collect();
        Equalizer {
            bands,
            channels: [ChannelState::default(); CHANNELS],
        }
    }

    pub fn reset(&mut self) {
        self.channels = [ChannelState::default(); CHANNELS];
    }

    /// Processes two-channel, interleaved PCM in place.
    pub fn process(&mut self, pcm: &mut [f32]) {
        for pair in pcm.chunks_exact_mut(CHANNELS) {
            for (o, d) in pair.iter_mut().zip(self.channels.iter_mut()) {
                let x = *o;
                let mut sum = 0f32;
                for &(i, g, k) in &self.bands {
                    let b = &mut d.band[i];
                    let y = k.alpha * (x - d.x2) + k.gamma * b.y1 - k.beta * b.y2;
                    b.y2 = b.y1;
                    b.y1 = y;
                    sum += y * g;
                }
                d.x2 = d.x1;
                d.x1 = x;
                *o = ((x * 0.25 + sum) * 4.0).clamp(-1.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine};

    /// The design itself: every band has gain 1 at its centre and half power (−3 dB) at its lower
    /// edge f0·2^(−1/3); the f32 coefficients the filter uses are the rounded f64 design.
    #[test]
    fn coefficients_follow_the_design() {
        let fs = 48_000.0;
        for (i, &f0) in BAND_CENTERS.iter().enumerate() {
            let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
            let edge = w0 * 2f64.powf(-1.0 / 3.0);
            let (b, a, g) = design(f0, fs);
            // |H(e^{jω})|² of the f64 design (f32 rounding is checked separately below; in the
            // 25 Hz band β ≈ 0.999, where f32 rounding alone moves the edge power by ~1%).
            let power = |w: f64| {
                let num = (a * (1.0 - (2.0 * w).cos()), a * (2.0 * w).sin());
                let den = (
                    1.0 - g * w.cos() + b * (2.0 * w).cos(),
                    g * w.sin() - b * (2.0 * w).sin(),
                );
                (num.0 * num.0 + num.1 * num.1) / (den.0 * den.0 + den.1 * den.1)
            };
            assert!(
                (power(w0) - 1.0).abs() < 1e-9,
                "band {i}: peak {}",
                power(w0)
            );
            assert!(
                (power(edge) - 0.5).abs() < 1e-9,
                "band {i}: edge {}",
                power(edge)
            );
            let k = coefficients()[i];
            #[allow(clippy::cast_possible_truncation)]
            {
                assert_eq!(k.beta, b as f32);
                assert_eq!(k.alpha, a as f32);
                assert_eq!(k.gamma, g as f32);
            }
        }
    }

    /// Theoretical magnitude response of the filter formula: |1 + 4·Σ g·H_b(e^{jω})|.
    fn theoretical(gains: &[f32; BAND_COUNT], hz: f64) -> f64 {
        let w = 2.0 * std::f64::consts::PI * hz / 48_000.0;
        let (mut re, mut im) = (1.0f64, 0.0f64);
        for (i, &g) in gains.iter().enumerate() {
            let (re_b, im_b) = band_response(i, w);
            re += 4.0 * f64::from(g) * re_b;
            im += 4.0 * f64::from(g) * im_b;
        }
        (re * re + im * im).sqrt()
    }

    /// H(z) = α(1 − z⁻²) / (1 − γz⁻¹ + βz⁻²), z = e^{jω}.
    fn band_response(i: usize, w: f64) -> (f64, f64) {
        let k = coefficients()[i];
        let (a, b, g) = (f64::from(k.alpha), f64::from(k.beta), f64::from(k.gamma));
        let num = (a * (1.0 - (2.0 * w).cos()), a * (2.0 * w).sin());
        let den = (
            1.0 - g * w.cos() + b * (2.0 * w).cos(),
            g * w.sin() - b * (2.0 * w).sin(),
        );
        let m = den.0 * den.0 + den.1 * den.1;
        (
            (num.0 * den.0 + num.1 * den.1) / m,
            (num.1 * den.0 - num.0 * den.1) / m,
        )
    }

    fn measure(gains: &[f32; BAND_COUNT], hz: f64) -> f64 {
        // Amplitude 0.2: so that even the largest gain of 1+4·0.25·... does not reach ±1 clipping.
        let mut e = Equalizer::new(gains);
        let mut v = sine(hz, 0.2, 2.0);
        e.process(&mut v);
        // Let the transient response end (time constant of the 25 Hz band ~14 ms): the first
        // 0.5 s is dropped.
        amplitude(&v[48_000..], hz) / 0.2
    }

    fn bands(values: &[(usize, f32)]) -> [f32; BAND_COUNT] {
        let mut k = [0f32; BAND_COUNT];
        for &(i, g) in values {
            k[i] = g;
        }
        k
    }

    #[test]
    fn band_centers_match_documentation() {
        // The peak of every band is within ±6% of the documented centre (catches a mistyped
        // coefficient).
        for (i, &center) in BAND_CENTERS.iter().enumerate() {
            let mut best = (0.0, 0.0);
            let mut hz = center * 0.7;
            while hz < center * 1.3 {
                let (re, im) = band_response(i, 2.0 * std::f64::consts::PI * hz / 48_000.0);
                let m = (re * re + im * im).sqrt();
                if m > best.1 {
                    best = (hz, m);
                }
                hz *= 1.002;
            }
            assert!(
                (best.0 / center - 1.0).abs() < 0.06,
                "band {i}: peak {} Hz, documented {center} Hz",
                best.0
            );
            assert!(
                (best.1 - 1.0).abs() < 0.01,
                "band {i}: peak gain {}",
                best.1
            );
        }
    }

    #[test]
    fn bassboost_and_nightcore_response_matches_formula() {
        let bassboost = bands(&[
            (0, 0.25),
            (1, 0.25),
            (2, 0.2),
            (3, 0.15),
            (4, 0.1),
            (5, 0.05),
        ]);
        let nightcore = bands(&[(10, 0.1), (11, 0.15), (12, 0.2), (13, 0.15), (14, 0.1)]);
        let vaporwave = bands(&[
            (0, 0.15),
            (1, 0.1),
            (2, 0.05),
            (10, -0.05),
            (11, -0.1),
            (12, -0.15),
            (13, -0.2),
            (14, -0.25),
        ]);
        for (name, k) in [
            ("bassboost", bassboost),
            ("nightcore", nightcore),
            ("vaporwave", vaporwave),
        ] {
            let mut max_deviation = 0f64;
            let mut line = String::new();
            for &hz in BAND_CENTERS.iter().chain(&[3000.0, 12000.0]) {
                let measured = measure(&k, hz);
                let expected = theoretical(&k, hz);
                assert!(
                    (measured / expected - 1.0).abs() < 0.01,
                    "{name} {hz} Hz: measured {measured:.4}, formula {expected:.4}"
                );
                max_deviation = max_deviation.max((measured / expected - 1.0).abs());
                line += &format!(" {hz}:{:+.1}dB", 20.0 * measured.log10());
            }
            println!("{name}: max deviation {:.3}%;{line}", max_deviation * 100.0);
        }
        // Meaning: bassboost raises 25 Hz by ~2.5× (+8 dB) and leaves 1 kHz alone.
        assert!(measure(&bassboost, 25.0) > 2.3);
        assert!((measure(&bassboost, 1000.0) - 1.0).abs() < 0.05);
        // A single band at −0.25: that frequency is muted.
        assert!(measure(&bands(&[(8, -0.25)]), 1000.0) < 0.02);
    }

    #[test]
    fn clips_and_resets() {
        let mut e = Equalizer::new(&bands(&[(8, 1.0)]));
        let mut v = sine(1000.0, 0.5, 0.5);
        e.process(&mut v);
        assert!(v.iter().all(|x| x.abs() <= 1.0));
        assert!(v.contains(&1.0), "gain 5: must be clipped");
        e.reset();
        let mut silent = vec![0f32; 200];
        e.process(&mut silent);
        assert!(silent.iter().all(|x| *x == 0.0));
    }
}
