//! Effects beyond Lavalink's filters, under the names NodeLink uses (`echo`, `reverb`, `chorus`,
//! `flanger`, `phaser`, `compressor`, `highPass`), so clients written for NodeLink work. Only the
//! names, units and ranges follow NodeLink; the code is our own, from public algorithms: the
//! reverb is Freeverb (Jezar at Dreampoint, public domain), the rest are textbook delay-line,
//! all-pass and envelope-follower forms. All work on 48 kHz two-channel interleaved `f32` PCM in
//! place and keep their state between calls (the result does not depend on how the audio is cut).

use super::config::{CompressorConfig, EchoConfig, ModulationConfig, PhaserConfig, ReverbConfig};
use super::{CHANNELS, RATE};

const TAU: f64 = 2.0 * std::f64::consts::PI;
const FS: f32 = RATE as f32;

/// Values this small in a feedback loop are set to 0, so a decaying tail ends in exact zeros
/// instead of subnormal floats (slow on x86).
#[inline]
fn flush(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0.0 } else { x }
}

/// A delay line read at a fractional distance (linear interpolation).
struct Delay {
    buffer: Vec<f32>,
    write: usize,
}

impl Delay {
    /// Room for `max` samples of delay.
    fn new(max: usize) -> Self {
        Delay {
            buffer: vec![0.0; max + 2],
            write: 0,
        }
    }

    fn clear(&mut self) {
        self.buffer.fill(0.0);
    }

    /// The sample written `delay` samples ago (≥ 1).
    fn read(&self, delay: f32) -> f32 {
        let n = self.buffer.len();
        let d = delay.clamp(1.0, (n - 2) as f32);
        let whole = d as usize;
        let frac = d - whole as f32;
        let a = self.buffer[(self.write + n - whole) % n];
        let b = self.buffer[(self.write + n - whole - 1) % n];
        a + (b - a) * frac
    }

    fn push(&mut self, x: f32) {
        self.buffer[self.write] = flush(x);
        self.write = (self.write + 1) % self.buffer.len();
    }
}

/// `echo`: one delay line per channel, `out = (1 − mix)·x + mix·d`, `d` fed back by `feedback`.
pub struct Echo {
    lines: [Delay; CHANNELS],
    delay: f32,
    feedback: f32,
    mix: f32,
}

impl Echo {
    pub fn new(c: &EchoConfig) -> Self {
        let delay = c.delay_ms / 1000.0 * FS;
        Echo {
            lines: [
                Delay::new(delay.ceil() as usize),
                Delay::new(delay.ceil() as usize),
            ],
            delay,
            feedback: c.feedback,
            mix: c.mix,
        }
    }

    pub fn reset(&mut self) {
        self.lines.iter_mut().for_each(Delay::clear);
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            for (x, line) in frame.iter_mut().zip(&mut self.lines) {
                let d = line.read(self.delay);
                line.push(*x + d * self.feedback);
                *x = *x * (1.0 - self.mix) + d * self.mix;
            }
        }
    }
}

/// Freeverb's tunings at 44.1 kHz (combs, all-passes; the right channel adds `SPREAD`).
const COMBS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASSES: [usize; 4] = [556, 441, 341, 225];
const SPREAD: usize = 23;
const FIXED_GAIN: f32 = 0.015;
const SCALE_DAMP: f32 = 0.4;
const SCALE_ROOM: f32 = 0.28;
const OFFSET_ROOM: f32 = 0.7;

fn scaled(samples: usize) -> usize {
    (samples as f64 * f64::from(RATE) / 44_100.0).round() as usize
}

/// Freeverb's lowpass-feedback comb.
struct Comb {
    buffer: Vec<f32>,
    index: usize,
    store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Comb {
            buffer: vec![0.0; len],
            index: 0,
            store: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.buffer[self.index];
        self.store = flush(out * (1.0 - damp) + self.store * damp);
        self.buffer[self.index] = flush(x + self.store * feedback);
        self.index = (self.index + 1) % self.buffer.len();
        out
    }
}

/// Freeverb's all-pass (Schroeder form, feedback 0.5).
struct Allpass {
    buffer: Vec<f32>,
    index: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Allpass {
            buffer: vec![0.0; len],
            index: 0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let b = self.buffer[self.index];
        self.buffer[self.index] = flush(x + b * 0.5);
        self.index = (self.index + 1) % self.buffer.len();
        b - x
    }
}

/// `reverb`: Freeverb. `roomSize` sets the comb feedback (0.7…0.98), `damping` the comb lowpass,
/// `width` the stereo spread; `out = dry·x + wet·reverb`.
pub struct Reverb {
    combs: [Vec<Comb>; CHANNELS],
    allpasses: [Vec<Allpass>; CHANNELS],
    feedback: f32,
    damp: f32,
    wet1: f32,
    wet2: f32,
    dry: f32,
}

