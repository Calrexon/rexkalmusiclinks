//! The remaining Lavalink v4 filters: `lowPass`, `channelMix`, `distortion`, `vibrato`, `tremolo`
//! and `karaoke`. Each does what the lavadsp filter that Lavalink builds for it does (same
//! formulas, defaults and ranges), so a bot hears the same thing on both servers. lavadsp
//! (https://github.com/natanbc/lavadsp, Apache-2.0) was read for the behaviour; the code here is
//! our own. All work on 48 kHz two-channel interleaved `f32` PCM in place.

use super::config::{ChannelMixConfig, DistortionConfig, KaraokeConfig};
use super::{CHANNELS, RATE};

const TAU: f64 = 2.0 * std::f64::consts::PI;

/// `lowPass`: per channel `value += (x − value) / smoothing` (a one-pole smoother; lavadsp
/// `LowPassConverter`). The first sample after a start or a seek sets the value.
pub struct LowPass {
    smoothing: f32,
    value: [f32; CHANNELS],
    started: bool,
}

impl LowPass {
    pub fn new(smoothing: f32) -> Self {
        LowPass {
            smoothing,
            value: [0.0; CHANNELS],
            started: false,
        }
    }

    pub fn reset(&mut self) {
        self.started = false;
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        if !self.started && pcm.len() >= CHANNELS {
            self.value.copy_from_slice(&pcm[..CHANNELS]);
            self.started = true;
        }
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            for (x, v) in frame.iter_mut().zip(&mut self.value) {
                *v += (*x - *v) / self.smoothing;
                *x = *v;
            }
        }
    }
}

/// `channelMix`: `left = ltl·l + rtl·r`, `right = ltr·l + rtr·r`, each clamped to ±1.
pub fn channel_mix(c: &ChannelMixConfig, pcm: &mut [f32]) {
    for frame in pcm.chunks_exact_mut(CHANNELS) {
        let (l, r) = (frame[0], frame[1]);
        frame[0] = (c.left_to_left * l + c.right_to_left * r).clamp(-1.0, 1.0);
        frame[1] = (c.left_to_right * l + c.right_to_right * r).clamp(-1.0, 1.0);
    }
}

/// `distortion`: `offset + scale · (sinOffset + sin(x·sinScale)) · (cosOffset + cos(x·cosScale))
/// · (tanOffset + tan(x·tanScale))`, clamped to ±1 (all three functions on, as Lavalink builds it).
pub fn distortion(c: &DistortionConfig, pcm: &mut [f32]) {
    for x in pcm {
        let s = f64::from(*x);
        let sin = f64::from(c.sin_offset) + (s * f64::from(c.sin_scale)).sin();
        let cos = f64::from(c.cos_offset) + (s * f64::from(c.cos_scale)).cos();
        let tan = f64::from(c.tan_offset) + (s * f64::from(c.tan_scale)).tan();
        let y = f64::from(c.offset) + f64::from(c.scale) * sin * cos * tan;
        *x = (y as f32).clamp(-1.0, 1.0);
    }
}

/// `tremolo`: the volume swings between `1 − depth` and 1 at `frequency` Hz
/// (`gain = 1 − d + d·sin(phase)` with `d = depth / 2`, phase from 0).
pub struct Tremolo {
    half_depth: f64,
    step: f64,
    phase: f64,
}

impl Tremolo {
    pub fn new(frequency: f32, depth: f32) -> Self {
        Tremolo {
            half_depth: f64::from(depth) / 2.0,
            step: TAU * f64::from(frequency) / f64::from(RATE),
            phase: 0.0,
        }
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        let d = self.half_depth;
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let gain = (1.0 - d + d * self.phase.sin()) as f32;
            for x in frame {
                *x *= gain;
            }
            self.phase += self.step;
        }
        self.phase %= TAU;
    }
}

/// `vibrato`: the pitch wobbles at `frequency` Hz; a delay line read at
/// `lfo · depth · 2 ms + 3 samples` (`lfo = (sin(phase) + 1) / 2`) with 4-point Hermite
/// interpolation, as lavadsp `VibratoConverter`.
pub struct Vibrato {
    depth: f32,
    step: f64,
    phase: f64,
    /// Per channel: a ring of [`VIBRATO_SIZE`] samples plus the first [`MARGIN`] repeated at the
    /// end, so the interpolator can read 4 in a row.
    rings: [[f32; VIBRATO_SIZE + MARGIN]; CHANNELS],
    write: usize,
}

