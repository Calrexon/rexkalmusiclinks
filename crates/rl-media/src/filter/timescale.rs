//! Timescale (Lavalink `timescale`: `speed`, `pitch`, `rate`).
//!
//! The meaning is the same as in lavadsp (SoundTouch): it is split into two stages —
//! - **tempo** = speed / pitch: a stretch that changes the duration without changing the pitch
//!   (WSOLA, `Stretcher`),
//! - **transpose** = pitch × rate: a sample rate conversion that changes duration and pitch
//!   together (`resample::Resampler`).
//!
//! Output duration = input / (speed × rate); pitch × pitch × rate. Nightcore (1.25/1.25/1) and
//! vaporwave (0.85/0.85/1) are transposition only (tempo 1): the stretcher never runs. As in
//! SoundTouch, if transpose > 1 we stretch first and transpose after, otherwise the reverse (so
//! the stretcher works on fewer samples).
//!
//! The stretching code is ours: classic WSOLA (waveform similarity overlap-add). SoundTouch
//! (LGPL-2.1, inside lavadsp) was only read to understand the meaning; its parameters and code
//! were not taken. lavadsp processes each channel with a separate SoundTouch; we apply a single
//! offset to both channels (so the stereo image is not damaged).

use super::config::TimescaleConfig;
use super::{CHANNELS, RATE};
use crate::resample::Resampler;

/// One stretch sequence (48 kHz samples): 60 ms.
const SEQUENCE: usize = RATE as usize * 60 / 1000;
/// Overlap between sequences: 10 ms.
const OVERLAP: usize = RATE as usize * 10 / 1000;
/// Offset range searched for similarity: 15 ms.
const SEEK: usize = RATE as usize * 15 / 1000;
/// Denominator of the transpose ratio: the ratio is rounded in steps of 1/480 (the polyphase
/// filter has at most 480 phases).
const TRANSPOSE_DENOM: u32 = 480;

/// WSOLA: each step outputs `SEQUENCE − OVERLAP` samples and advances the input by
/// `tempo × (SEQUENCE − OVERLAP)`. The start of the new sequence is chosen at the place (offset
/// `[0, SEEK)`) most similar to the natural continuation of the previous sequence
/// ([`Stretcher::tail`]) and joined to it with a crossfade.
pub struct Stretcher {
    tempo: f64,
    input: Vec<f32>,
    /// Start of the next sequence without offset (frames, relative to `input[0]`).
    pos: f64,
    /// The `OVERLAP` frames right after the previous sequence (interleaved).
    tail: Vec<f32>,
    at_start: bool,
    /// The tail and the search region downmixed to one channel (left + right).
    tail_mono: Vec<f32>,
    mono: Vec<f32>,
}

impl Stretcher {
    pub fn new(tempo: f64) -> Self {
        Stretcher {
            tempo,
            input: Vec::new(),
            pos: 0.0,
            tail: Vec::with_capacity(OVERLAP * CHANNELS),
            at_start: true,
            tail_mono: Vec::with_capacity(OVERLAP),
            mono: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.input.clear();
        self.pos = 0.0;
        self.tail.clear();
        self.at_start = true;
    }

    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        loop {
            let frames = self.input.len() / CHANNELS;
            let p = self.pos as usize;
            if frames < p + SEEK + SEQUENCE {
                break;
            }
            let start = if self.at_start {
                // The first sequence has no crossfade: it continues seamlessly from the previous
                // audio (the passthrough path).
                output.extend_from_slice(
                    &self.input[p * CHANNELS..(p + SEQUENCE - OVERLAP) * CHANNELS],
                );
                p
            } else {
                let start = p + self.best_offset(p);
                let g = &self.input[start * CHANNELS..];
                for i in 0..OVERLAP {
                    let a = (i as f32 + 0.5) / OVERLAP as f32;
                    for c in 0..CHANNELS {
                        let j = i * CHANNELS + c;
                        output.push(self.tail[j] * (1.0 - a) + g[j] * a);
                    }
                }
                output.extend_from_slice(&g[OVERLAP * CHANNELS..(SEQUENCE - OVERLAP) * CHANNELS]);
                start
            };
            self.tail.clear();
            self.tail.extend_from_slice(
                &self.input[(start + SEQUENCE - OVERLAP) * CHANNELS..(start + SEQUENCE) * CHANNELS],
            );
            self.tail_mono.clear();
            self.tail_mono
                .extend(self.tail.chunks_exact(CHANNELS).map(|c| c[0] + c[1]));
            self.at_start = false;
            self.pos += self.tempo * (SEQUENCE - OVERLAP) as f64;
            let drop = (self.pos as usize).min(self.input.len() / CHANNELS);
            self.input.drain(..drop * CHANNELS);
            self.pos -= drop as f64;
        }
    }

