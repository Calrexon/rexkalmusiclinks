//! PCM → 20 ms Opus packets, and the itag 18 chain: AAC frame → PCM → 48 kHz → Opus.
//! The encoder is libopus (§0); the framing and the chain are ours.

use opus::{Application, Bitrate, Channels, Encoder, Signal};

use crate::aac::AacDecoder;
use crate::resample::Resampler;

/// 20 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 960;
const CHANNELS: usize = 2;
/// Re-encoding bit rate (filters and the AAC path). 160 kbps: transparent for stereo music
/// with a small margin over the ~130-160 kbps of YouTube's own Opus (itag 251).
const BIT_RATE: i32 = 160_000;
/// libopus complexity (0–10, default 10). Measured on music at 160 kbps
/// (`examples/opus_complexity.rs`): 6 encodes ~44% faster than 10 (4.3 vs 7.6 ms per second
/// of audio) with the same SNR; below 7 libopus skips its tonality/bandwidth analysis, which
/// matters little at a fixed high bit rate with the signal type given.
const COMPLEXITY: i32 = 6;

/// [`COMPLEXITY`], or `RL_OPUS_COMPLEXITY` (0–10) from the environment (listening tests).
fn complexity() -> i32 {
    static C: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *C.get_or_init(|| {
        std::env::var("RL_OPUS_COMPLEXITY")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|c| (0..=10).contains(c))
            .unwrap_or(COMPLEXITY)
    })
}

pub struct OpusFramer {
    encoder: Encoder,
    pcm: Vec<f32>,
}

impl OpusFramer {
    pub fn new() -> Result<Self, String> {
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::Audio)
            .map_err(|e| format!("Opus encoder: {e}"))?;
        encoder
            .set_bitrate(Bitrate::Bits(BIT_RATE))
            .map_err(|e| format!("Opus bit rate: {e}"))?;
        encoder
            .set_signal(Signal::Music)
            .and_then(|()| encoder.set_complexity(complexity()))
            .map_err(|e| format!("Opus encoder settings: {e}"))?;
        Ok(OpusFramer {
            encoder,
            pcm: Vec::new(),
        })
    }

    /// Appends 48 kHz, two-channel interleaved PCM.
    pub fn push(&mut self, pcm: &[f32]) {
        self.pcm.extend_from_slice(pcm);
    }

    /// Number of pending frames (full 20 ms ones).
    pub fn ready(&self) -> usize {
        self.pcm.len() / (FRAME_SAMPLES * CHANNELS)
    }

    /// Pending samples (interleaved values, a partial frame included).
    pub fn pending(&self) -> usize {
        self.pcm.len()
    }

    /// The next 20 ms Opus packet.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        let n = FRAME_SAMPLES * CHANNELS;
        if self.pcm.len() < n {
            return Ok(None);
        }
        for x in &mut self.pcm[..n] {
            *x = x.clamp(-1.0, 1.0);
        }
        let p = self
            .encoder
            .encode_vec_float(&self.pcm[..n], 4000)
            .map_err(|e| format!("Opus encoding: {e}"))?;
        self.pcm.drain(..n);
        Ok(Some(p))
    }

    pub fn reset(&mut self) {
        self.pcm.clear();
        let _ = self.encoder.reset_state();
    }

    /// Drops the pending PCM (the encoder state stays).
    pub fn clear(&mut self) {
        self.pcm.clear();
    }

    /// Pads the last partial frame with silence to a full frame (end of stream).
    pub fn pad(&mut self) {
        let n = FRAME_SAMPLES * CHANNELS;
        let rest = self.pcm.len() % n;
        if rest != 0 {
            self.pcm.resize(self.pcm.len() + n - rest, 0.0);
        }
    }
}

/// 20 ms Opus packets from MP3 frames (Bandcamp, SoundCloud MP3): MP3 → PCM → 48 kHz → Opus.
pub struct Mp3ToOpus {
    mp3: crate::mp3::Mp3Decoder,
    /// Built at the first frame (the rate comes from the frame header).
    resampler: Option<(u32, Resampler)>,
    opus: OpusFramer,
    temp: Vec<f32>,
    /// 48 kHz samples to drop at the start (the part before the target when seeking).
    skip: usize,
}