const BASE_DELAY: usize = (RATE as usize * 2) / 1000; // 2 ms
const VIBRATO_SIZE: usize = 2 * BASE_DELAY;
const MARGIN: usize = 3;
const EXTRA_DELAY: f32 = 3.0;

impl Vibrato {
    pub fn new(frequency: f32, depth: f32) -> Self {
        Vibrato {
            depth,
            step: TAU * f64::from(frequency) / f64::from(RATE),
            phase: 0.0,
            rings: [[0.0; VIBRATO_SIZE + MARGIN]; CHANNELS],
            write: 0,
        }
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let lfo = ((self.phase.sin() + 1.0) * 0.5) as f32;
            self.phase += self.step;
            if self.phase > TAU {
                self.phase -= TAU;
            }
            let delay = lfo * self.depth * BASE_DELAY as f32 + EXTRA_DELAY;
            let mut read = self.write as f32 - 1.0 - delay;
            while read < 0.0 {
                read += VIBRATO_SIZE as f32;
            }
            while read >= VIBRATO_SIZE as f32 {
                read -= VIBRATO_SIZE as f32;
            }
            let i = read as usize;
            let t = read - i as f32;
            for (x, ring) in frame.iter_mut().zip(&mut self.rings) {
                let out = hermite(t, &ring[i..i + 4]);
                ring[self.write] = *x;
                if self.write < MARGIN {
                    ring[VIBRATO_SIZE + self.write] = *x;
                }
                *x = out;
            }
            self.write += 1;
            if self.write == VIBRATO_SIZE {
                self.write = 0;
            }
        }
    }
}

/// 4-point, 3rd-order Hermite interpolation between `y[1]` and `y[2]` (x-form).
fn hermite(t: f32, y: &[f32]) -> f32 {
    let c1 = 0.5 * (y[2] - y[0]);
    let c2 = (y[0] - 2.5 * y[1]) + (2.0 * y[2] - 0.5 * y[3]);
    let c3 = 0.5 * (y[3] - y[0]) + 1.5 * (y[1] - y[2]);
    ((c3 * t + c2) * t + c1) * t + y[1]
}

/// `karaoke`: removes what is equal in both channels (usually the vocals) and puts back the
/// `filterBand` ± `filterWidth` Hz part of it (a resonator on the mono sum):
/// `left = l − r·level + y·monoLevel·level`, `right = r − l·level + y·monoLevel·level`.
pub struct Karaoke {
    level: f32,
    mono_level: f32,
    a: f32,
    b: f32,
    c: f32,
    y1: f32,
    y2: f32,
}

impl Karaoke {
    pub fn new(k: &KaraokeConfig) -> Self {
        let rate = f64::from(RATE);
        let c = (-TAU * f64::from(k.filter_width) / rate).exp() as f32;
        let b = (-4.0 * f64::from(c) / (1.0 + f64::from(c))
            * (TAU * f64::from(k.filter_band) / rate).cos()) as f32;
        let a = ((1.0 - f64::from(b) * f64::from(b) / (4.0 * f64::from(c))).sqrt()
            * (1.0 - f64::from(c))) as f32;
        Karaoke {
            level: k.level,
            mono_level: k.mono_level,
            a,
            b,
            c,
            y1: 0.0,
            y2: 0.0,
        }
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let (l, r) = (frame[0], frame[1]);
            let y = (self.a * ((l + r) / 2.0) - self.b * self.y1) - self.c * self.y2;
            self.y2 = self.y1;
            self.y1 = y;
            let o = y * self.mono_level * self.level;
            frame[0] = l - r * self.level + o;
            frame[1] = r - l * self.level + o;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine};

    fn stereo(left: &[f32], right: &[f32]) -> Vec<f32> {
        left.iter().zip(right).flat_map(|(l, r)| [*l, *r]).collect()
    }

    fn mono(v: &[f32]) -> Vec<f32> {
        v.iter().step_by(2).copied().collect()
    }