    /// The offset in `[0, SEEK)` with the largest normalized cross-correlation with the tail (the
    /// two channels are summed).
    fn best_offset(&mut self, p: usize) -> usize {
        let n = SEEK + OVERLAP;
        self.mono.clear();
        self.mono.extend(
            self.input[p * CHANNELS..(p + n) * CHANNELS]
                .chunks_exact(CHANNELS)
                .map(|c| c[0] + c[1]),
        );
        let mut energy: f64 = self.mono[..OVERLAP].iter().map(|x| f64::from(x * x)).sum();
        let mut best = (0usize, f64::MIN);
        for d in 0..SEEK {
            let window = &self.mono[d..d + OVERLAP];
            let corr: f32 = window.iter().zip(&self.tail_mono).map(|(a, b)| a * b).sum();
            let value = f64::from(corr) / (energy + 1e-9).sqrt();
            if value > best.1 {
                best = (d, value);
            }
            let (out, inp) = (self.mono[d], self.mono[d + OVERLAP]);
            energy = (energy - f64::from(out * out) + f64::from(inp * inp)).max(0.0);
        }
        best.0
    }
}

/// The timescale stage: stretcher and/or transposer.
pub struct Timescale {
    stretcher: Option<Stretcher>,
    transposer: Option<Resampler>,
    /// Transpose first, then stretch (transpose ≤ 1).
    transpose_first: bool,
    temp: Vec<f32>,
}

impl Timescale {
    pub fn new(config: &TimescaleConfig) -> Self {
        let tempo = config.tempo();
        let stretcher = ((tempo - 1.0).abs() > 1e-9).then(|| Stretcher::new(tempo));
        let transpose = config.transpose();
        // The ratio is rounded in steps of 1/480: 48000·r → (n·100)/48000, phase count ≤ 480.
        let n = ((transpose * f64::from(TRANSPOSE_DENOM)).round() as u32).max(1);
        let transposer = (n != TRANSPOSE_DENOM).then(|| Resampler::new(n * 100, RATE));
        Timescale {
            stretcher,
            transposer,
            transpose_first: transpose <= 1.0,
            temp: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        if let Some(e) = &mut self.stretcher {
            e.reset();
        }
        if let Some(a) = &mut self.transposer {
            a.reset();
        }
    }

    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        match (&mut self.stretcher, &mut self.transposer) {
            (None, None) => output.extend_from_slice(input),
            (Some(e), None) => e.process(input, output),
            (None, Some(a)) => a.process(input, output),
            (Some(e), Some(a)) => {
                self.temp.clear();
                if self.transpose_first {
                    a.process(input, &mut self.temp);
                    e.process(&self.temp, output);
                } else {
                    e.process(input, &mut self.temp);
                    a.process(&self.temp, output);
                }
            }
        }
    }