impl Mp3ToOpus {
    pub fn new() -> Result<Self, String> {
        Ok(Mp3ToOpus {
            mp3: crate::mp3::Mp3Decoder::new(),
            resampler: None,
            opus: OpusFramer::new()?,
            temp: Vec::new(),
            skip: 0,
        })
    }

    /// Seeking: drop the history; swallow the first `skip_ms` of output.
    pub fn reset(&mut self, skip_ms: u64) {
        self.mp3.reset();
        if let Some((_, r)) = &mut self.resampler {
            r.reset();
        }
        self.opus.reset();
        self.skip = (skip_ms * 48) as usize;
    }

    /// One whole MP3 frame; the ready Opus packets are appended to `output`.
    pub fn feed(&mut self, frame: &[u8], output: &mut Vec<Vec<u8>>) -> Result<(), String> {
        self.mp3.decode(frame)?;
        let rate = self.mp3.sample_rate();
        let pcm = self.mp3.last_pcm();
        let resampler = match &mut self.resampler {
            Some((r, s)) if *r == rate => s,
            slot => &mut slot.insert((rate, Resampler::new(rate, 48_000))).1,
        };
        self.temp.clear();
        resampler.process(pcm, &mut self.temp);
        let mut start = 0;
        if self.skip > 0 {
            let n = (self.skip * CHANNELS).min(self.temp.len());
            start = n;
            self.skip -= n / CHANNELS;
        }
        self.opus.push(&self.temp[start..]);
        while let Some(p) = self.opus.next_frame()? {
            output.push(p);
        }
        Ok(())
    }
}

/// Highest input rate accepted from a decoder (and a ratio the resampler handles).
pub const MAX_PCM_RATE: u32 = 384_000;

/// Whether `rate` can be resampled to 48 kHz with a reasonable filter (an exact rational
/// ratio with a small numerator: every usual rate, not an odd one like 44,056 Hz).
pub fn rate_supported(rate: u32) -> bool {
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    (4_000..=MAX_PCM_RATE).contains(&rate) && 48_000 / gcd(rate, 48_000) <= 1_000
}

/// 20 ms Opus packets from decoded PCM of any rate and channel count (WAV, FLAC, Vorbis):
/// channels → stereo, rate → 48 kHz, then [`OpusFramer`].
pub struct PcmToOpus {
    rate: u32,
    channels: usize,
    resampler: Resampler,
    opus: OpusFramer,
    stereo: Vec<f32>,
    temp: Vec<f32>,
    /// 48 kHz samples to drop at the start (the part before the target when seeking).
    skip: usize,
    /// Per channel, its weights in left and right ([`mask_weights`]), and the gain after them.
    weights: Vec<(f32, f32)>,
    gain: f32,
}

