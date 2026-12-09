//! ADTS (ISO/IEC 13818-7 §6.2) reader: raw AAC frames plus the AudioSpecificConfig built from the
//! first header. Used for AAC inside MPEG-TS (live HLS) and for bare `.aac` files and internet
//! radio streams. Bytes may come in any pieces; junk between frames is skipped. The code is ours.

use std::collections::VecDeque;

/// Most bytes of unparsed data kept (a frame is at most 8191 bytes).
const MAX_PENDING: usize = 64 * 1024;

/// 13818-7 sample rates by `sampling_frequency_index`.
pub const RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// AudioSpecificConfig from an ADTS header: object type, rate index, channel configuration.
fn asc(header: &[u8]) -> Vec<u8> {
    let object = (header[2] >> 6) + 1;
    let rate = (header[2] >> 2) & 0x0F;
    let channels = ((header[2] & 1) << 2) | (header[3] >> 6);
    vec![
        (object << 3) | (rate >> 1),
        ((rate & 1) << 7) | (channels << 3),
    ]
}

/// Whether `h` starts with a plausible ADTS header (sync word, layer 0, a valid rate, a length
/// covering the header).
pub fn is_header(h: &[u8]) -> bool {
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return false;
    }
    let rate = usize::from((h[2] >> 2) & 0x0F);
    let length = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
    let header = if h[1] & 1 == 0 { 9 } else { 7 };
    rate < RATES.len() && length >= header
}

#[derive(Default)]
pub struct AdtsReader {
    pending: Vec<u8>,
    asc: Option<Vec<u8>>,
    sample_rate: u32,
    frames: VecDeque<Vec<u8>>,
}

impl AdtsReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// AudioSpecificConfig of the audio (once the first frame is seen).
    pub fn asc(&self) -> Option<&[u8]> {
        self.asc.as_deref()
    }

    /// Sample rate of the audio (0 before the first frame).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The next raw AAC frame.
    pub fn next_frame(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }

    /// Drops bytes not yet split into frames (a new stream starts).
    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.pending.extend_from_slice(data);
        let mut k = 0;
        while k + 7 <= self.pending.len() {
            let h = &self.pending[k..];
            if !is_header(h) {
                k += 1;
                continue;
            }
            let rate = usize::from((h[2] >> 2) & 0x0F);
            let length =
                (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
            let header = if h[1] & 1 == 0 { 9 } else { 7 };
            if k + length > self.pending.len() {
                break;
            }
            // One raw data block per frame (what encoders and IVS write); more are skipped.
            if h[6] & 3 == 0 {
                if self.asc.is_none() {
                    self.asc = Some(asc(h));
                    self.sample_rate = RATES[rate];
                }
                self.frames.push_back(h[header..length].to_vec());
            }
            k += length;
        }
        self.pending.drain(..k);
        if self.pending.len() > MAX_PENDING {
            self.pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 7-byte ADTS header (no CRC) for `payload` bytes: AAC-LC, 44.1 kHz, stereo.
    fn frame(payload: &[u8]) -> Vec<u8> {
        let len = 7 + payload.len();
        let mut h = vec![
            0xFF,
            0xF1,
            (1 << 6) | (4 << 2), // LC (object 2 → 1), rate index 4 (44.1 kHz), channel bit 0
            (2 << 6) | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1F,
            0xFC,
        ];
        h.extend_from_slice(payload);
        h
    }

    #[test]
    fn frames_in_pieces_with_junk() {
        let mut data = vec![0x00, 0x12, 0x34];
        data.extend(frame(&[1, 2, 3]));
        data.extend(frame(&[4, 5]));
        let mut r = AdtsReader::new();
        for b in data.chunks(2) {
            r.feed(b);
        }
        assert_eq!(r.next_frame(), Some(vec![1, 2, 3]));
        assert_eq!(r.next_frame(), Some(vec![4, 5]));
        assert_eq!(r.next_frame(), None);
        assert_eq!(r.sample_rate(), 44_100);
        assert_eq!(r.asc(), Some(&[0x12, 0x10][..]));
        assert!(is_header(&frame(&[0])));
        assert!(!is_header(b"ID3\x04\x00\x00\x00"));
    }
}
