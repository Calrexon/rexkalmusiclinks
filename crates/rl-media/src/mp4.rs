//! MP4 (ISO BMFF, ISO/IEC 14496-12) parser: extracts the AAC audio samples of YouTube itag 18.
//! The code is ours; the specification is ISO/IEC 14496-12 (boxes) and 14496-1 §7.2.6 (`esds`
//! descriptors).
//!
//! Only non-fragmented (progressive) MP4: `moov` either at the start of the file (faststart) or
//! after `mdat`. The sample table of the audio track (position, size, time) is built from `moov`;
//! the audio bytes are taken with `SampleSplitter` while the file streams, skipping the video
//! bytes. Seeking: the download starts from the position of the sample at the target time.

use std::fmt;

/// The largest size accepted for `moov`.
const MAX_MOOV: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Error(pub String);

impl fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MP4: {}", self.0)
    }
}

impl std::error::Error for Mp4Error {}

pub(crate) fn error<T>(s: impl Into<String>) -> Result<T, Mp4Error> {
    Err(Mp4Error(s.into()))
}

/// An audio sample (AAC frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Absolute position in the file.
    pub pos: u64,
    pub size: u32,
    /// Start, in the track timescale.
    pub time: u64,
}

/// Audio track information and sample table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Info {
    /// AudioSpecificConfig.
    pub asc: Vec<u8>,
    pub channels: u16,
    pub sample_rate: u32,
    pub timescale: u32,
    pub samples: Vec<Sample>,
}

impl Mp4Info {
    pub fn ms(&self, time: u64) -> u64 {
        (u128::from(time) * 1000 / u128::from(self.timescale.max(1))) as u64
    }

    pub fn duration_ms(&self) -> u64 {
        self.samples
            .last()
            .map(|o| self.ms(o.time + 1024))
            .unwrap_or(0)
    }

    /// Index of the sample that covers `target_ms` (at most the last sample).
    pub fn find_sample(&self, target_ms: u64) -> usize {
        let i = self
            .samples
            .partition_point(|o| self.ms(o.time) <= target_ms);
        i.saturating_sub(1)
    }
}

/// A box header: (type, header length, total size; `None` = up to the end of the file).
pub(crate) fn box_header(b: &[u8]) -> Option<([u8; 4], usize, Option<u64>)> {
    if b.len() < 8 {
        return None;
    }
    let size = u32::from_be_bytes(b[0..4].try_into().ok()?);
    let kind: [u8; 4] = b[4..8].try_into().ok()?;
    match size {
        0 => Some((kind, 8, None)),
        1 => {
            if b.len() < 16 {
                return None;
            }
            Some((
                kind,
                16,
                Some(u64::from_be_bytes(b[8..16].try_into().ok()?)),
            ))
        }
        n => Some((kind, 8, Some(u64::from(n)))),
    }
}

/// The child boxes in the body of a container box: (type, body).
/// (box type, body).
pub(crate) type Mp4Box<'a> = ([u8; 4], &'a [u8]);

pub(crate) fn child_boxes(mut b: &[u8]) -> Result<Vec<Mp4Box<'_>>, Mp4Error> {
    let mut v = Vec::new();
    while !b.is_empty() {
        let Some((kind, start, size)) = box_header(b) else {
            return error("truncated box header");
        };
        let size = size.map(|x| x as usize).unwrap_or(b.len());
        if size < start || size > b.len() {
            return error(format!(
                "invalid box size: {}",
                String::from_utf8_lossy(&kind)
            ));
        }
        v.push((kind, &b[start..size]));
        b = &b[size..];
    }
    Ok(v)
}

pub(crate) fn find<'a>(boxes: &[Mp4Box<'a>], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes.iter().find(|(t, _)| t == kind).map(|(_, g)| *g)
}