impl PcmToOpus {
    pub fn new(rate: u32, channels: usize) -> Result<Self, String> {
        if !rate_supported(rate) {
            return Err(format!("sample rate {rate} Hz is not supported"));
        }
        if !(1..=8).contains(&channels) {
            return Err(format!("{channels} channels are not supported"));
        }
        let weights = mask_weights(default_mask(channels), channels).unwrap_or_default();
        Ok(PcmToOpus {
            rate,
            channels,
            resampler: Resampler::new(rate, 48_000),
            opus: OpusFramer::new()?,
            stereo: Vec::new(),
            temp: Vec::new(),
            skip: 0,
            gain: mix_gain(&weights),
            weights,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// A WAV file's speakers (`WAVE_FORMAT_EXTENSIBLE`), when they differ from the order its
    /// channel count usually has (e.g. 4.0: FL FR FC BC rather than quad). A mask naming fewer
    /// speakers than there are channels (0: not given) changes nothing.
    pub fn set_channel_mask(&mut self, mask: u32) {
        if let Some(w) = mask_weights(mask, self.channels) {
            self.gain = mix_gain(&w);
            self.weights = w;
        }
    }

    /// Seeking: drop the history; swallow the first `skip_ms` of output.
    pub fn reset(&mut self, skip_ms: u64) {
        self.resampler.reset();
        self.opus.reset();
        self.skip = usize::try_from(skip_ms.saturating_mul(48)).unwrap_or(usize::MAX);
    }

    /// What [`PcmToOpus::reset`] still has to swallow, in ms (to carry over to a new chain).
    pub fn pending_skip_ms(&self) -> u64 {
        (self.skip / 48) as u64
    }

    /// Interleaved samples (`channels` per frame, -1..1); the ready Opus packets are appended
    /// to `output`.
    pub fn feed(&mut self, pcm: &[f32], output: &mut Vec<Vec<u8>>) -> Result<(), String> {
        mix(
            pcm,
            self.channels,
            &self.weights,
            self.gain,
            &mut self.stereo,
        );
        self.temp.clear();
        self.resampler.process(&self.stereo, &mut self.temp);
        let mut start = 0;
        if self.skip > 0 {
            let n = (self.skip * CHANNELS).min(self.temp.len());
            start = n;
            self.skip -= n / CHANNELS;
        }
        self.opus.push(&self.temp[start..]);
        while let Some(p) = self.opus.next_frame()? {
            output.push(p);
        }
        Ok(())
    }

    /// End of the stream: the last partial frame, padded with silence.
    pub fn finish(&mut self, output: &mut Vec<Vec<u8>>) -> Result<(), String> {
        self.opus.pad();
        while let Some(p) = self.opus.next_frame()? {
            output.push(p);
        }
        Ok(())
    }
}

/// The speakers a channel count has when nothing says otherwise, as a `WAVE_FORMAT_EXTENSIBLE`
/// mask: the WAV/FLAC orders (Vorbis is reordered to them first).
///
/// | channels | order | mask |
/// |---|---|---|
/// | 1 | FC | 0x4 |
/// | 2 | FL FR | 0x3 |
/// | 3 | FL FR FC | 0x7 |
/// | 4 | FL FR BL BR (quad) | 0x33 |
/// | 5 | FL FR FC BL BR | 0x37 |
/// | 6 | FL FR FC LFE BL BR | 0x3F |
/// | 7 | FL FR FC LFE BC SL SR | 0x70F |
/// | 8 | FL FR FC LFE BL BR SL SR | 0x63F |
fn default_mask(channels: usize) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        3 => 0x7,
        4 => 0x33,
        5 => 0x37,
        6 => 0x3F,
        7 => 0x70F,
        _ => 0x63F,
    }
}

/// Per channel, (weight in left, weight in right) for the speakers of `mask` (a bit per
/// speaker, the channels in bit order; the LFE is left out). A mask naming more speakers than
/// there are channels gives the channels its lowest ones, as `WAVE_FORMAT_EXTENSIBLE` says;
/// `None` if it names fewer.
fn mask_weights(mask: u32, channels: usize) -> Option<Vec<(f32, f32)>> {
    const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
    if (mask.count_ones() as usize) < channels {
        return None;
    }
    let speakers = (0..32).filter(|b| mask & (1 << b) != 0).take(channels);
    Some(
        speakers
            .map(|b| match b {
                0 => (1.0, 0.0),                  // front left
                1 => (0.0, 1.0),                  // front right
                2 => (C, C),                      // front centre
                3 => (0.0, 0.0),                  // LFE
                4 | 6 | 9 | 12 | 15 => (C, 0.0),  // back, front-of-centre, side, top: left
                5 | 7 | 10 | 14 | 17 => (0.0, C), // the same on the right
                _ => (0.5, 0.5),                  // back centre, top centre, unnamed
            })
            .collect(),
    )
}

/// The gain after `weights` that keeps full-scale inputs from clipping.
fn mix_gain(weights: &[(f32, f32)]) -> f32 {
    let left: f32 = weights.iter().map(|w| w.0).sum();
    let right: f32 = weights.iter().map(|w| w.1).sum();
    1.0 / left.max(right).max(1.0)
}

/// Interleaved `channels` → interleaved stereo: mono is doubled, stereo kept, more channels
/// mixed with `weights` (per channel, its weight in left and right) and `gain`.
fn mix(pcm: &[f32], channels: usize, weights: &[(f32, f32)], gain: f32, out: &mut Vec<f32>) {
    out.clear();
    match channels {
        1 => return out.extend(pcm.iter().flat_map(|&x| [x, x])),
        2 => return out.extend_from_slice(pcm),
        _ => {}
    }
    for f in pcm.chunks_exact(channels) {
        let (mut l, mut r) = (0f32, 0f32);
        for (x, w) in f.iter().zip(weights) {
            l += x * w.0;
            r += x * w.1;
        }
        out.push(l * gain);
        out.push(r * gain);
    }
}

/// 20 ms Opus packets from AAC frames.
pub struct AacToOpus {
    aac: AacDecoder,
    resampler: Resampler,
    /// Input rate the resampler was built for (implicit SBR doubles the rate in the first frame).
    resampler_rate: u32,
    opus: OpusFramer,
    temp: Vec<f32>,
    /// 48 kHz samples to drop at the start (the part before the target when seeking).
    skip: usize,
}

impl AacToOpus {
    /// Output sample rate of the decoded AAC (after SBR for HE-AAC; with implicit SBR it is known
    /// after the first frame).
    pub fn aac_rate(&self) -> u32 {
        self.aac.sample_rate()
    }

