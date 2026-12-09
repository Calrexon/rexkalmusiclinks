//! Filter chain: 48 kHz two-channel `f32` PCM → filtered PCM (timescale changes the output
//! amount). The state is kept between frames.
//!
//! **The order is as in Lavalink.** `FilterChain.buildChain` builds the list (volume, equalizer,
//! karaoke, timescale, tremolo, vibrato, distortion, rotation, channelMix, lowPass) with each
//! filter writing into the previous one, and reverses it; so the audio flows in the order
//! **lowPass → channelMix → rotation → distortion → vibrato → tremolo → timescale → karaoke →
//! equalizer → volume**. Ours is the same. The filters before the timescale keep the number of
//! samples and work in place; karaoke, equalizer and the `volume` filter work on the timescale's
//! output. The player's `volume` (0–1000) comes after this (at the output of the chain in
//! Lavaplayer); it is in `path.rs`.
//!
//! The effects beyond Lavalink ([`super::ambience`]) come after the equalizer and before the
//! `volume` filter, in the order **highPass → chorus → flanger → phaser → echo → reverb →
//! compressor** (the space after the tone, the compressor last so it evens out what they add).

use super::ambience::{Compressor, Echo, HighPass, Modulation, Phaser, Reverb};
use super::config::FilterConfig;
use super::effects::{self, Karaoke, LowPass, Tremolo, Vibrato};
use super::equalizer::Equalizer;
use super::rotation::Rotation;
use super::timescale::Timescale;

pub struct PcmChain {
    config: FilterConfig,
    low_pass: Option<LowPass>,
    rotation: Option<Rotation>,
    vibrato: Option<Vibrato>,
    tremolo: Option<Tremolo>,
    timescale: Option<Timescale>,
    karaoke: Option<Karaoke>,
    equalizer: Option<Equalizer>,
    high_pass: Option<HighPass>,
    chorus: Option<Modulation>,
    flanger: Option<Modulation>,
    phaser: Option<Phaser>,
    echo: Option<Echo>,
    reverb: Option<Reverb>,
    compressor: Option<Compressor>,
    temp: Vec<f32>,
}

impl PcmChain {
    pub fn new(config: &FilterConfig) -> Self {
        PcmChain {
            low_pass: config.low_pass.map(LowPass::new),
            rotation: (config.rotation_hz != 0.0).then(|| Rotation::new(config.rotation_hz)),
            vibrato: config.vibrato.map(|w| Vibrato::new(w.frequency, w.depth)),
            tremolo: config.tremolo.map(|w| Tremolo::new(w.frequency, w.depth)),
            karaoke: config.karaoke.as_ref().map(Karaoke::new),
            timescale: config
                .timescale
                .is_active()
                .then(|| Timescale::new(&config.timescale)),
            equalizer: config
                .equalizer_active()
                .then(|| Equalizer::new(&config.equalizer)),
            high_pass: config.high_pass.map(HighPass::new),
            chorus: config.chorus.as_ref().map(Modulation::chorus),
            flanger: config.flanger.as_ref().map(Modulation::flanger),
            phaser: config.phaser.as_ref().map(Phaser::new),
            echo: config.echo.as_ref().map(Echo::new),
            reverb: config.reverb.as_ref().map(Reverb::new),
            compressor: config.compressor.as_ref().map(Compressor::new),
            config: config.clone(),
            temp: Vec::new(),
        }
    }

    pub fn config(&self) -> &FilterConfig {
        &self.config
    }

    /// Rebuilds the chain if the config changed (Lavalink also rebuilds the chain on every
    /// `filters`; the few tens of ms pending inside the timescale are dropped).
    pub fn update(&mut self, config: &FilterConfig) {
        if *config != self.config {
            *self = PcmChain::new(config);
        }
    }