    #[test]
    fn low_pass_cuts_highs() {
        let mut f = LowPass::new(20.0);
        let mut low = sine(100.0, 0.5, 0.5);
        f.process(&mut low);
        let mut f = LowPass::new(20.0);
        let mut high = sine(8000.0, 0.5, 0.5);
        f.process(&mut high);
        assert!(amplitude(&low[4800..], 100.0) > 0.45);
        assert!(amplitude(&high[4800..], 8000.0) < 0.1);
    }

    #[test]
    fn channel_mix_mono_and_swap() {
        let mut v = vec![0.2, 0.6, -0.4, 0.0];
        let mono = ChannelMixConfig {
            left_to_left: 0.5,
            left_to_right: 0.5,
            right_to_left: 0.5,
            right_to_right: 0.5,
        };
        channel_mix(&mono, &mut v);
        assert_eq!(v, [0.4, 0.4, -0.2, -0.2]);
        let mut v = vec![0.2, 0.6];
        let swap = ChannelMixConfig {
            left_to_left: 0.0,
            left_to_right: 1.0,
            right_to_left: 1.0,
            right_to_right: 0.0,
        };
        channel_mix(&swap, &mut v);
        assert_eq!(v, [0.6, 0.2]);
    }

    #[test]
    fn distortion_formula() {
        let c = DistortionConfig {
            sin_offset: 0.0,
            sin_scale: 1.0,
            cos_offset: 0.0,
            cos_scale: 1.0,
            tan_offset: 0.0,
            tan_scale: 1.0,
            offset: 0.0,
            scale: 1.0,
        };
        // sin·cos·tan = sin².
        let mut v = vec![0.5f32, -0.5];
        distortion(&c, &mut v);
        let want = (0.5f64.sin().powi(2)) as f32;
        assert!((v[0] - want).abs() < 1e-6 && (v[1] - want).abs() < 1e-6);
        let loud = DistortionConfig { scale: 10.0, ..c };
        let mut v = vec![0.9f32];
        distortion(&loud, &mut v);
        assert_eq!(v, [1.0], "clamped");
    }

    #[test]
    fn tremolo_swings_between_one_minus_depth_and_one() {
        let mut t = Tremolo::new(4.0, 0.6);
        let mut v = vec![1f32; 48_000 * 2];
        for p in v.chunks_mut(2 * 960) {
            t.process(p);
        }
        let l = mono(&v);
        let (lo, hi) = l
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
        assert!(
            (lo - 0.4).abs() < 1e-3 && (hi - 1.0).abs() < 1e-3,
            "{lo} {hi}"
        );
        assert!((l[0] - 0.7).abs() < 1e-6, "starts in the middle");
    }

    #[test]
    fn vibrato_keeps_the_tone_and_moves_it() {
        let mut f = Vibrato::new(2.0, 1.0);
        let mut v = sine(1000.0, 0.5, 1.0);
        for p in v.chunks_mut(2 * 960) {
            f.process(p);
        }
        // The level stays; the 1 kHz tone spreads into sidebands (frequency modulation).
        let rms = (v[9600..].iter().map(|x| x * x).sum::<f32>() / (v.len() - 9600) as f32).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.01, "{rms}");
        let a = amplitude(&v[9600..], 1000.0);
        assert!(a < 0.45, "{a}");
        // Output is the input delayed by 3…99 samples: no sample is new.
        let mut f = Vibrato::new(2.0, 0.5);
        let mut imp = vec![0f32; 2 * 200];
        imp[0] = 1.0;
        imp[1] = 1.0;
        f.process(&mut imp);
        let first = mono(&imp).iter().position(|x| x.abs() > 1e-3).unwrap();
        assert!((3..=99).contains(&first), "{first}");
    }

    #[test]
    fn karaoke_removes_the_centre() {
        // The same signal in both channels (the "vocal") is removed outside the band; a signal
        // only on the left stays.
        let k = Karaoke::new(&KaraokeConfig {
            level: 1.0,
            mono_level: 1.0,
            filter_band: 220.0,
            filter_width: 100.0,
        });
        let mut f = k;
        let centre = mono(&sine(2000.0, 0.5, 0.5));
        let side = mono(&sine(700.0, 0.5, 0.5));
        let left: Vec<f32> = centre.iter().zip(&side).map(|(c, s)| c + s).collect();
        let mut v = stereo(&left, &centre);
        f.process(&mut v);
        assert!(amplitude(&v[4800..], 2000.0) < 0.02);
        assert!(amplitude(&v[4800..], 700.0) > 0.45);
    }
}
