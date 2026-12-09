//! MPEG transport stream demuxer (ISO/IEC 13818-1) for live HLS (Twitch): the AAC audio of
//! the first ADTS stream, as raw AAC frames plus the AudioSpecificConfig built from the first ADTS
//! header (ISO/IEC 13818-7 §6.2). Video and metadata packets are skipped. The code is ours.
//!
//! Bytes may be fed in any pieces, segment after segment: the demuxer keeps its state (program
//! map, partial frame) across them.

use crate::adts::AdtsReader;

const PACKET: usize = 188;
const SYNC: u8 = 0x47;
/// `stream_type` of AAC in ADTS (13818-7).
const ADTS_AAC: u8 = 0x0F;
/// `stream_type` of AAC in LATM (14496-3), not decoded.
const LATM_AAC: u8 = 0x11;

#[derive(Default)]
pub struct TsDemuxer {
    buffer: Vec<u8>,
    pmt_pid: Option<u16>,
    audio_pid: Option<u16>,
    /// The program has audio, but not in a form we decode.
    unsupported: Option<&'static str>,
    /// The audio PES payload, split into ADTS frames.
    adts: AdtsReader,
    /// Inside the audio PES: has its header been skipped?
    in_pes: bool,
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// AudioSpecificConfig of the audio (once the first frame is seen).
    pub fn asc(&self) -> Option<&[u8]> {
        self.adts.asc()
    }

    /// Sample rate of the audio (0 before the first frame).
    pub fn sample_rate(&self) -> u32 {
        self.adts.sample_rate()
    }

