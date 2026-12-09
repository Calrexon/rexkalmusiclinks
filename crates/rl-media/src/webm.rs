//! WebM parser (the WebM subset of Matroska, EBML). M5: YouTube itag 251 (Opus in WebM).
//!
//! Source: the Matroska/EBML specification (RFC 8794 EBML, RFC 9559 Matroska). The code is ours;
//! Lavaplayer `container/matroska` was only read.
//!
//! The parser is **incremental**: data is given piece by piece (`feed`), `next_block` returns a
//! block if a complete one is ready, otherwise `None` ("more data"). This way it works with 10 MB
//! download pieces and with resuming from a cluster start when seeking.
//!
//! The walk is "flat": the container elements we know (Segment, Cluster, Tracks, Cues…) are
//! **entered** (their sizes are ignored; so a Segment/Cluster of unknown size is not a problem),
//! the leaf elements read are processed, everything else is skipped by its size. IDs do not clash
//! within this subset (containers like Tags/Chapters are never entered).
//!
//! Positions: all positions in `Info` are **absolute, relative to the start of the file**. In the
//! specification SeekPosition and CueClusterPosition are relative to the Segment's data start; the
//! conversion is done here.

use std::fmt;

/// Limit on the size of an element that is read (so a corrupt/malicious file cannot make us
/// allocate unbounded memory).
const MAX_ELEMENT: u64 = 16 * 1024 * 1024;

mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMECODE_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const AUDIO: u32 = 0xE1;
    pub const CHANNELS: u32 = 0x9F;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMECODE: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebmError {
    /// A byte sequence that does not follow the specification.
    Corrupt { pos: u64, reason: &'static str },
    /// A valid feature that we do not support (e.g. lacing).
    Unsupported { pos: u64, reason: &'static str },
}

impl fmt::Display for WebmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebmError::Corrupt { pos, reason } => write!(f, "WebM corrupt (byte {pos}): {reason}"),
            WebmError::Unsupported { pos, reason } => {
                write!(f, "WebM unsupported (byte {pos}): {reason}")
            }
        }
    }
}

impl std::error::Error for WebmError {}

/// A track (TrackEntry).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Track {
    pub number: u64,
    /// 1 video, 2 audio.
    pub kind: u64,
    pub codec: String,
    /// OpusHead for Opus.
    pub codec_private: Vec<u8>,
    pub channels: Option<u64>,
    /// Codec delay (ns); the equivalent of pre-skip in Opus.
    pub codec_delay_ns: u64,
}

/// A seek point (CuePoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuePoint {
    /// In TimecodeScale units.
    pub time: u64,
    /// Absolute position of the Cluster, relative to the start of the file.
    pub pos: u64,
}

/// Information collected from the header (and from Cues, if present).
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    /// Absolute position of the Segment data start.
    pub segment_data: Option<u64>,
    /// Nanoseconds of one time unit (default 1 ms).
    pub timecode_scale: u64,
    /// Duration, in time units.
    pub duration: Option<f64>,
    pub tracks: Vec<Track>,
    /// Position of Cues in SeekHead (absolute).
    pub cues_pos: Option<u64>,
    pub cues: Vec<CuePoint>,
    /// Absolute position of the first Cluster.
    pub first_cluster: Option<u64>,
}

impl Default for Info {
    fn default() -> Self {
        Info {
            segment_data: None,
            timecode_scale: 1_000_000,
            duration: None,
            tracks: Vec::new(),
            cues_pos: None,
            cues: Vec::new(),
            first_cluster: None,
        }
    }
}

impl Info {
    /// The first Opus audio track.
    pub fn opus_track(&self) -> Option<&Track> {
        self.tracks.iter().find(|i| i.codec == "A_OPUS")
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration
            .map(|s| (s * self.timecode_scale as f64 / 1_000_000.0) as u64)
    }

    /// The last cue point before (or equal to) `target_ms`: (ms of the cue point, absolute
    /// position of the cluster). The first cluster if there are no cue points or the target is
    /// before the first cue point.
    pub fn find_cue(&self, target_ms: u64) -> Option<(u64, u64)> {
        let ms = |z: u64| (u128::from(z) * u128::from(self.timecode_scale) / 1_000_000) as u64;
        self.cues
            .iter()
            .rev()
            .find(|i| ms(i.time) <= target_ms)
            .map(|i| (ms(i.time), i.pos))
            .or_else(|| self.first_cluster.map(|k| (0, k)))
    }
}

