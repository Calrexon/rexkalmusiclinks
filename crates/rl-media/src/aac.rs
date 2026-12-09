//! AAC decoding (YouTube itag 18 fallback path): our own decoder (`aac_decoder`). It is set up
//! with the AudioSpecificConfig from MP4 and turns each AAC frame into two-channel, interleaved
//! `f32` PCM (mono is duplicated to two channels).
//!
//! HE-AAC (SBR): if the ASC signals SBR (explicit) or an SBR payload is seen in the first frame
//! (implicit), the output is twice the core rate (2048 samples per frame). PS (HE-AAC v2) is not
//! decoded: the mono SBR output is duplicated to two channels.

use crate::aac_decoder::sbr::{SbrDecoder, SbrDiag};
use crate::aac_decoder::{asc, lc::LcDecoder};

pub struct AacDecoder {
    lc: LcDecoder,
    sbr: Option<Box<SbrDecoder>>,
    core_rate: u32,
    /// No frame decoded yet (implicit SBR is only accepted in the first frame).
    first: bool,
    /// Old API: whether only the core of HE-AAC is decoded. Always `false` now with the SBR
    /// decoder.
    pub core_only: bool,
    sbr_output: Vec<Vec<f32>>,
    output: Vec<f32>,
}

impl AacDecoder {
    /// `asc`: the AudioSpecificConfig inside the MP4 `esds`.
    pub fn new(asc: &[u8]) -> Result<Self, String> {
        let a = asc::parse(asc).map_err(|e| {
            let hex: String = asc.iter().map(|b| format!("{b:02X}")).collect();
            format!("AAC: {e} (ASC {hex})")
        })?;
        let channels = usize::from(a.channels);
        let lc = LcDecoder::new(a.sample_rate, a.rate_index, channels)?;
        Ok(AacDecoder {
            lc,
            sbr: a.sbr_rate.map(|_| SbrDecoder::new(a.sample_rate)),
            core_rate: a.sample_rate,
            first: true,
            core_only: false,
            sbr_output: vec![Vec::with_capacity(2048); channels],
            output: Vec::with_capacity(4096),
        })
    }

    /// Output sample rate (twice the core if there is SBR). With implicit SBR it may change after
    /// the first frame.
    pub fn sample_rate(&self) -> u32 {
        match &self.sbr {
            Some(s) => s.sample_rate(),
            None => self.core_rate,
        }
    }

    /// Whether SBR is applied.
    pub fn has_sbr(&self) -> bool {
        self.sbr.is_some()
    }

    /// Drop the history when seeking.
    pub fn reset(&mut self) {
        self.lc.reset();
        if let Some(s) = &mut self.sbr {
            s.reset();
        }
    }

    /// `false`: in common PNS bands with M/S, separate noise per channel like ffmpeg (only for
    /// comparison with a reference; see `LcDecoder::correlated_noise`).
    pub fn set_correlated_noise(&mut self, on: bool) {
        self.lc.correlated_noise = on;
    }

    /// Diagnostics: per-channel AAC-LC info of the last frame (window sequence, TNS, PNS,
    /// intensity, M/S, pulse).
    pub fn lc_diag(&self) -> &[[u8; 6]] {
        &self.lc.diag
    }

    /// Diagnostics: SBR state of the last frame.
    pub fn sbr_diag(&self) -> Option<SbrDiag> {
        self.sbr.as_ref().map(|s| s.diag())
    }

    /// PCM of the last `decode` call (two-channel, interleaved).
    pub fn last_pcm(&self) -> &[f32] {
        &self.output
    }

    /// Decodes an AAC frame; the returned slice is two-channel interleaved PCM (1024 samples per
    /// frame, 2048 with SBR).
    pub fn decode(&mut self, frame: &[u8]) -> Result<&[f32], String> {
        self.lc.decode(frame)?;
        // Implicitly signalled HE-AAC: SBR is turned on when an SBR payload is seen in the first
        // frame.
        if self.first && self.sbr.is_none() && !self.lc.sbr.is_empty() {
            self.sbr = Some(SbrDecoder::new(self.core_rate));
        }
        self.first = false;
        self.output.clear();
        let channels: &[Vec<f32>] = match &mut self.sbr {
            Some(s) => {
                s.apply(self.lc.sbr.first(), &self.lc.output, &mut self.sbr_output);
                &self.sbr_output
            }
            None => &self.lc.output,
        };
        let l = &channels[0];
        let r = channels.get(1).unwrap_or(l);
        for i in 0..l.len() {
            self.output.push(l[i]);
            self.output.push(r[i]);
        }
        Ok(&self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn he_aac_rate() {
        // Seen in YouTube itag 18: SBR, 22.05 kHz core, 2 channels, extension 44.1 kHz.
        let z = AacDecoder::new(&[0x2B, 0x92, 0x08, 0x00]).unwrap();
        assert!(!z.core_only);
        assert!(z.has_sbr());
        assert_eq!(z.sample_rate(), 44_100);
        let z = AacDecoder::new(&[0x12, 0x10]).unwrap();
        assert!(!z.has_sbr());
        assert_eq!(z.sample_rate(), 44_100);
    }
}