    /// Why the stream's audio cannot be decoded, if that is the case.
    pub fn unsupported(&self) -> Option<&'static str> {
        self.unsupported
    }

    /// The next raw AAC frame.
    pub fn next_frame(&mut self) -> Option<Vec<u8>> {
        self.adts.next_frame()
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        let mut k = 0;
        while k + PACKET <= self.buffer.len() {
            // Resync: a packet starts with 0x47 and so does the next one (when it is there).
            let next_ok = self.buffer.get(k + PACKET).is_none_or(|&b| b == SYNC);
            if self.buffer[k] != SYNC || !next_ok {
                k += 1;
                continue;
            }
            let packet: [u8; PACKET] = self.buffer[k..k + PACKET].try_into().expect("188 bytes");
            self.packet(&packet);
            k += PACKET;
        }
        self.buffer.drain(..k);
    }

    fn packet(&mut self, p: &[u8; PACKET]) {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let start = p[1] & 0x40 != 0;
        let adaptation = (p[3] >> 4) & 3;
        if adaptation & 1 == 0 {
            return; // no payload
        }
        let mut k = 4;
        if adaptation & 2 != 0 {
            k += 1 + usize::from(p[4]);
        }
        if k >= PACKET {
            return;
        }
        let payload = &p[k..];
        if pid == 0 {
            if start {
                self.pat(payload);
            }
        } else if Some(pid) == self.pmt_pid {
            if start {
                self.pmt(payload);
            }
        } else if Some(pid) == self.audio_pid {
            self.audio(payload, start);
        }
    }

    /// The table after the pointer field: (section bytes up to the CRC).
    fn section(payload: &[u8]) -> Option<&[u8]> {
        let pointer = usize::from(*payload.first()?);
        let s = payload.get(1 + pointer..)?;
        let length = (usize::from(*s.get(1)? & 0x0F) << 8) | usize::from(*s.get(2)?);
        // Header (3) + length, minus the CRC (4).
        s.get(..(3 + length).checked_sub(4)?.min(s.len()))
    }

    fn pat(&mut self, payload: &[u8]) {
        let Some(s) = Self::section(payload) else {
            return;
        };
        let mut i = 8;
        while i + 4 <= s.len() {
            let program = (u16::from(s[i]) << 8) | u16::from(s[i + 1]);
            let pid = (u16::from(s[i + 2] & 0x1F) << 8) | u16::from(s[i + 3]);
            if program != 0 {
                self.pmt_pid = Some(pid);
                return;
            }
            i += 4;
        }
    }

    fn pmt(&mut self, payload: &[u8]) {
        let Some(s) = Self::section(payload) else {
            return;
        };
        if s.len() < 12 {
            return;
        }
        let info = (usize::from(s[10] & 0x0F) << 8) | usize::from(s[11]);
        let mut i = 12 + info;
        let mut found = None;
        while i + 5 <= s.len() {
            let kind = s[i];
            let pid = (u16::from(s[i + 1] & 0x1F) << 8) | u16::from(s[i + 2]);
            let es_info = (usize::from(s[i + 3] & 0x0F) << 8) | usize::from(s[i + 4]);
            match kind {
                ADTS_AAC if found.is_none() => found = Some(pid),
                LATM_AAC => {
                    self.unsupported.get_or_insert("AAC in LATM");
                }
                _ => {}
            }
            i += 5 + es_info;
        }
        if found.is_some() {
            if found != self.audio_pid {
                self.adts.clear_pending();
                self.in_pes = false;
            }
            self.audio_pid = found;
        }
    }

    fn audio(&mut self, payload: &[u8], start: bool) {
        let data = if start {
            // PES header: start code (3), stream id, length (2), flags (2), header length.
            if payload.len() < 9 || payload[..3] != [0, 0, 1] {
                self.in_pes = false;
                return;
            }
            let skip = 9 + usize::from(payload[8]);
            self.in_pes = true;
            payload.get(skip..).unwrap_or(&[])
        } else if self.in_pes {
            payload
        } else {
            return;
        };
        self.adts.feed(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEGMENTS: [&[u8]; 3] = [
        include_bytes!("../tests/data/live/seg0.ts"),
        include_bytes!("../tests/data/live/seg1.ts"),
        include_bytes!("../tests/data/live/seg2.ts"),
    ];

    fn frames(piece: usize) -> (TsDemuxer, Vec<Vec<u8>>) {
        let mut d = TsDemuxer::new();
        let mut v = Vec::new();
        for s in SEGMENTS {
            for p in s.chunks(piece) {
                d.feed(p);
                while let Some(f) = d.next_frame() {
                    v.push(f);
                }
            }
        }
        (d, v)
    }

    /// ffmpeg: 6 s of 160×90 H.264 + 48 kHz stereo AAC (440 / 660 Hz sines), HLS MPEG-TS with 2 s
    /// segments (see `tests/data/README.md`).
    #[test]
    fn aac_frames_and_config() {
        let (d, v) = frames(1 << 20);
        assert_eq!(d.sample_rate(), 48_000);
        assert_eq!(d.asc(), Some(&[0x11, 0x90][..]), "AAC-LC, 48 kHz, stereo");
        // 6 s / (1024 / 48000) ≈ 281 frames (+ priming).
        assert!((280..=290).contains(&v.len()), "{}", v.len());
        for piece in [1, 100, 188, 1000] {
            assert_eq!(frames(piece).1, v, "piece {piece}");
        }
        // The frames decode to the two tones.
        let mut dec = crate::aac::AacDecoder::new(d.asc().unwrap()).unwrap();
        let mut power = [0f64; 2];
        let mut n = 0;
        for f in &v[10..v.len() - 10] {
            let pcm = dec.decode(f).unwrap();
            for c in pcm.chunks(2) {
                power[0] += f64::from(c[0]).powi(2);
                power[1] += f64::from(c[1]).powi(2);
                n += 1;
            }
        }
        for p in power {
            let rms = (p / f64::from(n)).sqrt();
            // 0.3 / √2 ≈ 0.21, plus the 48 kbps encoder's error.
            assert!((0.19..0.25).contains(&rms), "{rms}");
        }
    }

    #[test]
    fn garbage_and_cuts_do_not_panic() {
        let mut d = TsDemuxer::new();
        d.feed(&[0x47; 1000]);
        d.feed(&SEGMENTS[0][..5000]);
        d.feed(&[1, 2, 3]);
        d.feed(&SEGMENTS[1][377..]);
        let mut bad = SEGMENTS[2].to_vec();
        for k in (0..bad.len()).step_by(97) {
            bad[k] ^= 0x33;
        }
        d.feed(&bad);
        while d.next_frame().is_some() {}
    }
}