pub(crate) struct Reader<'a> {
    b: &'a [u8],
    k: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Reader { b, k: 0 }
    }
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], Mp4Error> {
        if self.k + n > self.b.len() {
            return error("box too short");
        }
        let s = &self.b[self.k..self.k + n];
        self.k += n;
        Ok(s)
    }
    pub(crate) fn u8(&mut self) -> Result<u8, Mp4Error> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, Mp4Error> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(crate) fn u32(&mut self) -> Result<u32, Mp4Error> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(crate) fn u64(&mut self) -> Result<u64, Mp4Error> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.b[self.k..]
    }
}

/// `esds` descriptor length (7-bit pieces, at most 4 bytes).
fn descriptor_len(o: &mut Reader) -> Result<usize, Mp4Error> {
    let mut n = 0usize;
    for _ in 0..4 {
        let b = o.u8()?;
        n = (n << 7) | usize::from(b & 0x7F);
        if b & 0x80 == 0 {
            break;
        }
    }
    Ok(n)
}

/// `esds` (full box) → AudioSpecificConfig.
fn read_esds(g: &[u8]) -> Result<Vec<u8>, Mp4Error> {
    let mut o = Reader::new(g);
    o.u32()?; // version + flags
    if o.u8()? != 0x03 {
        return error("esds: no ES_Descriptor");
    }
    descriptor_len(&mut o)?;
    o.u16()?; // ES_ID
    let flags = o.u8()?;
    if flags & 0x80 != 0 {
        o.u16()?;
    }
    if flags & 0x40 != 0 {
        let n = o.u8()?;
        o.take(usize::from(n))?;
    }
    if flags & 0x20 != 0 {
        o.u16()?;
    }
    if o.u8()? != 0x04 {
        return error("esds: no DecoderConfigDescriptor");
    }
    descriptor_len(&mut o)?;
    let object = o.u8()?;
    if object != 0x40 && object != 0x67 {
        return error(format!(
            "audio codec is not AAC (object type 0x{object:02X})"
        ));
    }
    o.take(12)?; // stream type, buffer, bit rates
    if o.u8()? != 0x05 {
        return error("esds: no DecoderSpecificInfo");
    }
    let n = descriptor_len(&mut o)?;
    Ok(o.take(n)?.to_vec())
}

/// `stsd` → (asc, channels, sample rate).
pub(crate) fn read_stsd(g: &[u8]) -> Result<(Vec<u8>, u16, u32), Mp4Error> {
    let mut o = Reader::new(g);
    o.u32()?;
    if o.u32()? == 0 {
        return error("stsd empty");
    }
    let entries = child_boxes(o.rest())?;
    let (kind, body) = entries.first().ok_or(Mp4Error("stsd empty".into()))?;
    if kind != b"mp4a" {
        return error(format!(
            "audio entry is not mp4a: {}",
            String::from_utf8_lossy(kind)
        ));
    }
    let mut o = Reader::new(body);
    o.take(6)?; // reserved
    o.u16()?; // data reference
    let version = o.u16()?;
    o.take(6)?;
    let channels = o.u16()?;
    o.take(6)?; // sample size, pre-defined, reserved
    let sample_rate = o.u32()? >> 16;
    match version {
        1 => drop(o.take(16)?),
        2 => drop(o.take(36)?),
        _ => {}
    }
    let children = child_boxes(o.rest())?;
    let esds = find(&children, b"esds").ok_or(Mp4Error("no esds".into()))?;
    Ok((read_esds(esds)?, channels, sample_rate))
}