/// A block (SimpleBlock or BlockGroup/Block): one frame of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub track: u64,
    /// Cluster time + relative time, nanoseconds (in Opus the first frame can be negative by the
    /// codec delay).
    pub time_ns: i64,
    pub data: Vec<u8>,
}

impl Block {
    /// Media time (ms), negative values become 0.
    pub fn time_ms(&self) -> u64 {
        (self.time_ns.max(0) / 1_000_000) as u64
    }
}

/// ID (marker bits included) and its length. `None`: not enough data.
fn read_id(b: &[u8], pos: u64) -> Result<Option<(u32, usize)>, WebmError> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return Err(WebmError::Corrupt {
            pos,
            reason: "invalid element ID",
        });
    }
    if b.len() < len {
        return Ok(None);
    }
    let value = b[..len].iter().fold(0u32, |a, &x| (a << 8) | u32::from(x));
    Ok(Some((value, len)))
}

/// Size (marker bit removed); `Some(None)` = size unknown (all bits 1).
#[allow(clippy::type_complexity)]
fn read_size(b: &[u8], pos: u64) -> Result<Option<(Option<u64>, usize)>, WebmError> {
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(WebmError::Corrupt {
            pos,
            reason: "invalid element size",
        });
    }
    let len = first.leading_zeros() as usize + 1;
    if b.len() < len {
        return Ok(None);
    }
    let marker = 0x80u8 >> (len - 1);
    let mut value = u64::from(first & (marker - 1));
    for &x in &b[1..len] {
        value = (value << 8) | u64::from(x);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    Ok(Some((
        if value == all_ones { None } else { Some(value) },
        len,
    )))
}

fn uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0u64, |a, &x| (a << 8) | u64::from(x))
}