impl Reverb {
    pub fn new(c: &ReverbConfig) -> Self {
        let side = |spread: usize| {
            (
                COMBS
                    .iter()
                    .map(|&n| Comb::new(scaled(n + spread)))
                    .collect(),
                ALLPASSES
                    .iter()
                    .map(|&n| Allpass::new(scaled(n + spread)))
                    .collect(),
            )
        };
        let (cl, al) = side(0);
        let (cr, ar) = side(SPREAD);
        // Freeverb's wet parameter times its output scaling (3); its default (1/3) gives 1, about
        // the loudness of the dry signal, so the level is used as it is.
        let wet = c.wet;
        Reverb {
            combs: [cl, cr],
            allpasses: [al, ar],
            feedback: c.room_size * SCALE_ROOM + OFFSET_ROOM,
            damp: c.damping * SCALE_DAMP,
            wet1: wet * (c.width / 2.0 + 0.5),
            wet2: wet * ((1.0 - c.width) / 2.0),
            dry: c.dry,
        }
    }

    pub fn reset(&mut self) {
        for c in self.combs.iter_mut().flatten() {
            c.buffer.fill(0.0);
            c.store = 0.0;
        }
        for a in self.allpasses.iter_mut().flatten() {
            a.buffer.fill(0.0);
        }
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let input = (frame[0] + frame[1]) * FIXED_GAIN;
            let mut out = [0f32; CHANNELS];
            for (ch, o) in out.iter_mut().enumerate() {
                let mut s = 0.0;
                for comb in &mut self.combs[ch] {
                    s += comb.process(input, self.feedback, self.damp);
                }
                for a in &mut self.allpasses[ch] {
                    s = a.process(s);
                }
                *o = s;
            }
            let (l, r) = (frame[0], frame[1]);
            frame[0] = out[0] * self.wet1 + out[1] * self.wet2 + l * self.dry;
            frame[1] = out[1] * self.wet1 + out[0] * self.wet2 + r * self.dry;
        }
    }
}

/// Sine oscillator; the right channel is a quarter turn ahead (a wider stereo image).
struct Lfo {
    phase: f64,
    step: f64,
}

impl Lfo {
    fn new(hz: f32) -> Self {
        Lfo {
            phase: 0.0,
            step: TAU * f64::from(hz) / f64::from(RATE),
        }
    }

    /// −1…1 for both channels, then one sample on.
    fn next(&mut self) -> [f32; CHANNELS] {
        let v = [
            self.phase.sin() as f32,
            (self.phase + TAU / 4.0).sin() as f32,
        ];
        self.phase = (self.phase + self.step) % TAU;
        v
    }
}

/// `chorus` and `flanger`: a delay swept by an LFO around a centre, `out = (1 − mix)·x + mix·d`,
/// `d` fed back by `feedback`. Chorus: centre `delay` ms (default 25), swing up to half of it.
/// Flanger: centre 2.5 ms, swing up to 2.4 ms.
pub struct Modulation {
    lines: [Delay; CHANNELS],
    lfo: Lfo,
    centre: f32,
    swing: f32,
    feedback: f32,
    mix: f32,
}

impl Modulation {
    pub fn chorus(c: &ModulationConfig) -> Self {
        let centre = c.delay_ms / 1000.0 * FS;
        Self::new(c, centre, centre * 0.5 * c.depth)
    }

    pub fn flanger(c: &ModulationConfig) -> Self {
        let centre = 0.0025 * FS;
        Self::new(c, centre, 0.0024 * FS * c.depth)
    }

    fn new(c: &ModulationConfig, centre: f32, swing: f32) -> Self {
        let max = (centre + swing).ceil() as usize + 2;
        Modulation {
            lines: [Delay::new(max), Delay::new(max)],
            lfo: Lfo::new(c.rate),
            centre,
            swing,
            feedback: c.feedback,
            mix: c.mix,
        }
    }

    pub fn reset(&mut self) {
        self.lines.iter_mut().for_each(Delay::clear);
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let lfo = self.lfo.next();
            for ((x, line), m) in frame.iter_mut().zip(&mut self.lines).zip(lfo) {
                let d = line.read(self.centre + self.swing * m);
                line.push(*x + d * self.feedback);
                *x = *x * (1.0 - self.mix) + d * self.mix;
            }
        }
    }
}

const PHASER_STEP: u32 = 16;

