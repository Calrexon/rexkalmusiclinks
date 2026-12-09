//! FLAC: the stream header (STREAMINFO, SEEKTABLE) and a frame decoder, our own code after the
//! format specification (RFC 9639). Native FLAC only (`fLaC`), not FLAC in Ogg.
//!
//! - Frames are found by their sync code and header CRC-8, and kept only if the CRC-16 of the
//!   whole frame matches: a false sync inside audio data (after a seek) is skipped.
//! - Subframes: constant, verbatim, fixed predictors (order 0–4) and LPC (order 1–32), Rice
//!   coded residuals with escape partitions, wasted bits; left/side, side/right and mid/side
//!   stereo. Predictions are summed in 64 bits.
//! - Every size read from the stream is checked: input is untrusted (a link anyone can send).

/// What STREAMINFO says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub min_block: u16,
    pub max_block: u16,
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    /// Samples per channel; 0 when unknown.
    pub total_samples: u64,
}

/// A SEEKTABLE point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekPoint {
    pub sample: u64,
    /// From the first frame.
    pub offset: u64,
}

/// The stream header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacHeader {
    pub info: StreamInfo,
    pub seek_table: Vec<SeekPoint>,
    /// Where the first frame starts in the file.
    pub first_frame: u64,
}

impl FlacHeader {
    pub fn duration_ms(&self) -> Option<u64> {
        (self.info.total_samples > 0)
            .then(|| self.info.total_samples * 1000 / u64::from(self.info.rate))
    }

    /// A byte position at or before `ms` to start decoding from: the seek table's point, else
    /// an estimate from the file size (a few seconds early; the frames before the target are
    /// decoded and dropped).
    pub fn position(&self, ms: u64, file_size: Option<u64>) -> u64 {
        let target = ms * u64::from(self.info.rate) / 1000;
        if target == 0 {
            return self.first_frame;
        }
        if let Some(p) = self.seek_table.iter().rev().find(|p| p.sample <= target) {
            return self.first_frame + p.offset;
        }
        match (file_size, self.info.total_samples) {
            (Some(size), total) if total > 0 && size > self.first_frame => {
                let early = target.saturating_sub(u64::from(self.info.rate) * 5);
                let audio = size - self.first_frame;
                self.first_frame
                    + (u128::from(audio) * u128::from(early) / u128::from(total)) as u64
            }
            _ => self.first_frame,
        }
    }
}

/// Largest metadata kept in memory (STREAMINFO and SEEKTABLE; other blocks are skipped).
const MAX_SEEK_TABLE: usize = 64 * 1024;

/// Header parsing progress.
#[derive(Debug, PartialEq, Eq)]
pub enum HeaderProgress {
    Done(FlacHeader),
    /// The bytes from `at` (a file position) are needed next; everything before it is not
    /// (a large picture block can be skipped by reading from there).
    Need {
        at: u64,
    },
}

/// Reads the header from `buf`, which holds the file from position `base`. `found` carries
/// what was read in earlier calls (start with `Default`).
pub fn parse_header(
    buf: &[u8],
    base: u64,
    found: &mut PartialHeader,
) -> Result<HeaderProgress, String> {
    let rel = |pos: u64| -> Option<usize> { pos.checked_sub(base).map(|r| r as usize) };
    if found.next == 0 {
        if base != 0 {
            return Err("FLAC header must be read from the start".into());
        }
        if buf.len() < 4 {
            return Ok(HeaderProgress::Need { at: 0 });
        }
        if &buf[..4] != b"fLaC" {
            return Err("not a FLAC stream".into());
        }
        found.next = 4;
    }
    loop {
        let Some(i) = rel(found.next) else {
            return Ok(HeaderProgress::Need { at: found.next });
        };
        if i + 4 > buf.len() {
            return Ok(HeaderProgress::Need { at: found.next });
        }
        let last = buf[i] & 0x80 != 0;
        let kind = buf[i] & 0x7F;
        let len = (usize::from(buf[i + 1]) << 16)
            | (usize::from(buf[i + 2]) << 8)
            | usize::from(buf[i + 3]);
        let body = i + 4;
        let needed = kind == 0 || (kind == 3 && len <= MAX_SEEK_TABLE);
        if needed && body + len > buf.len() {
            return Ok(HeaderProgress::Need { at: found.next });
        }
        match kind {
            0 => {
                if len < 34 {
                    return Err("FLAC STREAMINFO too short".into());
                }
                found.info = Some(stream_info(&buf[body..body + 34])?);
            }
            3 if len <= MAX_SEEK_TABLE => {
                found.seek_table = buf[body..body + len]
                    .chunks_exact(18)
                    .filter_map(|p| {
                        let sample = u64::from_be_bytes(p[0..8].try_into().ok()?);
                        let offset = u64::from_be_bytes(p[8..16].try_into().ok()?);
                        (sample != u64::MAX).then_some(SeekPoint { sample, offset })
                    })
                    .collect();
                found.seek_table.sort_by_key(|p| p.sample);
            }
            127 => return Err("invalid FLAC metadata block".into()),
            _ => {}
        }
        found.next += 4 + len as u64;
        if last {
            let info = found.info.ok_or("FLAC stream without STREAMINFO")?;
            return Ok(HeaderProgress::Done(FlacHeader {
                info,
                seek_table: std::mem::take(&mut found.seek_table),
                first_frame: found.next,
            }));
        }
    }
}

