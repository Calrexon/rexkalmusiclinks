//! Re-encoding path ([G] long path, merged with the volume in M9): Opus decode → filter chain →
//! player gain (volume 0–1000 × loudness normalization, ramped over a block) → peak limiter → 20
//! ms Opus encode.
//!
//! With no filters and the volume at 100 this path is **not used at all** (frames pass through
//! as is); the decision is the caller's. When switching from passthrough to this path, the
//! decoder and encoder are warmed up with the last few source packets: a cold Opus decoder sets
//! up the energy wrongly in the first frames (CELT predicts from the previous frame), and a cold
//! encoder gives a first packet disconnected from the previous audio — both are a click.

use opus::{Channels, Decoder};

use super::chain::PcmChain;
use super::config::FilterConfig;
use super::limiter::Limiter;
use super::{CHANNELS, RATE};
use crate::encode::{FRAME_SAMPLES, OpusFramer};

/// Player volume (0–1000) → linear gain.
pub fn volume_gain(level: u16) -> f32 {
    f32::from(level.min(1000)) / 100.0
}

pub struct FilterPath {
    /// Decoder, chain, encoder and buffers (~130 KB per player), built on first use: a player
    /// that only passes frames through never needs them.
    state: Option<Box<State>>,
    /// The player gain reached in the last block.
    gain: f32,
    open: bool,
}

struct State {
    decoder: Decoder,
    chain: PcmChain,
    limiter: Limiter,
    framer: OpusFramer,
    pcm: Vec<f32>,
    temp: Vec<f32>,
    /// While timescale is on: the chain's output before the player gain, the last
    /// [`DRY_FRAMES`] frames of it (for [`FilterPath::regain`]; ~150 KB). Not allocated
    /// otherwise, and given back when timescale is turned off.
    dry: std::collections::VecDeque<f32>,
}

/// Frames of [`State::dry`] kept: the send queue (15) + the frame being made + the warm-up.
pub const DRY_FRAMES: usize = 20;
/// Frames of the encoder warm-up before regained audio.
const REGAIN_WARMUP: usize = 3;

impl State {
    fn new() -> Result<Self, String> {
        Ok(State {
            decoder: Decoder::new(RATE, Channels::Stereo)
                .map_err(|e| format!("Opus decoder: {e}"))?,
            chain: PcmChain::new(&FilterConfig::default()),
            limiter: Limiter::new(),
            framer: OpusFramer::new()?,
            // The longest Opus packet is 120 ms.
            pcm: vec![0.0; FRAME_SAMPLES * CHANNELS * 6],
            temp: Vec::new(),
            dry: std::collections::VecDeque::new(),
        })
    }

    fn reset(&mut self) {
        let _ = self.decoder.reset_state();
        self.framer.reset();
        self.chain.reset();
        self.limiter.reset();
        self.dry.clear();
    }
}

impl FilterPath {
    /// Allocates nothing yet (see [`FilterPath::open`]).
    pub fn new() -> Result<Self, String> {
        Ok(FilterPath {
            state: None,
            gain: 1.0,
            open: false,
        })
    }

    fn state(&mut self) -> Result<&mut State, String> {
        if self.state.is_none() {
            self.state = Some(Box::new(State::new()?));
        }
        Ok(self.state.as_mut().expect("just created"))
    }

    /// Whether the path is in use (since the last `open`).
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The player gain reached in the last block (when going back to 100, the path must stay
    /// open until it reaches 1).
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    /// From passthrough to this path: the history is dropped, the decoder and encoder are warmed
    /// up with the `previous` packets (oldest first); their outputs are dropped.
    pub fn open<'a>(&mut self, previous: impl IntoIterator<Item = &'a [u8]>) -> Result<(), String> {
        let s = self.state()?;
        s.reset();
        for p in previous {
            if let Ok(n) = s.decoder.decode_float(p, &mut s.pcm, false) {
                s.framer.push(&s.pcm[..n * CHANNELS]);
                while let Ok(Some(_)) = s.framer.next_frame() {}
            }
        }
        s.framer.clear();
        self.open = true;
        Ok(())
    }