    /// Is only the core decoded for HE-AAC (high band missing)? Always `false` with the SBR
    /// decoder.
    pub fn core_only(&self) -> bool {
        self.aac.core_only
    }

    pub fn new(asc: &[u8]) -> Result<Self, String> {
        let aac = AacDecoder::new(asc)?;
        let resampler = Resampler::new(aac.sample_rate(), 48_000);
        Ok(AacToOpus {
            resampler_rate: aac.sample_rate(),
            aac,
            resampler,
            opus: OpusFramer::new()?,
            temp: Vec::new(),
            skip: 0,
        })
    }

    /// Seeking: drop the history; swallow the first `skip_ms` of output (between the start of the
    /// AAC frame covering the target and the target).
    pub fn reset(&mut self, skip_ms: u64) {
        self.aac.reset();
        self.resampler.reset();
        self.opus.reset();
        self.skip = (skip_ms * 48) as usize;
    }

    /// One AAC frame; the ready Opus packets are appended to `output`.
    pub fn feed(&mut self, frame: &[u8], output: &mut Vec<Vec<u8>>) -> Result<(), String> {
        self.aac.decode(frame)?;
        if self.aac.sample_rate() != self.resampler_rate {
            // Implicit SBR turned on in the first frame: the output rate changed.
            self.resampler_rate = self.aac.sample_rate();
            self.resampler = Resampler::new(self.resampler_rate, 48_000);
        }
        self.temp.clear();
        self.resampler.process(self.aac.last_pcm(), &mut self.temp);
        let mut start = 0;
        if self.skip > 0 {
            let n = (self.skip * CHANNELS).min(self.temp.len());
            start = n;
            self.skip -= n / CHANNELS;
        }
        self.opus.push(&self.temp[start..]);
        while let Some(p) = self.opus.next_frame()? {
            output.push(p);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`mix`] with the default weights for the channel count.
    fn downmix(pcm: &[f32], channels: usize, out: &mut Vec<f32>) {
        let w = mask_weights(default_mask(channels), channels).unwrap();
        mix(pcm, channels, &w, mix_gain(&w), out);
    }
    use crate::mp4::{MoovLocation, SampleSplitter, find_moov, read_moov};

    #[test]
    fn pcm_to_opus_rates_and_channels() {
        assert!(rate_supported(44_100) && rate_supported(22_050) && rate_supported(8_000));
        assert!(rate_supported(96_000) && rate_supported(192_000) && rate_supported(11_025));
        assert!(!rate_supported(44_056) && !rate_supported(1_000) && !rate_supported(768_000));
        let mut down = Vec::new();
        downmix(&[0.5, -0.5], 1, &mut down);
        assert_eq!(down, vec![0.5, 0.5, -0.5, -0.5]);
        downmix(&[1.0, 1.0, 1.0, 1.0, 0.0, 0.0], 6, &mut down);
        assert!(down.iter().all(|x| *x <= 1.0), "{down:?}");
        // Quad: each back channel goes to its own side, none is lost.
        downmix(&[0.0, 0.0, 0.0, 1.0], 4, &mut down);
        assert!(down[0] == 0.0 && down[1] > 0.3, "{down:?}");
        // 6.1: the back centre to both sides, the right surround to the right.
        downmix(&[0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0], 7, &mut down);
        assert!(
            down[0] > 0.1 && (down[0] - down[1]).abs() < 1e-6,
            "{down:?}"
        );
        downmix(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0], 7, &mut down);
        assert!(down[0] == 0.0 && down[1] > 0.1, "{down:?}");
        // A WAV 4.0 (FL FR FC BC): the centre to both sides, not the left alone.
        let w = mask_weights(0x107, 4).unwrap();
        mix(&[0.0, 0.0, 1.0, 0.0], 4, &w, mix_gain(&w), &mut down);
        assert!(
            down[0] > 0.3 && (down[0] - down[1]).abs() < 1e-6,
            "{down:?}"
        );
        // A mask naming fewer speakers than channels is not used; more: its lowest ones (here
        // a 5.1 mask on 4 channels: FL FR FC LFE).
        assert!(mask_weights(0x3, 4).is_none());
        let w = mask_weights(0x3F, 4).unwrap();
        mix(&[0.0, 0.0, 1.0, 1.0], 4, &w, mix_gain(&w), &mut down);
        assert!(
            down[0] > 0.3 && (down[0] - down[1]).abs() < 1e-6,
            "{down:?}"
        );
        // The table per count is the default masks' weights.
        let mut p = PcmToOpus::new(48_000, 4).unwrap();
        p.set_channel_mask(0);
        assert_eq!(p.weights, mask_weights(0x33, 4).unwrap());
        p.set_channel_mask(0x107);
        assert_eq!(p.weights, mask_weights(0x107, 4).unwrap());
        // Every input at full scale: no clipping.
        for n in 3..=8 {
            downmix(&vec![1.0; n], n, &mut down);
            assert!(down.iter().all(|x| *x <= 1.0 + 1e-6), "{n}: {down:?}");
        }
        // One second of 44.1 kHz mono: 50 packets of 20 ms (the last one padded).
        let mut p = PcmToOpus::new(44_100, 1).unwrap();
        let tone: Vec<f32> = (0..44_100)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.3)
            .collect();
        let mut out = Vec::new();
        for c in tone.chunks(4096) {
            p.feed(c, &mut out).unwrap();
        }
        p.finish(&mut out).unwrap();
        assert!((49..=51).contains(&out.len()), "{}", out.len());
        assert!(PcmToOpus::new(44_100, 9).is_err());
    }