/// What [`parse_header`] read so far.
#[derive(Debug, Default)]
pub struct PartialHeader {
    next: u64,
    info: Option<StreamInfo>,
    seek_table: Vec<SeekPoint>,
}

fn stream_info(b: &[u8]) -> Result<StreamInfo, String> {
    let min_block = u16::from_be_bytes([b[0], b[1]]);
    let max_block = u16::from_be_bytes([b[2], b[3]]);
    let rate = (u32::from(b[10]) << 12) | (u32::from(b[11]) << 4) | (u32::from(b[12]) >> 4);
    let channels = ((b[12] >> 1) & 7) + 1;
    let bits = (((b[12] & 1) << 4) | (b[13] >> 4)) + 1;
    let total_samples = (u64::from(b[13] & 0x0F) << 32)
        | u64::from(u32::from_be_bytes([b[14], b[15], b[16], b[17]]));
    if rate == 0 || !(4..=32).contains(&bits) || max_block < 16 {
        return Err(format!(
            "FLAC with {bits} bits at {rate} Hz is not supported"
        ));
    }
    Ok(StreamInfo {
        min_block,
        max_block,
        rate,
        channels,
        bits,
        total_samples,
    })
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The first sample's number (per channel).
    pub sample: u64,
    pub block_size: usize,
    pub channels: usize,
    pub bits: u32,
    /// Interleaved.
    pub samples: Vec<i32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Fail {
    /// The buffer ends inside the frame.
    More,
    /// Not a valid frame here.
    Bad(&'static str),
}

type R<T> = Result<T, Fail>;

struct Bits<'a> {
    b: &'a [u8],
    /// Bit position.
    p: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> R<u64> {
        debug_assert!(n <= 64);
        if n == 0 {
            return Ok(0);
        }
        if self.p + n as usize > self.b.len() * 8 {
            return Err(Fail::More);
        }
        let mut v = 0u64;
        let mut left = n;
        while left > 0 {
            let byte = self.b[self.p / 8];
            let off = (self.p % 8) as u32;
            let take = (8 - off).min(left);
            let bits = (u64::from(byte) >> (8 - off - take)) & ((1u64 << take) - 1);
            v = (v << take) | bits;
            self.p += take as usize;
            left -= take;
        }
        Ok(v)
    }

    fn signed(&mut self, n: u32) -> R<i64> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.read(n)?;
        Ok(((v << (64 - n)) as i64) >> (64 - n))
    }

    /// Zeros before a one.
    fn unary(&mut self) -> R<u32> {
        let mut n = 0u32;
        loop {
            if self.p >= self.b.len() * 8 {
                return Err(Fail::More);
            }
            let byte = self.b[self.p / 8];
            let off = self.p % 8;
            let rest = (byte << off) as u32 & 0xFF;
            if rest == 0 {
                n += (8 - off) as u32;
                self.p += 8 - off;
            } else {
                let z = rest.leading_zeros() - 24;
                n += z;
                self.p += z as usize + 1;
                return Ok(n);
            }
            if n > 1 << 20 {
                return Err(Fail::Bad("runaway unary code"));
            }
        }
    }

    fn align(&mut self) {
        self.p = self.p.div_ceil(8) * 8;
    }

    fn byte_pos(&self) -> usize {
        self.p / 8
    }
}

fn crc8(b: &[u8]) -> u8 {
    let mut c = 0u8;
    for &x in b {
        c ^= x;
        for _ in 0..8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ 0x07
            } else {
                c << 1
            };
        }
    }
    c
}

