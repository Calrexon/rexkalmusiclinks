//! MPEG audio frame header (ISO/IEC 11172-3 §2.4.1.3) and frame sync over a byte stream: ID3v2
//! tags are skipped, and a frame is only trusted when the next one follows it (no false syncs in
//! tags or garbage).

/// MPEG-1 Layer III bit rates (kbps) by index; 0 is "free format", 15 invalid.
const BITRATES: [u32; 16] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
];
const SAMPLE_RATES: [u32; 3] = [44_100, 48_000, 32_000];

/// Channel mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Stereo,
    JointStereo,
    DualChannel,
    Mono,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// 0, 1, 2: 44.1, 48, 32 kHz (index into the scalefactor band tables).
    pub rate_index: usize,
    pub sample_rate: u32,
    /// Bits per second.
    pub bitrate: u32,
    pub crc: bool,
    pub mode: Mode,
    /// Joint stereo: bit 1 M/S, bit 0 intensity.
    pub mode_extension: u8,
    /// Whole frame, header included.
    pub frame_len: usize,
}

impl Header {
    pub fn channels(&self) -> usize {
        if self.mode == Mode::Mono { 1 } else { 2 }
    }

    /// Side information length in bytes (MPEG-1).
    pub fn side_info_len(&self) -> usize {
        if self.mode == Mode::Mono { 17 } else { 32 }
    }

    /// Where the side information starts (after the header and the CRC).
    pub fn side_info_start(&self) -> usize {
        if self.crc { 6 } else { 4 }
    }

    /// Fields that stay the same over a stream (to recognise the next frame).
    fn same_stream(&self, o: &Header) -> bool {
        self.sample_rate == o.sample_rate && self.channels() == o.channels()
    }
}

/// Samples per channel in a frame (MPEG-1 Layer III).
pub const FRAME_SAMPLES: usize = 1152;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderError {
    /// Not a frame header.
    Invalid,
    /// A valid MPEG audio header we do not decode (MPEG-2/2.5, Layer I/II, free format).
    Unsupported(&'static str),
}

pub fn parse(b: &[u8]) -> Result<Header, HeaderError> {
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return Err(HeaderError::Invalid);
    }
    let version = (b[1] >> 3) & 3;
    let layer = (b[1] >> 1) & 3;
    let bitrate_index = usize::from(b[2] >> 4);
    let rate_index = usize::from((b[2] >> 2) & 3);
    if version == 1 || layer == 0 || bitrate_index == 15 || rate_index == 3 {
        return Err(HeaderError::Invalid);
    }
    if version != 3 {
        return Err(HeaderError::Unsupported("MPEG-2/2.5 audio"));
    }
    if layer != 1 {
        return Err(HeaderError::Unsupported("MPEG Layer I/II audio"));
    }
    if bitrate_index == 0 {
        return Err(HeaderError::Unsupported("free-format MP3"));
    }
    let bitrate = BITRATES[bitrate_index] * 1000;
    let sample_rate = SAMPLE_RATES[rate_index];
    let padding = usize::from((b[2] >> 1) & 1);
    let mode = match b[3] >> 6 {
        0 => Mode::Stereo,
        1 => Mode::JointStereo,
        2 => Mode::DualChannel,
        _ => Mode::Mono,
    };
    Ok(Header {
        rate_index,
        sample_rate,
        bitrate,
        crc: b[1] & 1 == 0,
        mode,
        mode_extension: (b[3] >> 4) & 3,
        frame_len: (144 * bitrate / sample_rate) as usize + padding,
    })
}

/// The Xing / Info header LAME writes into the first frame (a frame without audio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xing {
    /// Audio frames in the file.
    pub frames: Option<u32>,
    /// Bytes of audio (from the first frame).
    pub bytes: Option<u32>,
    /// Seek table: byte position (×bytes/256) at each percent of the duration.
    pub toc: Option<Vec<u8>>,
}