/// Sample table (stts + stsc + stsz + stco/co64).
fn build_samples(stbl: &[Mp4Box<'_>]) -> Result<Vec<Sample>, Mp4Error> {
    let get_box = |t: &[u8; 4]| {
        find(stbl, t).ok_or_else(|| Mp4Error(format!("no {}", String::from_utf8_lossy(t))))
    };
    // stsz
    let mut o = Reader::new(get_box(b"stsz")?);
    o.u32()?;
    let fixed = o.u32()?;
    let count = o.u32()? as usize;
    if count > 10_000_000 {
        return error("sample count too large");
    }
    let sizes: Vec<u32> = if fixed != 0 {
        vec![fixed; count]
    } else {
        (0..count).map(|_| o.u32()).collect::<Result<_, _>>()?
    };
    // stts
    let mut o = Reader::new(get_box(b"stts")?);
    o.u32()?;
    let n = o.u32()?;
    let mut times = Vec::with_capacity(count);
    let mut t = 0u64;
    for _ in 0..n {
        let entry_count = o.u32()?;
        let delta = o.u32()?;
        for _ in 0..entry_count {
            if times.len() == count {
                break;
            }
            times.push(t);
            t += u64::from(delta);
        }
    }
    if times.len() != count {
        return error("stts sample count does not match");
    }
    // stco / co64
    let chunks: Vec<u64> = if let Some(g) = find(stbl, b"stco") {
        let mut o = Reader::new(g);
        o.u32()?;
        let n = o.u32()?;
        (0..n)
            .map(|_| o.u32().map(u64::from))
            .collect::<Result<_, _>>()?
    } else {
        let mut o = Reader::new(get_box(b"co64")?);
        o.u32()?;
        let n = o.u32()?;
        (0..n).map(|_| o.u64()).collect::<Result<_, _>>()?
    };
    // stsc: (first chunk, samples per chunk)
    let mut o = Reader::new(get_box(b"stsc")?);
    o.u32()?;
    let n = o.u32()?;
    let mut runs = Vec::new();
    for _ in 0..n {
        let first = o.u32()?;
        let per_chunk = o.u32()?;
        o.u32()?;
        runs.push((first as usize, per_chunk as usize));
    }
    let mut v = Vec::with_capacity(count);
    for (pi, &pos) in chunks.iter().enumerate() {
        let no = pi + 1;
        let per_chunk = runs
            .iter()
            .rev()
            .find(|(first, _)| *first <= no)
            .map(|(_, a)| *a)
            .unwrap_or(0);
        let mut k = pos;
        for _ in 0..per_chunk {
            let i = v.len();
            if i == count {
                break;
            }
            v.push(Sample {
                pos: k,
                size: sizes[i],
                time: times[i],
            });
            k += u64::from(sizes[i]);
        }
    }
    if v.len() != count {
        return error(format!(
            "chunk table gives {} samples, stsz {count}",
            v.len()
        ));
    }
    Ok(v)
}

/// Audio track information from the body of the `moov` box.
pub fn read_moov(moov: &[u8]) -> Result<Mp4Info, Mp4Error> {
    let top = child_boxes(moov)?;
    if find(&top, b"mvex").is_some() {
        return error("fragmented MP4 is not supported");
    }
    for (kind, trak) in &top {
        if kind != b"trak" {
            continue;
        }
        let trak = child_boxes(trak)?;
        let Some(mdia) = find(&trak, b"mdia") else {
            continue;
        };
        let mdia = child_boxes(mdia)?;
        let Some(hdlr) = find(&mdia, b"hdlr") else {
            continue;
        };
        if hdlr.len() < 12 || &hdlr[8..12] != b"soun" {
            continue;
        }
        let mdhd = find(&mdia, b"mdhd").ok_or(Mp4Error("no mdhd".into()))?;
        let mut o = Reader::new(mdhd);
        let version = o.u8()?;
        o.take(3)?;
        o.take(if version == 1 { 16 } else { 8 })?;
        let timescale = o.u32()?;
        let minf = child_boxes(find(&mdia, b"minf").ok_or(Mp4Error("no minf".into()))?)?;
        let stbl = child_boxes(find(&minf, b"stbl").ok_or(Mp4Error("no stbl".into()))?)?;
        let (asc, channels, sample_rate) =
            read_stsd(find(&stbl, b"stsd").ok_or(Mp4Error("no stsd".into()))?)?;
        let samples = build_samples(&stbl)?;
        if samples.is_empty() {
            return error("no samples in the audio track");
        }
        return Ok(Mp4Info {
            asc,
            channels,
            sample_rate,
            timescale,
            samples,
        });
    }
    error("no audio track")
}

/// Where `moov` is, in the bytes read from the start of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoovLocation {
    /// The `moov` body is in this range: [start, end).
    Here { start: u64, end: u64 },
    /// `mdat` comes first; `moov` starts at this position at the earliest (must be downloaded
    /// separately).
    After { pos: u64 },
    /// More bytes are needed.
    NeedMore,
}