    /// Seeking (Lavaplayer `seekPerformed`): the equalizer and timescale history is dropped and
    /// the low-pass starts again from the next sample; the rotation, tremolo and vibrato phases
    /// and the karaoke filter continue (as in lavadsp). The echo, reverb and modulation delay
    /// lines are emptied (the tail of the old position does not play at the new one).
    pub fn reset(&mut self) {
        if let Some(h) = &mut self.high_pass {
            h.reset();
        }
        for m in [&mut self.chorus, &mut self.flanger].into_iter().flatten() {
            m.reset();
        }
        if let Some(p) = &mut self.phaser {
            p.reset();
        }
        if let Some(e) = &mut self.echo {
            e.reset();
        }
        if let Some(r) = &mut self.reverb {
            r.reset();
        }
        if let Some(c) = &mut self.compressor {
            c.reset();
        }
        if let Some(l) = &mut self.low_pass {
            l.reset();
        }
        if let Some(z) = &mut self.timescale {
            z.reset();
        }
        if let Some(e) = &mut self.equalizer {
            e.reset();
        }
    }

    /// Filters `input` and appends it to `output`.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        let start = output.len();
        if self.has_first_stage() {
            self.temp.clear();
            self.temp.extend_from_slice(input);
            let mut pcm = std::mem::take(&mut self.temp);
            self.first_stage(&mut pcm);
            match &mut self.timescale {
                Some(z) => z.process(&pcm, output),
                None => output.extend_from_slice(&pcm),
            }
            self.temp = pcm;
        } else {
            match &mut self.timescale {
                Some(z) => z.process(input, output),
                None => output.extend_from_slice(input),
            }
        }
        self.last_stage(&mut output[start..]);
    }

    fn has_first_stage(&self) -> bool {
        self.low_pass.is_some()
            || self.config.channel_mix.is_some()
            || self.rotation.is_some()
            || self.config.distortion.is_some()
            || self.vibrato.is_some()
            || self.tremolo.is_some()
    }

    /// Before the timescale, in Lavalink's order.
    fn first_stage(&mut self, pcm: &mut [f32]) {
        if let Some(l) = &mut self.low_pass {
            l.process(pcm);
        }
        if let Some(c) = &self.config.channel_mix {
            effects::channel_mix(c, pcm);
        }
        if let Some(r) = &mut self.rotation {
            r.process(pcm);
        }
        if let Some(d) = &self.config.distortion {
            effects::distortion(d, pcm);
        }
        if let Some(v) = &mut self.vibrato {
            v.process(pcm);
        }
        if let Some(t) = &mut self.tremolo {
            t.process(pcm);
        }
    }

    /// End of stream: flushes what is pending in the timescale.
    pub fn drain(&mut self, output: &mut Vec<f32>) {
        let start = output.len();
        if let Some(z) = &mut self.timescale {
            z.drain(output);
        }
        self.last_stage(&mut output[start..]);
    }

    fn last_stage(&mut self, pcm: &mut [f32]) {
        if let Some(k) = &mut self.karaoke {
            k.process(pcm);
        }
        if let Some(e) = &mut self.equalizer {
            e.process(pcm);
        }
        if let Some(h) = &mut self.high_pass {
            h.process(pcm);
        }
        for m in [&mut self.chorus, &mut self.flanger].into_iter().flatten() {
            m.process(pcm);
        }
        if let Some(p) = &mut self.phaser {
            p.process(pcm);
        }
        if let Some(e) = &mut self.echo {
            e.process(pcm);
        }
        if let Some(r) = &mut self.reverb {
            r.process(pcm);
        }
        if let Some(c) = &mut self.compressor {
            c.process(pcm);
        }
        if self.config.volume_active() {
            for x in pcm {
                *x *= self.config.volume;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::config::TimescaleConfig;
    use crate::filter::testing::{amplitude, sine};

    #[test]
    fn empty_config_leaves_audio_alone() {
        let mut z = PcmChain::new(&FilterConfig::default());
        let input = sine(440.0, 0.5, 0.1);
        let mut c = Vec::new();
        z.process(&input, &mut c);
        assert_eq!(c, input);
    }

    #[test]
    fn volume_filter_and_order() {
        // volume 0.5 + bassboost: equalizer clipping comes before volume (Lavalink order).
        let mut a = FilterConfig {
            volume: 0.5,
            ..FilterConfig::default()
        };
        a.equalizer[8] = 1.0; // 1 kHz ×5 → clipped (±1), then ×0.5.
        let mut z = PcmChain::new(&a);
        let mut c = Vec::new();
        z.process(&sine(1000.0, 0.5, 0.5), &mut c);
        let peak = c.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!((peak - 0.5).abs() < 1e-6, "peak {peak}");
    }

    #[test]
    fn rebuilt_when_config_changes() {
        let mut z = PcmChain::new(&FilterConfig::default());
        let nightcore = FilterConfig {
            timescale: TimescaleConfig {
                speed: 1.25,
                pitch: 1.25,
                rate: 1.0,
            },
            ..FilterConfig::default()
        };
        z.update(&nightcore);
        let input = sine(1000.0, 0.5, 1.0);
        let mut c = Vec::new();
        z.process(&input, &mut c);
        assert!((c.len() as f64 / input.len() as f64 - 0.8).abs() < 0.002);
        assert!(amplitude(&c[4800..c.len() - 4800], 1250.0) > 0.45);
        z.update(&FilterConfig::default());
        c.clear();
        z.process(&input, &mut c);
        assert_eq!(c, input);
    }

    #[test]
    fn all_filters_together_in_pieces() {
        use crate::filter::config::{ChannelMixConfig, DistortionConfig, KaraokeConfig, Wave};
        let config = FilterConfig {
            low_pass: Some(5.0),
            channel_mix: Some(ChannelMixConfig {
                left_to_left: 0.8,
                left_to_right: 0.2,
                right_to_left: 0.2,
                right_to_right: 0.8,
            }),
            rotation_hz: 0.2,
            distortion: Some(DistortionConfig {
                sin_offset: 0.0,
                sin_scale: 1.0,
                cos_offset: 0.0,
                cos_scale: 1.0,
                tan_offset: 0.0,
                tan_scale: 1.0,
                offset: 0.0,
                scale: 2.0,
            }),
            vibrato: Some(Wave {
                frequency: 3.0,
                depth: 0.5,
            }),
            tremolo: Some(Wave {
                frequency: 4.0,
                depth: 0.5,
            }),
            timescale: TimescaleConfig {
                speed: 1.1,
                pitch: 1.0,
                rate: 1.0,
            },
            karaoke: Some(KaraokeConfig {
                level: 1.0,
                mono_level: 1.0,
                filter_band: 220.0,
                filter_width: 100.0,
            }),
            ..FilterConfig::default()
        };
        assert!(config.is_active());
        // Frame by frame (as the player feeds it) gives the same as one block.
        let input = sine(330.0, 0.5, 1.0);
        let mut whole = Vec::new();
        PcmChain::new(&config).process(&input, &mut whole);
        let mut pieces = Vec::new();
        let mut z = PcmChain::new(&config);
        for p in input.chunks(2 * 960) {
            z.process(p, &mut pieces);
        }
        assert_eq!(whole.len(), pieces.len());
        let worst = whole
            .iter()
            .zip(&pieces)
            .fold(0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(worst < 1e-4, "{worst}");
        assert!(whole.iter().all(|x| x.is_finite() && x.abs() <= 1.0 + 1e-6));
    }

    #[test]
    fn effects_in_pieces_and_reset() {
        use crate::filter::config::{EchoConfig, ModulationConfig, ReverbConfig};
        let config = FilterConfig {
            high_pass: Some(10.0),
            chorus: Some(ModulationConfig {
                rate: 1.0,
                depth: 0.5,
                delay_ms: 20.0,
                feedback: 0.2,
                mix: 0.4,
            }),
            echo: Some(EchoConfig {
                delay_ms: 120.0,
                feedback: 0.3,
                mix: 0.3,
            }),
            reverb: Some(ReverbConfig {
                room_size: 0.7,
                damping: 0.4,
                width: 1.0,
                wet: 0.4,
                dry: 0.6,
            }),
            ..FilterConfig::default()
        };
        let input = sine(440.0, 0.5, 1.0);
        let mut whole = Vec::new();
        PcmChain::new(&config).process(&input, &mut whole);
        let mut pieces = Vec::new();
        let mut z = PcmChain::new(&config);
        for p in input.chunks(2 * 960) {
            z.process(p, &mut pieces);
        }
        assert_eq!(whole, pieces);
        // After a seek, silence in gives silence out at once (no tail from before).
        z.reset();
        let mut after = Vec::new();
        z.process(&vec![0.0; 2 * 960], &mut after);
        assert!(after.iter().all(|x| *x == 0.0));
    }
}