/// The Xing / Info header of `frame`, if it is one.
pub fn xing(frame: &[u8], h: &Header) -> Option<Xing> {
    let at = h.side_info_start() + h.side_info_len();
    let tag = frame.get(at..at + 8)?;
    if &tag[..4] != b"Xing" && &tag[..4] != b"Info" {
        return None;
    }
    let flags = u32::from_be_bytes(tag[4..8].try_into().ok()?);
    let mut k = at + 8;
    let mut word = |present: bool| -> Option<Option<u32>> {
        if !present {
            return Some(None);
        }
        let v = u32::from_be_bytes(frame.get(k..k + 4)?.try_into().ok()?);
        k += 4;
        Some(Some(v))
    };
    let frames = word(flags & 1 != 0)?;
    let bytes = word(flags & 2 != 0)?;
    let toc = if flags & 4 != 0 {
        Some(frame.get(k..k + 100)?.to_vec())
    } else {
        None
    };
    Some(Xing { frames, bytes, toc })
}

/// Length of an ID3v2 tag at the start of `b` (`None`: not a tag; `Some(None)`: need more bytes).
fn id3v2_len(b: &[u8]) -> Option<Option<usize>> {
    if b.len() < 3 {
        return if b"ID3".starts_with(b) {
            Some(None)
        } else {
            None
        };
    }
    if &b[..3] != b"ID3" {
        return None;
    }
    if b.len() < 10 {
        return Some(None);
    }
    let size = b[6..10]
        .iter()
        .fold(0usize, |n, &x| (n << 7) | usize::from(x & 0x7F));
    let footer = if b[5] & 0x10 != 0 { 10 } else { 0 };
    Some(Some(10 + size + footer))
}

/// Most bytes dropped in a row without finding a frame before giving up.
const MAX_GARBAGE: usize = 256 * 1024;

/// Splits a byte stream into whole MP3 frames.
#[derive(Default)]
pub struct FrameReader {
    buffer: Vec<u8>,
    /// Bytes still to drop (the rest of an ID3v2 tag).
    skip: usize,
    /// The previous frame (once in sync, frames follow each other back to back).
    last: Option<Header>,
    /// Only at the very start: a leading ID3v2 tag is expected there.
    started: bool,
    finished: bool,
    /// Bytes dropped since the last frame.
    garbage: usize,
    /// Stream position of `buffer[0]`.
    offset: u64,
    /// Stream position of the last frame returned.
    last_start: u64,
    /// A header of a format we do not decode was seen.
    unsupported: Option<&'static str>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reading from `offset` in the middle of a file (after a seek): no ID3v2 tag expected.
    pub fn starting_at(offset: u64) -> Self {
        FrameReader {
            offset,
            started: true,
            ..Self::default()
        }
    }

    /// Stream position where the last returned frame starts.
    pub fn last_start(&self) -> u64 {
        self.last_start
    }

    fn drop_front(&mut self, n: usize) {
        self.buffer.drain(..n);
        self.offset += n as u64;
    }

    pub fn feed(&mut self, data: &[u8]) {
        let data = if self.skip > 0 {
            let n = self.skip.min(data.len());
            self.skip -= n;
            self.offset += n as u64;
            &data[n..]
        } else {
            data
        };
        self.buffer.extend_from_slice(data);
    }