/// `phaser`: `stages` first-order all-passes whose corner sweeps between `minFrequency` and
/// `maxFrequency` (log scale) with the LFO; the last stage feeds back; mixed with the dry signal.
/// The all-pass coefficient follows the LFO every [`PHASER_STEP`] samples (the sweep is a few Hz
/// at most; per sample it cost four times as much).
pub struct Phaser {
    lfo: Lfo,
    coefficient: [f32; CHANNELS],
    count: u32,
    stages: usize,
    /// Per channel: each stage's previous input and output.
    state: [[(f32, f32); 12]; CHANNELS],
    last: [f32; CHANNELS],
    low: f32,
    ratio: f32,
    depth: f32,
    feedback: f32,
    mix: f32,
}

impl Phaser {
    pub fn new(c: &PhaserConfig) -> Self {
        Phaser {
            lfo: Lfo::new(c.rate),
            coefficient: [0.0; CHANNELS],
            count: 0,
            stages: c.stages,
            state: [[(0.0, 0.0); 12]; CHANNELS],
            last: [0.0; CHANNELS],
            low: c.min_frequency,
            ratio: c.max_frequency / c.min_frequency,
            depth: c.depth,
            feedback: c.feedback,
            mix: c.mix,
        }
    }

    pub fn reset(&mut self) {
        self.state = [[(0.0, 0.0); 12]; CHANNELS];
        self.last = [0.0; CHANNELS];
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let lfo = self.lfo.next();
            if self.count % PHASER_STEP == 0 {
                for (a, m) in self.coefficient.iter_mut().zip(lfo) {
                    // 0…1 sweep position, scaled by depth around the middle.
                    let pos = 0.5 + 0.5 * m * self.depth;
                    let hz = self.low * self.ratio.powf(pos);
                    let t = (std::f32::consts::PI * hz / FS).tan();
                    *a = (t - 1.0) / (t + 1.0);
                }
            }
            self.count = self.count.wrapping_add(1);
            let channels = frame
                .iter_mut()
                .zip(&self.coefficient)
                .zip(&mut self.state)
                .zip(&mut self.last);
            for (((x, &a), state), last) in channels {
                let mut s = *x + *last * self.feedback;
                for (px, py) in state.iter_mut().take(self.stages) {
                    let y = flush(a * s + *px - a * *py);
                    *px = s;
                    *py = y;
                    s = y;
                }
                *last = s;
                *x = *x * (1.0 - self.mix) + s * self.mix;
            }
        }
    }
}

/// `compressor`: a stereo-linked peak envelope (attack/release one-pole); above `threshold` dB
/// the level is reduced by `ratio`; then `gain` dB of make-up.
pub struct Compressor {
    envelope: f32,
    attack: f32,
    release: f32,
    threshold: f32,
    slope: f32,
    makeup: f32,
}

impl Compressor {
    pub fn new(c: &CompressorConfig) -> Self {
        let coefficient = |seconds: f32| (-1.0 / (seconds * FS)).exp();
        Compressor {
            envelope: 0.0,
            attack: coefficient(c.attack_s),
            release: coefficient(c.release_s),
            threshold: c.threshold_db,
            slope: 1.0 - 1.0 / c.ratio,
            makeup: 10f32.powf(c.makeup_db / 20.0),
        }
    }

    pub fn reset(&mut self) {
        self.envelope = 0.0;
    }

    pub fn process(&mut self, pcm: &mut [f32]) {
        for frame in pcm.chunks_exact_mut(CHANNELS) {
            let peak = frame[0].abs().max(frame[1].abs());
            let k = if peak > self.envelope {
                self.attack
            } else {
                self.release
            };
            self.envelope = flush(peak + (self.envelope - peak) * k);
            let level = 20.0 * self.envelope.max(1e-9).log10();
            let reduction = (level - self.threshold).max(0.0) * self.slope;
            let gain = 10f32.powf(-reduction / 20.0) * self.makeup;
            frame[0] *= gain;
            frame[1] *= gain;
        }
    }
}

/// `highPass`: what the `lowPass` with the same `smoothing` takes away, i.e.
/// `x − lowPass(x)` (one-pole; smoothing 20 cuts below about 380 Hz).
pub struct HighPass {
    smoothing: f32,
    value: [f32; CHANNELS],
    started: bool,
}

