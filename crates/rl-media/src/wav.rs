//! WAV (RIFF WAVE) with PCM samples: the header (chunks walked up to `fmt ` and `data`, so
//! `LIST` or other chunks before the audio are skipped) and samples → `f32`.
//!
//! Encodings: integer PCM of 8, 16, 24 or 32 bits and IEEE float of 32 or 64 bits, plain or in
//! `WAVE_FORMAT_EXTENSIBLE`. Anything else (ADPCM, µ-law, …) is refused by name.

/// What the header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFormat {
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
    pub float: bool,
    /// Bytes per frame (all channels of one sample).
    pub block_align: u16,
    /// Where the samples start in the file.
    pub data_start: u64,
    /// Bytes of samples; `None` when the writer did not know it (a stream: 0 or 0xFFFFFFFF).
    pub data_len: Option<u64>,
    /// `WAVE_FORMAT_EXTENSIBLE`'s speakers (one bit each; the channels come in bit order);
    /// 0 when not given.
    pub channel_mask: u32,
}

impl WavFormat {
    pub fn duration_ms(&self) -> Option<u64> {
        let frames = self.data_len? / u64::from(self.block_align);
        Some(frames * 1000 / u64::from(self.rate))
    }

    /// The byte position of `ms` (on a frame boundary).
    pub fn position(&self, ms: u64) -> u64 {
        let frame = ms * u64::from(self.rate) / 1000;
        let mut p = self.data_start + frame * u64::from(self.block_align);
        if let Some(n) = self.data_len {
            p = p.min(self.data_start + n);
        }
        p
    }

    /// The time of byte position `pos`.
    pub fn time_at(&self, pos: u64) -> u64 {
        let frames = pos.saturating_sub(self.data_start) / u64::from(self.block_align);
        frames * 1000 / u64::from(self.rate)
    }
}

/// Largest header accepted before the samples (chunks such as `LIST` or embedded pictures).
pub const MAX_HEADER: usize = 1024 * 1024;

const PCM: u16 = 1;
const FLOAT: u16 = 3;
const EXTENSIBLE: u16 = 0xFFFE;

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// The header from the start of the file. `Ok(None)`: more bytes are needed (the `data`
/// chunk not reached yet). `Err`: not WAV, or an encoding that is not supported.
pub fn parse_header(b: &[u8]) -> Result<Option<WavFormat>, String> {
    if b.len() < 12 {
        return Ok(None);
    }
    if &b[0..4] == b"RF64" || &b[0..4] == b"BW64" {
        return Err("RF64 WAV is not supported".into());
    }
    if &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let mut fmt: Option<(u16, u16, u32, u16, u16, u32)> = None;
    let mut i = 12usize;
    loop {
        if i + 8 > b.len() {
            if b.len() >= MAX_HEADER {
                return Err("no audio data in the first 1 MB of the WAV file".into());
            }
            return Ok(None);
        }
        let id = &b[i..i + 4];
        let len = u32le(b, i + 4) as usize;
        let body = i + 8;
        if id == b"data" {
            let (tag, channels, rate, block_align, bits, channel_mask) =
                fmt.ok_or("the WAV file has no format chunk before its data")?;
            let float = tag == FLOAT;
            if !(tag == PCM || tag == FLOAT) {
                return Err(format!(
                    "WAV encoding {tag:#06x} is not supported (PCM only)"
                ));
            }
            let ok_bits = if float {
                matches!(bits, 32 | 64)
            } else {
                matches!(bits, 8 | 16 | 24 | 32)
            };
            if !ok_bits || channels == 0 || channels > 8 || rate == 0 {
                return Err(format!(
                    "WAV with {bits} bits, {channels} channels at {rate} Hz is not supported"
                ));
            }
            if u32::from(block_align) != u32::from(channels) * u32::from(bits / 8) {
                return Err("WAV block size does not match its format".into());
            }
            let data_len = (len != 0 && len != u32::MAX as usize).then_some(len as u64);
            return Ok(Some(WavFormat {
                rate,
                channels,
                bits,
                float,
                block_align,
                data_start: body as u64,
                data_len,
                channel_mask,
            }));
        }
        if id == b"fmt " {
            if len < 16 {
                return Err("WAV format chunk too short".into());
            }
            if body + len > b.len() {
                return Ok(None);
            }
            let mut tag = u16le(b, body);
            let channels = u16le(b, body + 2);
            let rate = u32le(b, body + 4);
            let block_align = u16le(b, body + 12);
            let bits = u16le(b, body + 14);
            let mut mask = 0;
            if tag == EXTENSIBLE {
                if len < 40 {
                    return Err("WAV extensible format chunk too short".into());
                }
                mask = u32le(b, body + 20);
                // The sub-format GUID starts with the format tag.
                tag = u16le(b, body + 24);
            }
            fmt = Some((tag, channels, rate, block_align, bits, mask));
        }
        // Chunks are padded to an even size.
        i = body
            .checked_add(len + (len & 1))
            .ok_or("WAV chunk size overflows")?;
        if i > MAX_HEADER {
            return Err("no audio data in the first 1 MB of the WAV file".into());
        }
    }
}