    /// End of stream: pushes out the audio pending inside by feeding silence. Silence appended at
    /// the end: ~1 ms with transposition only, at most ~150 ms with stretching.
    pub fn drain(&mut self, output: &mut Vec<f32>) {
        let stretch = if self.stretcher.is_some() {
            2 * (SEEK + SEQUENCE)
        } else {
            0
        };
        let zeros = vec![0f32; (stretch + 64) * CHANNELS];
        self.process(&zeros, output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine, zero_crossing_hz};

    fn run(speed: f64, pitch: f64, rate: f64, input: &[f32]) -> Vec<f32> {
        let mut z = Timescale::new(&TimescaleConfig { speed, pitch, rate });
        let mut c = Vec::new();
        // In 20 ms pieces (as in the engine).
        for p in input.chunks(960 * CHANNELS) {
            z.process(p, &mut c);
        }
        c
    }

    fn duration_ratio(input: &[f32], output: &[f32]) -> f64 {
        output.len() as f64 / input.len() as f64
    }

    #[test]
    fn speed_shortens_without_changing_pitch() {
        let input = sine(440.0, 0.5, 5.0);
        let c = run(1.25, 1.0, 1.0, &input);
        let ratio = duration_ratio(&input, &c);
        // 1/1.25 apart from the delay (~75 ms of input).
        assert!((ratio - 0.8).abs() < 0.02, "duration ratio {ratio}");
        let hz = zero_crossing_hz(&c[48_000..]);
        assert!((hz / 440.0 - 1.0).abs() < 0.01, "frequency {hz}");
        // Stretching does not damage the amplitude (with a single sine the overlaps are in phase).
        let g = amplitude(&c[48_000..c.len() - 9600], 440.0);
        assert!((g - 0.5).abs() < 0.03, "amplitude {g}");
    }

    #[test]
    fn slowing_down_lengthens() {
        let input = sine(440.0, 0.5, 3.0);
        let c = run(0.8, 1.0, 1.0, &input);
        let ratio = duration_ratio(&input, &c);
        assert!((ratio - 1.25).abs() < 0.03, "duration ratio {ratio}");
        let hz = zero_crossing_hz(&c[48_000..]);
        assert!((hz / 440.0 - 1.0).abs() < 0.01, "frequency {hz}");
    }

    #[test]
    fn pitch_raises_without_changing_duration() {
        let input = sine(440.0, 0.5, 5.0);
        let c = run(1.0, 1.25, 1.0, &input);
        let ratio = duration_ratio(&input, &c);
        assert!((ratio - 1.0).abs() < 0.02, "duration ratio {ratio}");
        let hz = zero_crossing_hz(&c[48_000..]);
        assert!((hz / 550.0 - 1.0).abs() < 0.01, "frequency {hz}");
    }

    #[test]
    fn nightcore_and_vaporwave_like_resampling() {
        for (k, expected_duration) in [(1.25, 0.8), (0.85, 1.0 / 0.85)] {
            let input = sine(1000.0, 0.5, 4.0);
            let c = run(k, k, 1.0, &input);
            let ratio = duration_ratio(&input, &c);
            // Pure transposition: the delay is only that of the filter (a few samples).
            assert!(
                (ratio - expected_duration).abs() < 0.002,
                "{k}: duration ratio {ratio}"
            );
            let hz = zero_crossing_hz(&c[9600..]);
            assert!(
                (hz / (1000.0 * k) - 1.0).abs() < 0.002,
                "{k}: frequency {hz}"
            );
            let g = amplitude(&c[9600..c.len() - 9600], 1000.0 * k);
            assert!((g - 0.5).abs() < 0.01, "{k}: amplitude {g}");
        }
    }

    #[test]
    fn rate_behaves_like_speed() {
        // rate 1.25: pitch and duration together (same as nightcore).
        let input = sine(1000.0, 0.5, 2.0);
        let c = run(1.0, 1.0, 1.25, &input);
        assert!((duration_ratio(&input, &c) - 0.8).abs() < 0.002);
        assert!((zero_crossing_hz(&c[9600..]) / 1250.0 - 1.0).abs() < 0.002);
    }

    #[test]
    fn drain_outputs_remaining_audio() {
        let input = sine(440.0, 0.5, 1.0);
        let mut z = Timescale::new(&TimescaleConfig {
            speed: 1.25,
            pitch: 1.0,
            rate: 1.0,
        });
        let mut c = Vec::new();
        z.process(&input, &mut c);
        let before = c.len();
        z.drain(&mut c);
        // All the input came out: at least 1 s / 1.25.
        assert!(c.len() > before);
        assert!(
            c.len() as f64 >= input.len() as f64 / 1.25 - 2.0,
            "{}",
            c.len()
        );
    }
}