    /// No more data will come: the last frame may be taken without a following one.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// The next whole frame. `Ok(None)`: more data is needed (or the stream is over).
    pub fn next_frame(&mut self) -> Result<Option<(Header, Vec<u8>)>, String> {
        if !self.started {
            match id3v2_len(&self.buffer) {
                Some(None) if !self.finished => return Ok(None),
                Some(Some(n)) => {
                    let n2 = n.min(self.buffer.len());
                    self.drop_front(n2);
                    self.skip = n - n2;
                    if self.skip > 0 {
                        self.started = true;
                        return Ok(None);
                    }
                }
                _ => {}
            }
            self.started = true;
        }
        let mut i = 0;
        // Where a possible frame starts that needs more bytes to be judged.
        let mut wait_at = None;
        while i + 4 <= self.buffer.len() {
            let h = match parse(&self.buffer[i..]) {
                Ok(h) => h,
                Err(HeaderError::Unsupported(what)) => {
                    self.unsupported.get_or_insert(what);
                    i += 1;
                    continue;
                }
                Err(HeaderError::Invalid) => {
                    i += 1;
                    continue;
                }
            };
            let in_sync = i == 0 && self.last.is_some_and(|l| l.same_stream(&h));
            let end = i + h.frame_len;
            if !in_sync {
                // Trust it only if the next frame follows (or the stream ends right there).
                match self.buffer.get(end..end + 4) {
                    Some(next) => match parse(next) {
                        Ok(n) if n.same_stream(&h) => {}
                        _ => {
                            i += 1;
                            continue;
                        }
                    },
                    None if self.finished && end <= self.buffer.len() => {}
                    None => {
                        wait_at = Some(i);
                        break;
                    }
                }
            }
            if end > self.buffer.len() {
                wait_at = Some(i);
                break;
            }
            let frame = self.buffer[i..end].to_vec();
            self.last_start = self.offset + i as u64;
            self.drop_front(end);
            self.last = Some(h);
            self.garbage = 0;
            return Ok(Some((h, frame)));
        }
        // Nothing usable before here (keep a tail that may start a header).
        let keep_from = wait_at.unwrap_or(self.buffer.len().saturating_sub(3));
        if keep_from > 0 {
            self.drop_front(keep_from);
            self.last = None;
            self.garbage += keep_from;
        }
        if self.garbage > MAX_GARBAGE {
            return Err(match self.unsupported {
                Some(what) => format!("{what} is not supported (only MPEG-1 Layer III)"),
                None => "no MP3 frames found".into(),
            });
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_fields() {
        // 128 kbps, 44.1 kHz, no CRC, padding, joint stereo with M/S.
        let h = parse(&[0xFF, 0xFB, 0x92, 0x64]).unwrap();
        assert_eq!(
            (h.bitrate, h.sample_rate, h.rate_index),
            (128_000, 44_100, 0)
        );
        assert_eq!(h.mode, Mode::JointStereo);
        assert_eq!(h.mode_extension, 2);
        assert_eq!(h.frame_len, 418);
        assert!(!h.crc);
        assert_eq!(
            parse(&[0xFF, 0xF3, 0x92, 0x64]),
            Err(HeaderError::Unsupported("MPEG-2/2.5 audio"))
        );
        assert_eq!(
            parse(&[0xFF, 0xFD, 0x92, 0x64]),
            Err(HeaderError::Unsupported("MPEG Layer I/II audio"))
        );
        assert_eq!(parse(&[0xFF, 0xFB, 0xF2, 0x64]), Err(HeaderError::Invalid));
        assert_eq!(parse(b"ID3\x04"), Err(HeaderError::Invalid));
    }

    #[test]
    fn offsets_and_xing() {
        let data = include_bytes!("../../tests/data/mp3-sine.mp3");
        let mut r = FrameReader::new();
        r.feed(data);
        r.finish();
        let (h, first) = r.next_frame().unwrap().unwrap();
        let x = xing(&first, &h).expect("LAME writes an Info frame");
        assert!(x.frames.is_some_and(|n| n > 100));
        let start = r.last_start() as usize;
        assert_eq!(&data[start..start + first.len()], first.as_slice());
        let (_, second) = r.next_frame().unwrap().unwrap();
        assert_eq!(r.last_start() as usize, start + first.len());
        assert!(xing(&second, &h).is_none());
        // From the middle of the file.
        let mid = start + first.len() + second.len() + 100;
        let mut r = FrameReader::starting_at(mid as u64);
        r.feed(&data[mid..]);
        let (_, f) = r.next_frame().unwrap().unwrap();
        let s = r.last_start() as usize;
        assert!(s > mid);
        assert_eq!(&data[s..s + f.len()], f.as_slice());
    }

    #[test]
    fn id3_tag_lengths() {
        assert_eq!(id3v2_len(b"ID"), Some(None));
        assert_eq!(id3v2_len(b"XYZ"), None);
        assert_eq!(
            id3v2_len(b"ID3\x04\x00\x00\x00\x00\x02\x01"),
            Some(Some(10 + 257))
        );
    }
}