/// Finds `moov` by walking the top-level boxes (`prefix`: the first bytes of the file).
pub fn find_moov(prefix: &[u8]) -> Result<MoovLocation, Mp4Error> {
    let mut k = 0u64;
    let mut first = true;
    loop {
        let rest = &prefix[k as usize..];
        let Some((kind, start, size)) = box_header(rest) else {
            return Ok(MoovLocation::NeedMore);
        };
        if first && &kind != b"ftyp" {
            return error("no ftyp (not MP4)");
        }
        first = false;
        let Some(size) = size else {
            return error("top-level box without size");
        };
        if size < start as u64 {
            return error("invalid top-level box size");
        }
        match &kind {
            b"moov" => {
                if size > MAX_MOOV {
                    return error("moov too large");
                }
                return Ok(MoovLocation::Here {
                    start: k + start as u64,
                    end: k + size,
                });
            }
            b"mdat" => return Ok(MoovLocation::After { pos: k + size }),
            b"moof" => return error("fragmented MP4 is not supported"),
            _ => {}
        }
        k += size;
        if k as usize >= prefix.len() {
            return Ok(MoovLocation::NeedMore);
        }
    }
}

/// Helper that splits out the audio samples (in position order) while the file streams.
pub struct SampleSplitter {
    samples: Vec<Sample>,
    index: usize,
    buffer: Vec<u8>,
    /// Position of `buffer[0]` in the file.
    buffer_pos: u64,
}

impl SampleSplitter {
    /// `start`: index of the first wanted sample; the data fed must start at `samples[start].pos`.
    pub fn new(info: &Mp4Info, start: usize) -> Self {
        let mut samples = info.samples.clone();
        // Audio samples must be at increasing positions in the file (they are in progressive MP4).
        samples.sort_by_key(|o| o.pos);
        let buffer_pos = samples.get(start).map(|o| o.pos).unwrap_or(0);
        SampleSplitter {
            samples,
            index: start,
            buffer: Vec::new(),
            buffer_pos,
        }
    }

    /// The first byte that has to be downloaded.
    pub fn start(&self) -> u64 {
        self.buffer_pos
    }

    pub fn is_finished(&self) -> bool {
        self.index >= self.samples.len()
    }