fn float(b: &[u8]) -> Option<f64> {
    match b.len() {
        4 => Some(f64::from(f32::from_be_bytes(b.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(b.try_into().ok()?)),
        _ => None,
    }
}

/// Incremental WebM parser.
#[derive(Debug)]
pub struct Parser {
    buffer: Vec<u8>,
    /// Number of processed bytes in `buffer`.
    start: usize,
    /// Absolute position of `buffer[start]` in the file.
    pos: u64,
    /// Remaining bytes of the element being skipped.
    skip: u64,
    info: Info,
    cluster_time: Option<u64>,
    seek_id: Option<u32>,
    cue_time: Option<u64>,
    /// Whether we started at the start of the file (the first element must be the EBML header).
    from_start: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Reads from the start of the file.
    pub fn new() -> Self {
        Parser {
            buffer: Vec::new(),
            start: 0,
            pos: 0,
            skip: 0,
            info: Info::default(),
            cluster_time: None,
            seek_id: None,
            cue_time: None,
            from_start: true,
        }
    }

    /// Continues from `pos` (the start of a Cluster or of Cues) when the header was read before.
    pub fn resume(info: Info, pos: u64) -> Self {
        Parser {
            pos,
            info,
            from_start: false,
            ..Self::new()
        }
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Absolute position of the first unprocessed byte (the next byte to feed is
    /// `pos + pending`).
    pub fn pos(&self) -> u64 {
        self.pos
    }

    pub fn feed(&mut self, data: &[u8]) {
        if self.start > 0 && (self.start >= 1 << 20 || self.start * 2 >= self.buffer.len()) {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(data);
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        self.pos += n as u64;
    }

    /// The next block; `Ok(None)` means more data is needed.
    pub fn next_block(&mut self) -> Result<Option<Block>, WebmError> {
        use id::*;
        loop {
            if self.skip > 0 {
                let n = self.skip.min((self.buffer.len() - self.start) as u64) as usize;
                self.consume(n);
                self.skip -= n as u64;
                if self.skip > 0 {
                    return Ok(None);
                }
            }
            let rest = &self.buffer[self.start..];
            let Some((id, id_len)) = read_id(rest, self.pos)? else {
                return Ok(None);
            };
            if self.from_start {
                if id != EBML {
                    return Err(WebmError::Corrupt {
                        pos: self.pos,
                        reason: "no EBML header (not WebM)",
                    });
                }
                self.from_start = false;
            }
            let Some((size, s_len)) = read_size(&rest[id_len..], self.pos + id_len as u64)? else {
                return Ok(None);
            };
            let header = id_len + s_len;
            let element_pos = self.pos;
            match id {
                // Containers that are entered.
                SEGMENT | SEEK_HEAD | SEEK | INFO | TRACKS | TRACK_ENTRY | AUDIO | CUES
                | CUE_POINT | CUE_TRACK_POSITIONS | CLUSTER | BLOCK_GROUP => {
                    self.consume(header);
                    match id {
                        SEGMENT => self.info.segment_data = Some(self.pos),
                        TRACK_ENTRY => self.info.tracks.push(Track::default()),
                        SEEK => self.seek_id = None,
                        CUE_POINT => self.cue_time = None,
                        CLUSTER => {
                            self.info.first_cluster.get_or_insert(element_pos);
                            self.cluster_time = None;
                        }
                        _ => {}
                    }
                }
                TIMECODE_SCALE | DURATION | TRACK_NUMBER | TRACK_TYPE | CODEC_ID
                | CODEC_PRIVATE | CODEC_DELAY | CHANNELS | SEEK_ID | SEEK_POSITION | CUE_TIME
                | CUE_CLUSTER_POSITION | TIMECODE | SIMPLE_BLOCK | BLOCK => {
                    let size = size.ok_or(WebmError::Corrupt {
                        pos: element_pos,
                        reason: "size of a leaf element is unknown",
                    })?;
                    if size > MAX_ELEMENT {
                        return Err(WebmError::Corrupt {
                            pos: element_pos,
                            reason: "element too large",
                        });
                    }
                    let size = size as usize;
                    if rest.len() < header + size {
                        return Ok(None);
                    }
                    let data = rest[header..header + size].to_vec();
                    self.consume(header + size);
                    if let Some(b) = self.leaf(id, &data, element_pos)? {
                        return Ok(Some(b));
                    }
                }
                _ => {
                    let size = size.ok_or(WebmError::Unsupported {
                        pos: element_pos,
                        reason: "unknown element of unknown size",
                    })?;
                    self.consume(header);
                    self.skip = size;
                }
            }
        }
    }

    fn leaf(&mut self, id: u32, data: &[u8], pos: u64) -> Result<Option<Block>, WebmError> {
        use id::*;
        let relative_to_segment = |b: &Info, v: u64| {
            b.segment_data.map(|s| s + v).ok_or(WebmError::Corrupt {
                pos,
                reason: "position before Segment",
            })
        };
        match id {
            TIMECODE_SCALE => self.info.timecode_scale = uint(data).max(1),
            DURATION => self.info.duration = float(data),
            TRACK_NUMBER | TRACK_TYPE | CODEC_ID | CODEC_PRIVATE | CODEC_DELAY | CHANNELS => {
                let track = self.info.tracks.last_mut().ok_or(WebmError::Corrupt {
                    pos,
                    reason: "track field outside TrackEntry",
                })?;
                match id {
                    TRACK_NUMBER => track.number = uint(data),
                    TRACK_TYPE => track.kind = uint(data),
                    CODEC_ID => {
                        track.codec = String::from_utf8_lossy(data)
                            .trim_end_matches('\0')
                            .to_owned()
                    }
                    CODEC_PRIVATE => track.codec_private = data.to_vec(),
                    CODEC_DELAY => track.codec_delay_ns = uint(data),
                    _ => track.channels = Some(uint(data)),
                }
            }
            SEEK_ID => self.seek_id = Some(uint(data) as u32),
            SEEK_POSITION => {
                if self.seek_id == Some(CUES) {
                    self.info.cues_pos = Some(relative_to_segment(&self.info, uint(data))?);
                }
            }
            CUE_TIME => self.cue_time = Some(uint(data)),
            CUE_CLUSTER_POSITION => {
                let time = self.cue_time.ok_or(WebmError::Corrupt {
                    pos,
                    reason: "CueClusterPosition without CueTime",
                })?;
                let cue = CuePoint {
                    time,
                    pos: relative_to_segment(&self.info, uint(data))?,
                };
                // The same point can have several tracks; do not add it if it equals the last one.
                if self.info.cues.last() != Some(&cue) {
                    self.info.cues.push(cue);
                }
            }
            TIMECODE => self.cluster_time = Some(uint(data)),
            SIMPLE_BLOCK | BLOCK => return self.block(data, pos).map(Some),
            _ => {}
        }
        Ok(None)
    }

    fn block(&self, data: &[u8], pos: u64) -> Result<Block, WebmError> {
        let corrupt = |reason| WebmError::Corrupt { pos, reason };
        let (track, len) = read_size(data, pos)?.ok_or(corrupt("block too short"))?;
        let track = track.ok_or(corrupt("invalid block track number"))?;
        if data.len() < len + 3 {
            return Err(corrupt("block too short"));
        }
        let relative = i16::from_be_bytes([data[len], data[len + 1]]);
        let flags = data[len + 2];
        if (flags >> 1) & 3 != 0 {
            return Err(WebmError::Unsupported {
                pos,
                reason: "lacing (several frames in one block)",
            });
        }
        let cluster = self
            .cluster_time
            .ok_or(corrupt("block before the cluster time (Timecode)"))?;
        let time = (cluster as i64 + i64::from(relative)) * self.info.timecode_scale as i64;
        Ok(Block {
            track,
            time_ns: time,
            data: data[len + 3..].to_vec(),
        })
    }
}

/// (channel count, pre-skip) from OpusHead.
pub fn opus_head(codec_private: &[u8]) -> Option<(u8, u16)> {
    if codec_private.len() < 19 || &codec_private[..8] != b"OpusHead" {
        return None;
    }
    Some((
        codec_private[9],
        u16::from_le_bytes([codec_private[10], codec_private[11]]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ogg::packet_samples;

    const BACK: &[u8] = include_bytes!("../tests/data/webm-back.webm");
    const FRONT: &[u8] = include_bytes!("../tests/data/webm-front.webm");
    const UNSIZED: &[u8] = include_bytes!("../tests/data/webm-unsized.webm");
    const VIDEO: &[u8] = include_bytes!("../tests/data/webm-video.webm");

    /// Feeds the whole file in pieces of `piece` bytes and collects the blocks.
    fn all(data: &[u8], piece: usize) -> (Info, Vec<Block>) {
        let mut a = Parser::new();
        let mut blocks = Vec::new();
        for p in data.chunks(piece) {
            a.feed(p);
            while let Some(b) = a.next_block().unwrap() {
                blocks.push(b);
            }
        }
        (a.info().clone(), blocks)
    }

    fn opus_blocks(info: &Info, blocks: &[Block]) -> Vec<Block> {
        let n = info.opus_track().expect("Opus track").number;
        blocks.iter().filter(|b| b.track == n).cloned().collect()
    }

    #[test]
    fn size_reading() {
        assert_eq!(read_size(&[0x81], 0).unwrap(), Some((Some(1), 1)));
        assert_eq!(read_size(&[0x40, 0x02], 0).unwrap(), Some((Some(2), 2)));
        assert_eq!(read_size(&[0xFF], 0).unwrap(), Some((None, 1)));
        assert_eq!(
            read_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], 0).unwrap(),
            Some((None, 8))
        );
        assert_eq!(read_size(&[0x10, 0, 0], 0).unwrap(), None);
        assert!(read_size(&[0x00], 0).is_err());
        assert_eq!(
            read_id(&[0x1A, 0x45, 0xDF, 0xA3], 0).unwrap(),
            Some((id::EBML, 4))
        );
    }

    /// 301 Opus frames (the ffprobe count) in all four layouts written by ffmpeg, all 20 ms.
    #[test]
    fn four_layouts_same_frames() {
        let (b0, k0) = all(BACK, 1 << 20);
        let o0 = opus_blocks(&b0, &k0);
        assert_eq!(o0.len(), 301);
        let (channels, pre_skip) = opus_head(&b0.opus_track().unwrap().codec_private).unwrap();
        assert_eq!((channels, pre_skip), (2, 312));
        for b in &o0 {
            assert_eq!(packet_samples(&b.data), Some(960));
        }
        for w in o0.windows(2) {
            let diff = w[1].time_ns - w[0].time_ns;
            assert!((19_000_000..=21_000_000).contains(&diff), "{diff}");
        }
        for v in [FRONT, UNSIZED, VIDEO] {
            let (b, k) = all(v, 1 << 20);
            let o = opus_blocks(&b, &k);
            assert_eq!(o.len(), 301);
            assert!(o.iter().zip(&o0).all(|(x, y)| x.data == y.data));
        }
        let (bv, kv) = all(VIDEO, 1 << 20);
        assert_eq!(bv.tracks.len(), 2);
        assert!(kv.len() > 301, "video blocks come too");
    }

    /// The piece size does not change the result (1 byte included).
    #[test]
    fn piecewise_feeding() {
        let full = all(BACK, BACK.len());
        for piece in [1, 7, 4096] {
            assert_eq!(all(BACK, piece), full);
        }
    }

    #[test]
    fn cues_front_and_back() {
        // Cues in front: read together with the header, before the first cluster.
        let first_cluster = all(FRONT, 1 << 20).0.first_cluster.unwrap();
        let mut a = Parser::new();
        a.feed(&FRONT[..first_cluster as usize]);
        assert!(a.next_block().unwrap().is_none());
        let front = a.info().cues.clone();
        assert!(front.len() >= 3, "{front:?}");

        // Cues at the back: the header only gives its position; it is read separately from there.
        let (b, _) = all(BACK, 1 << 20);
        let cues_pos = b.cues_pos.expect("Cues in SeekHead");
        assert!(cues_pos > b.first_cluster.unwrap());
        let mut head = Parser::new();
        head.feed(&BACK[..b.first_cluster.unwrap() as usize]);
        assert!(head.next_block().unwrap().is_none());
        assert!(head.info().cues.is_empty());
        let mut c = Parser::resume(head.info().clone(), cues_pos);
        c.feed(&BACK[cues_pos as usize..]);
        assert!(c.next_block().unwrap().is_none());
        let back = &c.info().cues;
        assert_eq!(
            back.iter().map(|i| i.time).collect::<Vec<_>>(),
            front.iter().map(|i| i.time).collect::<Vec<_>>()
        );
        // Every cue point points at the start of a Cluster.
        for i in back {
            assert_eq!(
                &BACK[i.pos as usize..i.pos as usize + 4],
                &[0x1F, 0x43, 0xB6, 0x75]
            );
        }
    }

    /// Seeking: when resuming from the cluster of a cue point, the frames equal those of a full read.
    #[test]
    fn resume_from_cue() {
        for v in [FRONT, BACK] {
            let (mut b, k) = all(v, 1 << 20);
            // Cues at the back are read in the flat walk too.
            assert!(!b.cues.is_empty());
            let full = opus_blocks(&b, &k);
            for target in [0u64, 2500, 4100, 5900] {
                let (ms, pos) = b.find_cue(target).unwrap();
                assert!(ms <= target);
                let mut a = Parser::resume(b.clone(), pos);
                a.feed(&v[pos as usize..]);
                let first = a.next_block().unwrap().unwrap();
                let i = full
                    .iter()
                    .position(|x| x.time_ns == first.time_ns)
                    .unwrap();
                assert_eq!(full[i].data, first.data);
                assert!(first.time_ms() <= target.max(first.time_ms()));
            }
            b.cues.clear();
            assert_eq!(b.find_cue(3000), b.first_cluster.map(|k| (0, k)));
        }
    }

    #[test]
    fn non_webm_rejected() {
        let mut a = Parser::new();
        a.feed(b"OggS\0\0\0\0");
        assert!(matches!(a.next_block(), Err(WebmError::Corrupt { .. })));
        let mut a = Parser::new();
        a.feed(&BACK[..3]);
        assert_eq!(a.next_block(), Ok(None));
    }

    #[test]
    fn info_fields() {
        let (b, _) = all(BACK, 1 << 20);
        assert_eq!(b.timecode_scale, 1_000_000);
        let duration = b.duration_ms().unwrap();
        assert!((5990..=6010).contains(&duration), "{duration}");
        let track = b.opus_track().unwrap();
        assert_eq!((track.kind, track.channels), (2, Some(2)));
        assert_eq!(track.codec_delay_ns, 6_500_000);
    }
}