impl HighPass {
    pub fn new(smoothing: f32) -> Self {
        HighPass {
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
                *v = flush(*v + (*x - *v) / self.smoothing);
                *x -= *v;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine};

    fn impulse_then_silence(seconds: f64) -> Vec<f32> {
        let mut v = vec![0f32; (48_000.0 * seconds) as usize * 2];
        v[0] = 0.8;
        v[1] = 0.8;
        v
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    fn reverb(room: f32) -> Reverb {
        Reverb::new(&ReverbConfig {
            room_size: room,
            damping: 0.5,
            width: 1.0,
            wet: 0.5,
            dry: 0.5,
        })
    }

    #[test]
    fn reverb_rings_then_falls_silent() {
        let mut r = reverb(0.5);
        let mut v = impulse_then_silence(20.0);
        r.process(&mut v);
        // A tail after the dry impulse, longer in a bigger room.
        let tail = rms(&v[48_000 * 2 / 10..48_000 * 2]);
        assert!(tail > 1e-4, "{tail}");
        let mut big = reverb(1.0);
        let mut w = impulse_then_silence(2.0);
        big.process(&mut w);
        assert!(rms(&w[48_000..48_000 * 4]) > rms(&v[48_000..48_000 * 4]));
        // It ends in exact zeros (no subnormals left in the loops).
        assert!(v[v.len() - 48_000..].iter().all(|x| *x == 0.0));
        assert!(v.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn echo_repeats_after_the_delay() {
        let mut e = Echo::new(&EchoConfig {
            delay_ms: 100.0,
            feedback: 0.5,
            mix: 0.5,
        });
        let mut v = impulse_then_silence(1.0);
        e.process(&mut v);
        let at = |ms: usize| v[ms * 48 * 2];
        assert!((at(0) - 0.4).abs() < 1e-6);
        assert!((at(100) - 0.4).abs() < 1e-3, "{}", at(100));
        assert!((at(200) - 0.2).abs() < 1e-3, "{}", at(200));
        assert!(at(150).abs() < 1e-6);
    }

    #[test]
    fn modulation_keeps_level_and_is_cut_independent() {
        let c = ModulationConfig {
            rate: 1.5,
            depth: 0.6,
            delay_ms: 25.0,
            feedback: 0.3,
            mix: 0.5,
        };
        let input = sine(440.0, 0.5, 1.0);
        for make in [Modulation::chorus, Modulation::flanger] {
            let mut whole = input.clone();
            make(&c).process(&mut whole);
            let mut pieces = input.clone();
            let mut m = make(&c);
            for p in pieces.chunks_mut(2 * 960) {
                m.process(p);
            }
            assert_eq!(whole, pieces);
            assert!(whole.iter().all(|x| x.is_finite() && x.abs() < 1.5));
            assert!(rms(&whole[9600..]) > 0.15);
        }
    }

    #[test]
    fn phaser_notches_move() {
        let mut p = Phaser::new(&PhaserConfig {
            rate: 0.5,
            depth: 1.0,
            feedback: 0.5,
            mix: 0.5,
            stages: 6,
            min_frequency: 100.0,
            max_frequency: 2500.0,
        });
        let mut v = sine(800.0, 0.5, 2.0);
        p.process(&mut v);
        // The 800 Hz level changes as the notches sweep past it.
        let levels: Vec<f64> = v.chunks(2 * 4800).map(|c| amplitude(c, 800.0)).collect();
        let (lo, hi) = levels
            .iter()
            .fold((f64::MAX, 0f64), |(a, b), x| (a.min(*x), b.max(*x)));
        assert!(hi - lo > 0.1, "{lo} {hi}");
        assert!(v.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn compressor_turns_loud_parts_down() {
        let mut c = Compressor::new(&CompressorConfig {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_s: 0.005,
            release_s: 0.1,
            makeup_db: 0.0,
        });
        let mut loud = sine(440.0, 0.9, 1.0);
        c.process(&mut loud);
        // −0.9 dBFS peak, 19 dB over: about 14 dB less.
        let a = amplitude(&loud[48_000..], 440.0);
        assert!(a < 0.25 && a > 0.12, "{a}");
        let mut quiet = sine(440.0, 0.05, 1.0);
        Compressor::new(&CompressorConfig {
            threshold_db: -20.0,
            ratio: 4.0,
            attack_s: 0.005,
            release_s: 0.1,
            makeup_db: 0.0,
        })
        .process(&mut quiet);
        assert!((amplitude(&quiet[48_000..], 440.0) - 0.05).abs() < 0.002);
    }

    #[test]
    fn high_pass_keeps_highs_drops_lows() {
        let mut h = HighPass::new(20.0);
        let mut low = sine(60.0, 0.5, 1.0);
        h.process(&mut low);
        assert!(amplitude(&low[48_000..], 60.0) < 0.1);
        let mut h = HighPass::new(20.0);
        let mut high = sine(5000.0, 0.5, 1.0);
        h.process(&mut high);
        assert!(amplitude(&high[48_000..], 5000.0) > 0.45);
    }

    #[test]
    fn delay_buffers_follow_the_setting() {
        let e = Echo::new(&EchoConfig {
            delay_ms: 50.0,
            feedback: 0.0,
            mix: 0.5,
        });
        assert!(e.lines[0].buffer.len() < 2500);
    }
}