fn crc16(b: &[u8]) -> u16 {
    static TABLE: std::sync::OnceLock<[u16; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u16; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u16) << 8;
            for _ in 0..8 {
                c = if c & 0x8000 != 0 {
                    (c << 1) ^ 0x8005
                } else {
                    c << 1
                };
            }
            *e = c;
        }
        t
    });
    let mut c = 0u16;
    for &x in b {
        c = (c << 8) ^ t[usize::from((c >> 8) as u8 ^ x)];
    }
    c
}

/// Largest block size (the format allows 65,535).
const MAX_BLOCK: usize = 65_535;

/// Decodes the frame at the start of `b`. `Ok((frame, bytes used))`.
/// `fixed`: the stream's block size once a fixed-size frame was read ([`FrameReader`]). The
/// size this frame was timed with comes back (`None`: a variable-size stream).
fn decode_frame(b: &[u8], info: &StreamInfo, fixed: Option<u64>) -> R<(Frame, usize, Option<u64>)> {
    if b.len() < 2 {
        return Err(Fail::More);
    }
    if b[0] != 0xFF || b[1] & 0xFE != 0xF8 {
        return Err(Fail::Bad("no frame sync"));
    }
    let variable = b[1] & 1 != 0;
    let mut r = Bits { b, p: 16 };
    let bs_code = r.read(4)? as u8;
    let rate_code = r.read(4)? as u8;
    let ch_code = r.read(4)? as u8;
    let size_code = r.read(3)? as u8;
    if r.read(1)? != 0 {
        return Err(Fail::Bad("reserved bit set"));
    }
    // UTF-8-like coded frame or sample number.
    let first = r.read(8)?;
    let (mut number, extra) = match first {
        0x00..=0x7F => (first, 0),
        0xC0..=0xDF => (first & 0x1F, 1),
        0xE0..=0xEF => (first & 0x0F, 2),
        0xF0..=0xF7 => (first & 0x07, 3),
        0xF8..=0xFB => (first & 0x03, 4),
        0xFC..=0xFD => (first & 0x01, 5),
        0xFE => (0, 6),
        _ => return Err(Fail::Bad("bad coded number")),
    };
    for _ in 0..extra {
        let x = r.read(8)?;
        if x & 0xC0 != 0x80 {
            return Err(Fail::Bad("bad coded number"));
        }
        number = (number << 6) | (x & 0x3F);
    }
    let block_size = match bs_code {
        0 => return Err(Fail::Bad("reserved block size")),
        1 => 192,
        2..=5 => 576 << (bs_code - 2),
        6 => r.read(8)? as usize + 1,
        7 => r.read(16)? as usize + 1,
        _ => 256 << (bs_code - 8),
    };
    let rate = match rate_code {
        0 => info.rate,
        1 => 88_200,
        2 => 176_400,
        3 => 192_000,
        4 => 8_000,
        5 => 16_000,
        6 => 22_050,
        7 => 24_000,
        8 => 32_000,
        9 => 44_100,
        10 => 48_000,
        11 => 96_000,
        12 => r.read(8)? as u32 * 1000,
        13 => r.read(16)? as u32,
        14 => r.read(16)? as u32 * 10,
        _ => return Err(Fail::Bad("invalid sample rate")),
    };
    let bits: u32 = match size_code {
        0 => u32::from(info.bits),
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return Err(Fail::Bad("reserved sample size")),
    };
    let header_end = r.byte_pos();
    let crc = r.read(8)? as u8;
    if crc8(&b[..header_end]) != crc {
        return Err(Fail::Bad("frame header CRC"));
    }
    // A header that does not fit the stream is a false sync.
    if rate != info.rate || bits != u32::from(info.bits) || block_size > MAX_BLOCK {
        return Err(Fail::Bad("frame does not match the stream"));
    }
    let channels = match ch_code {
        0..=7 => usize::from(ch_code) + 1,
        8..=10 => 2,
        _ => return Err(Fail::Bad("reserved channel assignment")),
    };
    if channels != usize::from(info.channels) {
        return Err(Fail::Bad("frame does not match the stream"));
    }
    let mut planes: Vec<Vec<i64>> = Vec::with_capacity(channels);
    for c in 0..channels {
        // The side channel has one more bit.
        let side = matches!((ch_code, c), (8, 1) | (9, 0) | (10, 1));
        planes.push(subframe(&mut r, block_size, bits + u32::from(side))?);
    }
    r.align();
    let end = r.byte_pos();
    let crc = r.read(16)? as u16;
    if crc16(&b[..end]) != crc {
        return Err(Fail::Bad("frame CRC"));
    }
    if let [a, b] = &mut planes[..] {
        match ch_code {
            8 => {
                for (l, s) in a.iter().zip(b.iter_mut()) {
                    *s = l - *s;
                }
            }
            9 => {
                for (s, r) in a.iter_mut().zip(b.iter()) {
                    *s += r;
                }
            }
            10 => {
                for (m, s) in a.iter_mut().zip(b.iter_mut()) {
                    let side = *s;
                    let mid = (*m << 1) | (side & 1);
                    *m = (mid + side) >> 1;
                    *s = (mid - side) >> 1;
                }
            }
            _ => {}
        }
    }
    let mut samples = Vec::with_capacity(block_size * channels);
    for i in 0..block_size {
        for p in &planes {
            samples.push(p[i] as i32);
        }
    }
    // Fixed block size: the frame number times that size; every frame but the last has it.
    let fixed = (!variable).then(|| fixed.unwrap_or_else(|| first_fixed_size(block_size, info)));
    let sample = match fixed {
        Some(size) => number.saturating_mul(size),
        None => number,
    };
    Ok((
        Frame {
            sample,
            block_size,
            channels,
            bits,
            samples,
        },
        end + 2,
        fixed,
    ))
}