    /// Like [`Self::open`], on a stream the listener already hears at `level` (it was turned down
    /// inside the packets, see `celt_gain`): the warm-up audio is scaled too, so the encoder starts
    /// at the level the listener's decoder is at, and the player gain ramps on from `gain`
    /// (`level` without the filters' own volume, which the chain applies).
    pub fn open_at<'a>(
        &mut self,
        previous: impl IntoIterator<Item = &'a [u8]>,
        level: f32,
        gain: f32,
    ) -> Result<(), String> {
        let s = self.state()?;
        s.reset();
        for p in previous {
            if let Ok(n) = s.decoder.decode_float(p, &mut s.pcm, false) {
                for x in &mut s.pcm[..n * CHANNELS] {
                    *x *= level;
                }
                s.framer.push(&s.pcm[..n * CHANNELS]);
                while let Ok(Some(_)) = s.framer.next_frame() {}
            }
        }
        s.framer.clear();
        self.open = true;
        self.gain = gain;
        Ok(())
    }

    /// Before the first block after [`Self::open_at`]: the player gain the ramp starts from, when
    /// the filters' own volume changed in between (the listener's level is still the same).
    pub fn start_gain(&mut self, gain: f32) {
        self.gain = gain;
    }

    /// Closes the path because the volume is now changed inside the packets: the pending output
    /// is dropped and the gain is forgotten (the next opening says where it starts).
    pub fn hand_over(&mut self) {
        self.close();
        self.gain = 1.0;
    }

    /// Going back to passthrough: the pending output is dropped, and the memory of the kept
    /// timescale audio is given back ([`Self::open`] starts it again empty anyway).
    pub fn close(&mut self) {
        if let Some(s) = &mut self.state {
            s.framer.clear();
            s.chain.reset();
            s.limiter.reset();
            s.dry = std::collections::VecDeque::new();
        }
        self.open = false;
    }

    /// Seeking: the whole history is dropped (there are no packets to warm up with at the new
    /// position).
    pub fn reset(&mut self) {
        if let Some(s) = &mut self.state {
            s.reset();
        }
    }

    /// One source packet: decode, filter, apply `gain` (linear: the player volume, see
    /// [`volume_gain`], times the track's loudness normalization); the ready Opus frames are
    /// taken with [`Self::next_frame`] (0, 1 or several frames with timescale).
    pub fn feed(&mut self, packet: &[u8], config: &FilterConfig, gain: f32) -> Result<(), String> {
        let start = self.gain;
        let s = self.state()?;
        s.chain.update(config);
        let n = s
            .decoder
            .decode_float(packet, &mut s.pcm, false)
            .map_err(|e| format!("Opus decoding: {e}"))?;
        s.temp.clear();
        s.chain.process(&s.pcm[..n * CHANNELS], &mut s.temp);
        if config.timescale.is_active() {
            // Room for exactly `DRY_FRAMES` frames, made once; old samples go before new ones
            // come in, so it never grows past that.
            let keep = DRY_FRAMES * FRAME_SAMPLES * CHANNELS;
            if s.dry.capacity() < keep {
                s.dry.reserve_exact(keep - s.dry.len());
            }
            let new = &s.temp[s.temp.len().saturating_sub(keep)..];
            let extra = (s.dry.len() + new.len()).saturating_sub(keep);
            s.dry.drain(..extra);
            s.dry.extend(new);
        } else if s.dry.capacity() > 0 {
            // Timescale turned off: the memory goes back too.
            s.dry = std::collections::VecDeque::new();
        }
        let reached = apply_gain(&mut s.temp, start, gain);
        s.limiter.process(&mut s.temp);
        s.framer.push(&s.temp);
        self.gain = reached;
        Ok(())
    }

    /// End of stream: flush the audio pending in the chain, pad the last partial frame with
    /// silence.
    pub fn drain(&mut self, gain: f32) {
        let start = self.gain;
        let Some(s) = &mut self.state else {
            return;
        };
        s.temp.clear();
        s.dry.clear();
        s.chain.drain(&mut s.temp);
        let reached = apply_gain(&mut s.temp, start, gain);
        s.limiter.process(&mut s.temp);
        s.framer.push(&s.temp);
        s.framer.pad();
        self.gain = reached;
    }

    pub fn ready(&self) -> usize {
        self.state.as_ref().map_or(0, |s| s.framer.ready())
    }

    /// The last `frames` frames given out were dropped unheard: they are made again from the
    /// chain's output (kept while timescale is on), with the gain ramping from `from` (what the
    /// listener heard) to `to`, together with the audio still pending. The chain itself is not
    /// run again. The encoder is warmed up with the frames before them, at `from`. `false`
    /// (nothing changed) if that audio is not kept.
    pub fn regain(&mut self, frames: usize, from: f32, to: f32) -> bool {
        let Some(s) = self.state.as_mut().filter(|_| self.open) else {
            return false;
        };
        let frame = FRAME_SAMPLES * CHANNELS;
        let again = frames * frame + s.framer.pending();
        let need = again + REGAIN_WARMUP * frame;
        if s.dry.len() < need {
            return false;
        }
        let start = s.dry.len() - need;
        let warm: Vec<f32> = s
            .dry
            .range(start..start + REGAIN_WARMUP * frame)
            .map(|x| x * from)
            .collect();
        s.framer.reset();
        s.limiter.reset();
        let mut warm = warm;
        s.limiter.process(&mut warm);
        s.framer.push(&warm);
        while let Ok(Some(_)) = s.framer.next_frame() {}
        s.framer.clear();
        s.temp.clear();
        s.temp.extend(s.dry.range(s.dry.len() - again..));
        // The step over the first frame (as a volume change between two blocks), not spread
        // over everything made again.
        let first = frame.min(s.temp.len());
        let (step, rest) = s.temp.split_at_mut(first);
        let reached = apply_gain(step, from, to);
        apply_gain(rest, to, to);
        s.limiter.process(&mut s.temp);
        s.framer.push(&s.temp);
        self.gain = reached;
        true
    }

    /// The next 20 ms Opus packet.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        match &mut self.state {
            Some(s) => s.framer.next_frame(),
            None => Ok(None),
        }
    }
}