    /// Consecutive bytes (from where the previous ones ended).
    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// The next ready sample and its data.
    pub fn next_sample(&mut self) -> Option<(Sample, Vec<u8>)> {
        let o = *self.samples.get(self.index)?;
        if o.pos < self.buffer_pos {
            // Out-of-order sample (should not happen); skip it.
            self.index += 1;
            return self.next_sample();
        }
        let start = (o.pos - self.buffer_pos) as usize;
        let end = start + o.size as usize;
        if self.buffer.len() < end {
            // Drop the (video) bytes in between so the buffer does not grow.
            if start > 0 && self.buffer.len() >= start {
                self.buffer.drain(..start);
                self.buffer_pos = o.pos;
            }
            return None;
        }
        let data = self.buffer[start..end].to_vec();
        self.buffer.drain(..end);
        self.buffer_pos = o.pos + u64::from(o.size);
        self.index += 1;
        Some((o, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRONT: &[u8] = include_bytes!("../tests/data/mp4-front.mp4");
    const BACK: &[u8] = include_bytes!("../tests/data/mp4-back.mp4");

    fn info(v: &[u8]) -> Mp4Info {
        match find_moov(v).unwrap() {
            MoovLocation::Here { start, end } => {
                read_moov(&v[start as usize..end as usize]).unwrap()
            }
            MoovLocation::After { pos } => {
                let Some((_, b, Some(s))) = box_header(&v[pos as usize..]) else {
                    panic!()
                };
                read_moov(&v[pos as usize + b..(pos + s) as usize]).unwrap()
            }
            MoovLocation::NeedMore => panic!("need more"),
        }
    }

    /// ffprobe: 174 audio packets, the first at position 2889 (front layout), 44.1 kHz two
    /// channels.
    #[test]
    fn audio_track() {
        let b = info(FRONT);
        assert_eq!(
            (b.sample_rate, b.channels, b.timescale),
            (44_100, 2, 44_100)
        );
        assert_eq!(b.samples.len(), 174);
        assert_eq!(b.samples[0].pos, 2889);
        assert_eq!(b.samples[0].size, 247);
        assert_eq!(b.samples[1].time - b.samples[0].time, 1024);
        assert!(b.asc.len() >= 2, "{:?}", b.asc);
        assert!(
            (3990..=4100).contains(&b.duration_ms()),
            "{}",
            b.duration_ms()
        );
        // A moov at the back gives the same table too (positions differ).
        let a = info(BACK);
        assert!(matches!(
            find_moov(BACK).unwrap(),
            MoovLocation::After { .. }
        ));
        assert_eq!(a.samples.len(), 174);
        let bs: Vec<u32> = a.samples.iter().map(|o| o.size).collect();
        assert_eq!(bs, b.samples.iter().map(|o| o.size).collect::<Vec<_>>());
    }

    #[test]
    fn moov_location_with_partial_data() {
        assert_eq!(find_moov(&FRONT[..10]).unwrap(), MoovLocation::NeedMore);
        assert!(matches!(
            find_moov(FRONT).unwrap(),
            MoovLocation::Here { .. }
        ));
        assert!(find_moov(b"\0\0\0\x08freeabcd").is_err());
    }

    #[test]
    fn sample_splitting_piecewise() {
        let b = info(FRONT);
        for piece in [1usize, 333, 1 << 20] {
            let mut a = SampleSplitter::new(&b, 0);
            let mut n = 0;
            for p in FRONT[a.start() as usize..].chunks(piece) {
                a.feed(p);
                while let Some((o, v)) = a.next_sample() {
                    assert_eq!(v, &FRONT[o.pos as usize..o.pos as usize + o.size as usize]);
                    n += 1;
                }
            }
            assert_eq!(n, 174);
            assert!(a.is_finished());
        }
    }

    #[test]
    fn start_from_middle() {
        let b = info(FRONT);
        let i = b.find_sample(2000);
        assert!(b.ms(b.samples[i].time) <= 2000 && b.ms(b.samples[i + 1].time) > 2000);
        let mut a = SampleSplitter::new(&b, i);
        a.feed(&FRONT[a.start() as usize..]);
        let (o, _) = a.next_sample().unwrap();
        assert_eq!(o, b.samples[i]);
        assert_eq!(b.find_sample(0), 0);
        assert_eq!(b.find_sample(10_000_000), 173);
    }

    #[test]
    fn aac_decoding() {
        let b = info(FRONT);
        let mut c = crate::aac::AacDecoder::new(&b.asc).unwrap();
        assert_eq!(c.sample_rate(), 44_100);
        let mut a = SampleSplitter::new(&b, 0);
        a.feed(&FRONT[a.start() as usize..]);
        let (mut samples, mut power) = (0usize, 0f64);
        while let Some((_, v)) = a.next_sample() {
            let pcm = c.decode(&v).unwrap();
            samples += pcm.len() / 2;
            power += pcm.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        }
        assert_eq!(samples, 174 * 1024);
        let rms = (power / (samples * 2) as f64).sqrt();
        // A sine of amplitude 0.3 → ~0.21 RMS.
        assert!((0.17..0.25).contains(&rms), "{rms}");
    }
}