/// A fixed-size stream's block size from the first frame read (after a seek, that may be the
/// short last one): its own size, unless it is shorter than the stream's minimum (the last
/// frame: the minimum). A minimum of 16 or less is taken as not given (some encoders leave it
/// at 16): then the maximum, or this frame's size if larger.
fn first_fixed_size(block_size: usize, info: &StreamInfo) -> u64 {
    let size = block_size as u64;
    let min = u64::from(info.min_block);
    if min > 16 {
        size.max(min)
    } else {
        size.max(u64::from(info.max_block))
    }
}

fn subframe(r: &mut Bits, n: usize, bits: u32) -> R<Vec<i64>> {
    if r.read(1)? != 0 {
        return Err(Fail::Bad("subframe padding bit"));
    }
    let kind = r.read(6)? as u32;
    let wasted = if r.read(1)? == 1 { r.unary()? + 1 } else { 0 };
    if wasted >= bits {
        return Err(Fail::Bad("too many wasted bits"));
    }
    let bits = bits - wasted;
    let mut s = vec![0i64; n];
    match kind {
        0 => {
            let v = r.signed(bits)?;
            s.fill(v);
        }
        1 => {
            for x in &mut s {
                *x = r.signed(bits)?;
            }
        }
        8..=12 => {
            let order = (kind - 8) as usize;
            if order > n {
                return Err(Fail::Bad("predictor order above block size"));
            }
            for x in &mut s[..order] {
                *x = r.signed(bits)?;
            }
            residual(r, &mut s, order)?;
            for i in order..n {
                let p = match order {
                    0 => 0,
                    1 => s[i - 1],
                    2 => 2 * s[i - 1] - s[i - 2],
                    3 => 3 * s[i - 1] - 3 * s[i - 2] + s[i - 3],
                    _ => 4 * s[i - 1] - 6 * s[i - 2] + 4 * s[i - 3] - s[i - 4],
                };
                s[i] += p;
            }
        }
        32..=63 => {
            let order = (kind - 31) as usize;
            if order > n {
                return Err(Fail::Bad("predictor order above block size"));
            }
            for x in &mut s[..order] {
                *x = r.signed(bits)?;
            }
            let precision = r.read(4)? as u32 + 1;
            if precision == 16 {
                return Err(Fail::Bad("invalid LPC precision"));
            }
            let shift = r.signed(5)?;
            if shift < 0 {
                return Err(Fail::Bad("negative LPC shift"));
            }
            let mut coefs = [0i64; 32];
            for c in &mut coefs[..order] {
                *c = r.signed(precision)?;
            }
            residual(r, &mut s, order)?;
            for i in order..n {
                let mut sum: i64 = 0;
                for (j, c) in coefs[..order].iter().enumerate() {
                    sum = sum.wrapping_add(c.wrapping_mul(s[i - 1 - j]));
                }
                s[i] = s[i].wrapping_add(sum >> shift);
            }
        }
        _ => return Err(Fail::Bad("reserved subframe type")),
    }
    if wasted > 0 {
        for x in &mut s {
            *x <<= wasted;
        }
    }
    Ok(s)
}