/// The gain is ramped from `start` to `target` over the block (so there is no click); returns
/// the gain reached. On an empty block (the timescale has not produced output yet) the ramp is
/// left for the next block.
fn apply_gain(pcm: &mut [f32], start: f32, target: f32) -> f32 {
    let frames = pcm.len() / CHANNELS;
    if frames == 0 {
        return start;
    }
    if start == 1.0 && target == 1.0 {
        return target;
    }
    for (i, pair) in pcm.chunks_exact_mut(CHANNELS).enumerate() {
        let k = start + (target - start) * (i + 1) as f32 / frames as f32;
        for o in pair {
            *o *= k;
        }
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::testing::{amplitude, sine};

    /// Encodes a sine to Opus as 20 ms packets.
    fn packets(hz: f64, seconds: f64) -> Vec<Vec<u8>> {
        let mut k = OpusFramer::new().unwrap();
        k.push(&sine(hz, 0.4, seconds));
        std::iter::from_fn(|| k.next_frame().unwrap()).collect()
    }

    fn decode(packets: &[Vec<u8>]) -> Vec<f32> {
        let mut c = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        let mut v = Vec::new();
        for p in packets {
            let n = c.decode_float(p, &mut pcm, false).unwrap();
            v.extend_from_slice(&pcm[..n * 2]);
        }
        v
    }

    /// 8D end to end (decode → rotation → encode → decode): stereo must survive re-encoding.
    /// At 0.125 Hz the sound is fully left at 2 s and back in the middle at 4 s.
    #[test]
    fn rotation_pans_after_reencoding() {
        let input = packets(440.0, 4.5);
        let config = FilterConfig {
            rotation_hz: 0.125,
            ..FilterConfig::default()
        };
        let mut y = FilterPath::new().unwrap();
        y.open([]).unwrap();
        let mut output = Vec::new();
        for p in &input {
            y.feed(p, &config, 1.0).unwrap();
            while let Some(c) = y.next_frame().unwrap() {
                output.push(c);
            }
        }
        let pcm = decode(&output);
        // Per-channel RMS over 0.2 s windows.
        let rms = |start_s: f64, ch: usize| {
            let a = (start_s * 48_000.0) as usize * 2;
            let b = a + 9_600 * 2;
            let v: Vec<f32> = pcm[a..b].iter().skip(ch).step_by(2).copied().collect();
            (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
        };
        let (l2, r2) = (rms(1.9, 0), rms(1.9, 1));
        let (l4, r4) = (rms(3.9, 0), rms(3.9, 1));
        assert!(l2 > 5.0 * r2, "at 2 s left {l2} right {r2}");
        assert!((l4 / r4 - 1.0).abs() < 0.3, "at 4 s left {l4} right {r4}");
    }

    #[test]
    fn volume_and_frame_count() {
        let input = packets(440.0, 2.0);
        let mut y = FilterPath::new().unwrap();
        y.open([]).unwrap();
        let mut output = Vec::new();
        for p in &input {
            y.feed(p, &FilterConfig::default(), 0.5).unwrap();
            while let Some(c) = y.next_frame().unwrap() {
                output.push(c);
            }
        }
        // No filter: one frame per frame.
        assert_eq!(output.len(), input.len());
        let a = amplitude(&decode(&input)[9600..], 440.0);
        let b = amplitude(&decode(&output)[9600..], 440.0);
        assert!((b / a - 0.5).abs() < 0.03, "ratio {}", b / a);
        assert_eq!(y.current_gain(), 0.5);
    }

    #[test]
    fn regain_makes_the_last_frames_again_at_the_new_gain() {
        let input = packets(440.0, 3.0);
        let mut config = FilterConfig::default();
        config.timescale.speed = 1.25;
        config.timescale.pitch = 1.25;
        let mut y = FilterPath::new().unwrap();
        y.open([]).unwrap();
        let mut output = Vec::new();
        for p in &input[..100] {
            y.feed(p, &config, 1.0).unwrap();
            while let Some(c) = y.next_frame().unwrap() {
                output.push(c);
            }
        }
        // More than is kept: refused.
        assert!(!y.regain(DRY_FRAMES, 1.0, 0.5));
        // The last 10 frames again, at half the level: the same number of frames comes out.
        output.truncate(output.len() - 10);
        assert!(y.regain(10, 1.0, 0.5));
        assert_eq!(y.current_gain(), 0.5);
        let mut again = 0;
        while let Some(c) = y.next_frame().unwrap() {
            output.push(c);
            again += 1;
        }
        assert_eq!(again, 10);
        for p in &input[100..] {
            y.feed(p, &config, 0.5).unwrap();
            while let Some(c) = y.next_frame().unwrap() {
                output.push(c);
            }
        }
        // Before: full level; the regained frames and after: half.
        let pcm = decode(&output);
        let n = output.len();
        let level = |a: usize, b: usize| amplitude(&pcm[a * 1920..b * 1920], 550.0);
        let (before, after) = (level(40, 60), level(n - 30, n - 5));
        assert!((after / before - 0.5).abs() < 0.05, "{before} -> {after}");
        // Without timescale nothing is kept.
        let mut z = FilterPath::new().unwrap();
        z.open([]).unwrap();
        for p in &input[..40] {
            z.feed(p, &FilterConfig::default(), 1.0).unwrap();
            while z.next_frame().unwrap().is_some() {}
        }
        assert!(!z.regain(1, 1.0, 0.5));
    }

    #[test]
    fn the_kept_audio_has_a_fixed_size_and_goes_with_timescale() {
        let input = packets(440.0, 2.0);
        let mut config = FilterConfig::default();
        config.timescale.speed = 1.25;
        config.timescale.pitch = 1.25;
        let mut y = FilterPath::new().unwrap();
        y.open([]).unwrap();
        let keep = DRY_FRAMES * FRAME_SAMPLES * CHANNELS;
        for p in &input[..60] {
            y.feed(p, &config, 1.0).unwrap();
            while y.next_frame().unwrap().is_some() {}
            let dry = &y.state.as_ref().unwrap().dry;
            assert!(dry.len() <= keep);
            // `reserve_exact` may round up a little, never to twice the size.
            assert!(dry.capacity() < keep + keep / 4, "{}", dry.capacity());
        }
        assert_eq!(y.state.as_ref().unwrap().dry.len(), keep);
        // Timescale off: the memory is given back.
        y.feed(&input[60], &FilterConfig::default(), 1.0).unwrap();
        assert_eq!(y.state.as_ref().unwrap().dry.capacity(), 0);
        // Also when the path is closed or handed over with timescale still on.
        for close in [
            FilterPath::close as fn(&mut FilterPath),
            FilterPath::hand_over,
        ] {
            y.open([]).unwrap();
            for p in &input[61..70] {
                y.feed(p, &config, 1.0).unwrap();
                while y.next_frame().unwrap().is_some() {}
            }
            assert!(y.state.as_ref().unwrap().dry.capacity() > 0);
            close(&mut y);
            assert_eq!(y.state.as_ref().unwrap().dry.capacity(), 0);
        }
    }

    #[test]
    fn nightcore_frame_count_and_drain() {
        let input = packets(440.0, 2.0);
        let mut config = FilterConfig::default();
        config.timescale.speed = 1.25;
        config.timescale.pitch = 1.25;
        let mut y = FilterPath::new().unwrap();
        y.open([]).unwrap();
        let mut output = 0usize;
        for p in &input {
            y.feed(p, &config, 1.0).unwrap();
            while y.next_frame().unwrap().is_some() {
                output += 1;
            }
        }
        y.drain(1.0);
        while y.next_frame().unwrap().is_some() {
            output += 1;
        }
        let expected = input.len() as f64 / 1.25;
        assert!(
            (output as f64 - expected).abs() <= 2.0,
            "{output} frames, expected {expected}"
        );
    }
}

/// Measurement: `cargo test -p rl-media --release -- --ignored --nocapture filter_measurement`.
#[cfg(test)]
mod measurement {
    use super::*;
    use crate::filter::testing::{amplitude, sine, zero_crossing_hz};
    use crate::filter::{TimescaleConfig, timescale::Timescale};
    use serde_json::json;
    use std::time::Instant;

    fn music() -> Vec<Vec<u8>> {
        let mut a = crate::webm::Parser::new();
        a.feed(include_bytes!("../../tests/data/webm-back.webm"));
        let single: Vec<Vec<u8>> =
            std::iter::from_fn(|| a.next_block().unwrap().map(|b| b.data)).collect();
        // Make it ~20 s.
        single.iter().cycle().take(1000).cloned().collect()
    }

    fn eq(bands: &[(usize, f64)]) -> serde_json::Value {
        (0..15)
            .map(|b| {
                let g = bands.iter().find(|(i, _)| *i == b).map_or(0.0, |(_, g)| *g);
                json!({"band": b, "gain": g})
            })
            .collect()
    }

    #[test]
    #[ignore]
    fn filter_measurement() {
        let packets = music();
        let configs = [
            ("volume 50 (re-encoding only)", json!({}), 50u16),
            ("8d", json!({"rotation": {"rotationHz": 0.125}}), 100),
            (
                "bassboost",
                json!({"equalizer": eq(&[(0, 0.25), (1, 0.25), (2, 0.2), (3, 0.15), (4, 0.1), (5, 0.05)])}),
                100,
            ),
            (
                "nightcore",
                json!({"equalizer": eq(&[(10, 0.1), (11, 0.15), (12, 0.2), (13, 0.15), (14, 0.1)]),
                       "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0}}),
                100,
            ),
            (
                "vaporwave",
                json!({"equalizer": eq(&[(0, 0.15), (1, 0.1), (2, 0.05), (10, -0.05), (11, -0.1),
                    (12, -0.15), (13, -0.2), (14, -0.25)]),
                       "timescale": {"speed": 0.85, "pitch": 0.85, "rate": 1.0}}),
                100,
            ),
            (
                "speed 1.25 (WSOLA)",
                json!({"timescale": {"speed": 1.25}}),
                100,
            ),
            (
                "pitch 1.25 (WSOLA + transpose)",
                json!({"timescale": {"pitch": 1.25}}),
                100,
            ),
        ];
        // Decoding-only measurement (for comparison).
        let mut c = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2 * 6];
        let t = Instant::now();
        for p in &packets {
            c.decode_float(p, &mut pcm, false).unwrap();
        }
        println!(
            "Opus decoding only: {:.1} µs/frame",
            t.elapsed().as_secs_f64() * 1e6 / packets.len() as f64
        );
        for (name, v, volume) in configs {
            let (config, _) = FilterConfig::parse(&v);
            let mut y = FilterPath::new().unwrap();
            y.open([]).unwrap();
            let mut output = 0usize;
            let t = Instant::now();
            for p in &packets {
                y.feed(p, &config, volume_gain(volume)).unwrap();
                while y.next_frame().unwrap().is_some() {
                    output += 1;
                }
            }
            let elapsed = t.elapsed().as_secs_f64();
            println!(
                "{name}: {} source → {output} output frames; {:.1} µs/output frame (decode+filter+encode)",
                packets.len(),
                elapsed * 1e6 / output as f64
            );
        }
        // Timescale accuracy (5 s sine).
        for (speed, pitch, rate, hz) in [
            (1.25, 1.0, 1.0, 440.0),
            (1.0, 1.25, 1.0, 440.0),
            (1.25, 1.25, 1.0, 1000.0),
            (0.85, 0.85, 1.0, 1000.0),
        ] {
            let input = sine(hz, 0.5, 5.0);
            let mut z = Timescale::new(&TimescaleConfig { speed, pitch, rate });
            let mut c = Vec::new();
            for p in input.chunks(1920) {
                z.process(p, &mut c);
            }
            let f = zero_crossing_hz(&c[48_000..]);
            println!(
                "timescale {speed}/{pitch}/{rate}: duration ×{:.4} (expected ×{:.4}), {hz} Hz → {f:.2} Hz \
                 (×{:.4}, expected ×{pitch}), amplitude {:.3}",
                c.len() as f64 / input.len() as f64,
                1.0 / (speed * rate),
                f / hz,
                amplitude(&c[48_000..c.len() - 9600], f)
            );
        }
    }
}