    #[test]
    fn mp4_to_opus() {
        let v: &[u8] = include_bytes!("../tests/data/mp4-front.mp4");
        let MoovLocation::Here { start, end } = find_moov(v).unwrap() else {
            panic!()
        };
        let b = read_moov(&v[start as usize..end as usize]).unwrap();
        let mut a = SampleSplitter::new(&b, 0);
        a.feed(&v[a.start() as usize..]);
        let mut z = AacToOpus::new(&b.asc).unwrap();
        let mut packets = Vec::new();
        while let Some((_, c)) = a.next_sample() {
            z.feed(&c, &mut packets).unwrap();
        }
        // 174 × 1024 samples @44.1 kHz ≈ 4.04 s → ~202 packets (the last partial frame is not
        // encoded).
        assert!((198..=203).contains(&packets.len()), "{}", packets.len());
        for p in &packets {
            assert_eq!(crate::ogg::packet_samples(p), Some(960));
        }
        // Decode the output: the audio is really there.
        let mut c = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        let mut power = 0f64;
        for p in &packets[20..] {
            let n = c.decode_float(p, &mut pcm, false).unwrap();
            power += pcm[..n * 2]
                .iter()
                .map(|&x| f64::from(x).powi(2))
                .sum::<f64>();
        }
        let rms = (power / ((packets.len() - 20) * 960 * 2) as f64).sqrt();
        assert!((0.17..0.25).contains(&rms), "{rms}");
    }

    #[test]
    fn skip_on_seek() {
        let mut z = OpusFramer::new().unwrap();
        z.push(&[0.0; 960 * 2 * 3]);
        assert_eq!(z.ready(), 3);
        assert!(z.next_frame().unwrap().is_some());
        z.reset();
        assert_eq!(z.ready(), 0);
        z.push(&[0.1; 10]);
        z.pad();
        assert_eq!(z.ready(), 1);
        z.pad();
        assert_eq!(z.ready(), 1);
        z.clear();
        assert_eq!(z.ready(), 0);
    }
}