/// Rice-coded residuals into `s[order..]`.
fn residual(r: &mut Bits, s: &mut [i64], order: usize) -> R<()> {
    let n = s.len();
    let method = r.read(2)?;
    let (param_bits, escape) = match method {
        0 => (4, 15),
        1 => (5, 31),
        _ => return Err(Fail::Bad("reserved residual coding")),
    };
    let partition_order = r.read(4)? as u32;
    let partitions = 1usize << partition_order;
    if n % partitions != 0 || (n >> partition_order) < order {
        return Err(Fail::Bad("bad residual partitioning"));
    }
    let per = n >> partition_order;
    let mut i = order;
    for p in 0..partitions {
        let count = if p == 0 { per - order } else { per };
        let param = r.read(param_bits)? as u32;
        if param == escape {
            let raw = r.read(5)? as u32;
            for _ in 0..count {
                s[i] = r.signed(raw)?;
                i += 1;
            }
        } else {
            for _ in 0..count {
                let q = u64::from(r.unary()?);
                let low = r.read(param)?;
                let v = (q << param) | low;
                s[i] = ((v >> 1) as i64) ^ -((v & 1) as i64);
                i += 1;
            }
        }
    }
    Ok(())
}

/// Largest frame accepted (all channels at the largest block, 32 bits each, and headers).
const MAX_FRAME: usize = MAX_BLOCK * 8 * 4 + 1024;

/// Splits a byte stream into frames and decodes them: feed bytes, take frames. After a seek
/// (bytes from the middle of the file) it resynchronises on the next valid frame.
pub struct FrameReader {
    info: StreamInfo,
    buf: Vec<u8>,
    /// Frames are expected exactly at the start of the buffer (after the first good one).
    in_sync: bool,
    ended: bool,
    /// Bytes skipped between frames after the first good one (damage).
    pub skipped: u64,
    /// A fixed-size stream's block size, from the first frame read.
    fixed: Option<u64>,
}

impl FrameReader {
    pub fn new(info: StreamInfo) -> Self {
        FrameReader {
            info,
            buf: Vec::new(),
            in_sync: false,
            ended: false,
            skipped: 0,
            fixed: None,
        }
    }

    pub fn feed(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// No more bytes will come (the last frame may end exactly at the end).
    pub fn end(&mut self) {
        self.ended = true;
    }

    /// The next frame; `Ok(None)` when more bytes are needed (or, after `end`, there are no
    /// more frames).
    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        loop {
            // Find a sync.
            let start = (0..self.buf.len().saturating_sub(1))
                .find(|&i| self.buf[i] == 0xFF && self.buf[i + 1] & 0xFE == 0xF8);
            let Some(start) = start else {
                let keep = usize::from(self.buf.last() == Some(&0xFF));
                let drop = self.buf.len() - keep;
                self.buf.drain(..drop);
                return Ok(None);
            };
            if start > 0 {
                if self.in_sync {
                    self.skipped += start as u64;
                }
                self.buf.drain(..start);
            }
            match decode_frame(&self.buf, &self.info, self.fixed) {
                Ok((f, used, fixed)) => {
                    self.fixed = self.fixed.or(fixed);
                    self.buf.drain(..used);
                    self.in_sync = true;
                    return Ok(Some(f));
                }
                Err(Fail::More) => {
                    if self.ended {
                        // A cut-off last frame: nothing more to decode.
                        self.buf.clear();
                        return Ok(None);
                    }
                    if self.buf.len() > MAX_FRAME {
                        // Not a real frame start (a false sync that never ends): move on.
                        self.buf.drain(..1);
                        continue;
                    }
                    return Ok(None);
                }
                Err(Fail::Bad(why)) => {
                    let _ = why;
                    if self.in_sync {
                        self.skipped += 1;
                    }
                    self.buf.drain(..1);
                }
            }
        }
    }
}

/// Interleaved samples of `bits` → `f32` in -1..1.
pub fn to_f32(samples: &[i32], bits: u32, out: &mut Vec<f32>) {
    let scale = 1.0 / (1u64 << (bits - 1)) as f32;
    out.extend(samples.iter().map(|&s| s as f32 * scale));
}

#[cfg(test)]
mod tests;
