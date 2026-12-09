//! MP3 decoder (our own code; ISO/IEC 11172-3 MPEG-1 Layer III): Bandcamp's and SoundCloud's
//! MP3 streams. Only the standard tables come from open source (Symphonia, MPL-2.0; see
//! `tables.rs`).
//!
//! Chain per frame: header → side information → main data from the bit reservoir → per granule
//! and channel scalefactors + Huffman → requantization → joint stereo → reorder / alias
//! reduction → IMDCT + overlap → polyphase synthesis. Output: two-channel interleaved `f32`
//! (mono is duplicated), 1152 samples per channel per frame. MPEG-2/2.5 (LSF) is not decoded.

pub mod header;
pub mod hybrid;
pub mod layer3;
pub mod synth;
#[allow(clippy::all)]
pub mod tables;

pub use header::{FRAME_SAMPLES, FrameReader, Header, Xing, xing};

use crate::aac_decoder::bit::BitReader;
use layer3::{LINES, Scalefactors};
use synth::Synthesis;

/// The bit reservoir reaches at most 511 bytes back; a little more is kept.
const RESERVOIR: usize = 4096;

pub struct Mp3Decoder {
    reservoir: Vec<u8>,
    overlap: Box<[[[f32; 18]; 32]; 2]>,
    synthesis: Box<[Synthesis; 2]>,
    pcm: Vec<f32>,
    sample_rate: u32,
    /// Granule channels that could not be decoded (corrupt data), for diagnostics.
    pub damaged: u64,
}

impl Default for Mp3Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Mp3Decoder {
    pub fn new() -> Self {
        Mp3Decoder {
            reservoir: Vec::new(),
            overlap: Box::new([[[0.0; 18]; 32]; 2]),
            synthesis: Box::default(),
            pcm: Vec::new(),
            sample_rate: 0,
            damaged: 0,
        }
    }

    /// Of the last decoded frame (0 before the first).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Seeking: forget the reservoir and the filter state.
    pub fn reset(&mut self) {
        self.reservoir.clear();
        *self.overlap = [[[0.0; 18]; 32]; 2];
        *self.synthesis = Default::default();
    }

    /// PCM of the last `decode` call (two-channel, interleaved).
    pub fn last_pcm(&self) -> &[f32] {
        &self.pcm
    }

    /// Decodes one whole frame (from [`FrameReader`]). A frame whose bit reservoir is not
    /// available (the first frames after a seek) gives silence.
    pub fn decode(&mut self, frame: &[u8]) -> Result<&[f32], String> {
        let h = header::parse(frame).map_err(|e| format!("MP3 header: {e:?}"))?;
        self.sample_rate = h.sample_rate;
        let channels = h.channels();
        let side_start = h.side_info_start();
        let side_end = side_start + h.side_info_len();
        if frame.len() < side_end {
            return Err("MP3: frame shorter than its side information".into());
        }
        let side = layer3::read_side_info(&frame[side_start..side_end], channels)?;
        let data = &frame[side_end..];
        let begin = side.main_data_begin;
        let available = begin <= self.reservoir.len();
        let mut main = Vec::new();
        if available {
            main.reserve(begin + data.len());
            main.extend_from_slice(&self.reservoir[self.reservoir.len() - begin..]);
            main.extend_from_slice(data);
        }
        self.reservoir.extend_from_slice(data);
        if self.reservoir.len() > RESERVOIR {
            let extra = self.reservoir.len() - RESERVOIR;
            self.reservoir.drain(..extra);
        }
        self.pcm.clear();
        self.pcm.resize(FRAME_SAMPLES * 2, 0.0);
        if !available {
            return Ok(&self.pcm);
        }

        let mut q = [0i32; LINES];
        let mut xr = Box::new([[0f32; LINES]; 2]);
        let mut previous = [Scalefactors::default(); 2];
        let mut slots = [[0f32; 32]; 18];
        let mut out = [0f32; 32];
        // Bit position of the current granule channel in the main data.
        let mut pos = 0usize;
        let total = main.len() * 8;
        for gr in 0..2 {
            let mut sf = [Scalefactors::default(); 2];
            for ch in 0..channels {
                let g = &side.granules[gr][ch];
                let end = pos + g.part2_3_length;
                let decoded = (|| -> Result<usize, String> {
                    if end > total {
                        return Err("MP3: part 2/3 runs past the main data".into());
                    }
                    let mut r = BitReader::limited(&main, end);
                    r.skip(pos)?;
                    sf[ch] =
                        layer3::read_scalefactors(&mut r, g, &side.scfsi[ch], gr, &previous[ch])?;
                    layer3::read_spectrum(&mut r, g, h.rate_index, end, &mut q)
                })();
                match decoded {
                    Ok(nonzero) => {
                        layer3::requantize(&q, nonzero, g, &sf[ch], h.rate_index, &mut xr[ch]);
                    }
                    Err(_) => {
                        self.damaged += 1;
                        xr[ch].fill(0.0);
                    }
                }
                pos = end;
            }
            if gr == 0 {
                previous = sf;
            }
            if channels == 2 {
                layer3::stereo(&h, &side.granules[gr][1], &sf[1], &mut xr);
            }
            for ch in 0..channels {
                let g = &side.granules[gr][ch];
                layer3::reorder(g, h.rate_index, &mut xr[ch]);
                layer3::antialias(g, &mut xr[ch]);
                hybrid::synthesize(g, &xr[ch], &mut self.overlap[ch], &mut slots);
                for (t, slot) in slots.iter().enumerate() {
                    self.synthesis[ch].slot(slot, &mut out);
                    let base = (gr * 576 + t * 32) * 2;
                    for (j, &v) in out.iter().enumerate() {
                        self.pcm[base + j * 2 + ch] = v;
                        if channels == 1 {
                            self.pcm[base + j * 2 + 1] = v;
                        }
                    }
                }
            }
        }
        Ok(&self.pcm)
    }
}

#[cfg(test)]
mod tests;