/// Whole frames of `bytes` → interleaved `f32` in -1..1 (appended to `out`). Returns the bytes
/// used (a partial frame at the end is left).
pub fn decode(f: &WavFormat, bytes: &[u8], out: &mut Vec<f32>) -> usize {
    let used = bytes.len() / usize::from(f.block_align) * usize::from(f.block_align);
    let b = &bytes[..used];
    match (f.float, f.bits) {
        (false, 8) => out.extend(b.iter().map(|&x| (f32::from(x) - 128.0) / 128.0)),
        (false, 16) => out.extend(
            b.chunks_exact(2)
                .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32_768.0),
        ),
        (false, 24) => out.extend(
            b.chunks_exact(3)
                .map(|c| (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f32 / 8_388_608.0),
        ),
        (false, 32) => out.extend(
            b.chunks_exact(4)
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0),
        ),
        (true, 32) => out.extend(
            b.chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        ),
        (true, 64) => {
            out.extend(b.chunks_exact(8).map(|c| {
                f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32
            }))
        }
        _ => {}
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(
        tag: u16,
        channels: u16,
        rate: u32,
        bits: u16,
        extra: &[u8],
        data_len: u32,
    ) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        v.extend_from_slice(extra);
        let fmt_len: u32 = if tag == EXTENSIBLE { 40 } else { 16 };
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&fmt_len.to_le_bytes());
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        let align = channels * bits / 8;
        v.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        v.extend_from_slice(&align.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        if tag == EXTENSIBLE {
            v.extend_from_slice(&22u16.to_le_bytes());
            v.extend_from_slice(&bits.to_le_bytes());
            v.extend_from_slice(&3u32.to_le_bytes());
            v.extend_from_slice(&PCM.to_le_bytes());
            v.extend_from_slice(&[0; 14]);
        }
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_len.to_le_bytes());
        v
    }

    #[test]
    fn headers() {
        // A LIST chunk (odd length, padded) before fmt; data length known.
        let mut list = b"LIST".to_vec();
        list.extend_from_slice(&5u32.to_le_bytes());
        list.extend_from_slice(b"abcde\0");
        let h = header(PCM, 2, 44_100, 16, &list, 176_400);
        let f = parse_header(&h).unwrap().unwrap();
        assert_eq!(
            (f.rate, f.channels, f.bits, f.float),
            (44_100, 2, 16, false)
        );
        assert_eq!(f.data_start, h.len() as u64);
        assert_eq!(f.duration_ms(), Some(1000));
        assert_eq!(f.position(500), f.data_start + 88_200);
        assert_eq!(f.time_at(f.data_start + 88_200), 500);
        // Cut short: more bytes needed, not an error.
        assert_eq!(parse_header(&h[..h.len() - 3]).unwrap(), None);
        // Extensible, streamed (no length).
        let f = parse_header(&header(EXTENSIBLE, 1, 48_000, 24, &[], u32::MAX))
            .unwrap()
            .unwrap();
        assert_eq!((f.bits, f.data_len), (24, None));
        // Refused by name.
        let e = parse_header(&header(2, 2, 44_100, 4, &[], 100)).unwrap_err();
        assert!(e.contains("not supported"), "{e}");
        assert!(parse_header(b"RIFF\0\0\0\0AVI LIST").is_err());
        // A huge chunk size does not overflow or allocate.
        let mut bad = b"RIFF\0\0\0\0WAVEjunk".to_vec();
        bad.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_header(&bad).is_err());
    }

    #[test]
    fn samples() {
        let f = |bits, float| WavFormat {
            rate: 8_000,
            channels: 1,
            bits,
            float,
            block_align: bits / 8,
            data_start: 0,
            data_len: None,
            channel_mask: 0,
        };
        let mut out = Vec::new();
        assert_eq!(
            decode(&f(16, false), &[0x00, 0x80, 0xFF, 0x7F, 0x01], &mut out),
            4
        );
        assert_eq!(out, vec![-1.0, 32_767.0 / 32_768.0]);
        out.clear();
        decode(
            &f(24, false),
            &[0x00, 0x00, 0x80, 0xFF, 0xFF, 0x7F],
            &mut out,
        );
        assert_eq!(out[0], -1.0);
        assert!((out[1] - 1.0).abs() < 1e-6);
        out.clear();
        decode(&f(8, false), &[0, 128, 255], &mut out);
        assert_eq!(out[..2], [-1.0, 0.0]);
        out.clear();
        decode(&f(32, true), &0.25f32.to_le_bytes(), &mut out);
        assert_eq!(out, vec![0.25]);
    }
}
