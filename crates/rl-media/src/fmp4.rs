//! Fragmented MP4 (ISO/IEC 14496-12 §8.8): the init segment and media segments of an HLS stream
//! (SoundCloud's AAC transcodings). The code is ours; it shares the box helpers of [`crate::mp4`].
//!
//! - [`read_init`]: from the init segment (`ftyp` + `moov` with `mvex`) the audio track's
//!   AudioSpecificConfig, timescale and `trex` defaults. Its sample tables are empty, so
//!   [`crate::mp4::read_moov`] cannot be used.
//! - [`read_segment`]: the audio samples of one media segment (`styp`/`sidx` skipped; every
//!   `moof` + `mdat` pair). Sample durations and sizes come from `trun`, else `tfhd`, else `trex`;
//!   data offsets follow the `tfhd` / `trun` flags (base = the `moof` start unless an explicit
//!   base offset is given).

use crate::mp4::{Mp4Error, Reader, box_header, child_boxes, error, find, read_stsd};

/// Audio track of a fragmented MP4, from the init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragInit {
    /// AudioSpecificConfig.
    pub asc: Vec<u8>,
    pub channels: u16,
    pub sample_rate: u32,
    pub timescale: u32,
    pub track_id: u32,
    /// `trex` defaults (0 = none).
    pub default_duration: u32,
    pub default_size: u32,
}

impl FragInit {
    pub fn ms(&self, time: u64) -> u64 {
        (u128::from(time) * 1000 / u128::from(self.timescale.max(1))) as u64
    }
}

/// An audio sample of a media segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragSample {
    /// Decode time, in the track timescale.
    pub time: u64,
    /// In the track timescale.
    pub duration: u32,
    pub data: Vec<u8>,
}

/// Reads the init segment.
pub fn read_init(init: &[u8]) -> Result<FragInit, Mp4Error> {
    let top = child_boxes(init)?;
    let moov = child_boxes(find(&top, b"moov").ok_or(Mp4Error("init: no moov".into()))?)?;
    for (kind, trak) in &moov {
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
        let tkhd = find(&trak, b"tkhd").ok_or(Mp4Error("no tkhd".into()))?;
        let mut o = Reader::new(tkhd);
        let version = o.u8()?;
        o.take(3)?;
        o.take(if version == 1 { 16 } else { 8 })?;
        let track_id = o.u32()?;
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
        let (mut default_duration, mut default_size) = (0, 0);
        if let Some(mvex) = find(&moov, b"mvex") {
            for (kind, trex) in child_boxes(mvex)? {
                if &kind != b"trex" {
                    continue;
                }
                let mut o = Reader::new(trex);
                o.u32()?; // version + flags
                if o.u32()? != track_id {
                    continue;
                }
                o.u32()?; // default sample description index
                default_duration = o.u32()?;
                default_size = o.u32()?;
            }
        }
        if timescale == 0 {
            return error("timescale is 0");
        }
        return Ok(FragInit {
            asc,
            channels,
            sample_rate,
            timescale,
            track_id,
            default_duration,
            default_size,
        });
    }
    error("init: no audio track")
}

/// `tfhd` of a track fragment.
struct Tfhd {
    track_id: u32,
    base_offset: Option<u64>,
    default_duration: Option<u32>,
    default_size: Option<u32>,
}

fn read_tfhd(b: &[u8]) -> Result<Tfhd, Mp4Error> {
    let mut o = Reader::new(b);
    let flags = o.u32()? & 0x00FF_FFFF;
    let track_id = o.u32()?;
    let base_offset = if flags & 0x01 != 0 {
        Some(o.u64()?)
    } else {
        None
    };
    if flags & 0x02 != 0 {
        o.u32()?; // sample description index
    }
    let default_duration = if flags & 0x08 != 0 {
        Some(o.u32()?)
    } else {
        None
    };
    let default_size = if flags & 0x10 != 0 {
        Some(o.u32()?)
    } else {
        None
    };
    Ok(Tfhd {
        track_id,
        base_offset,
        default_duration,
        default_size,
    })
}

/// Most samples accepted in one segment (a 10 s AAC segment has ~430).
const MAX_SAMPLES: u32 = 1_000_000;

/// The audio samples of one media segment, in decode order. `start_time`: decode time of the
/// first sample if the segment has no `tfdt` (the end of the previous segment).
pub fn read_segment(
    segment: &[u8],
    init: &FragInit,
    start_time: u64,
) -> Result<Vec<FragSample>, Mp4Error> {
    let mut v = Vec::new();
    let mut time = start_time;
    let mut k = 0usize;
    while k < segment.len() {
        let Some((kind, header, size)) = box_header(&segment[k..]) else {
            return error("truncated box header");
        };
        let size = size.map_or(segment.len() - k, |s| s as usize);
        if size < header || k + size > segment.len() {
            return error(format!(
                "invalid box size: {}",
                String::from_utf8_lossy(&kind)
            ));
        }
        if &kind == b"moof" {
            time = read_moof(
                segment,
                k,
                &segment[k + header..k + size],
                init,
                time,
                &mut v,
            )?;
        }
        k += size;
    }
    Ok(v)
}

/// One `moof` (body `moof`, starting at `moof_start` in `segment`); the samples are appended to
/// `out`. Returns the decode time after the last sample.
fn read_moof(
    segment: &[u8],
    moof_start: usize,
    moof: &[u8],
    init: &FragInit,
    mut time: u64,
    out: &mut Vec<FragSample>,
) -> Result<u64, Mp4Error> {
    for (kind, traf) in child_boxes(moof)? {
        if &kind != b"traf" {
            continue;
        }
        let traf = child_boxes(traf)?;
        let tfhd = read_tfhd(find(&traf, b"tfhd").ok_or(Mp4Error("traf: no tfhd".into()))?)?;
        if tfhd.track_id != init.track_id {
            continue;
        }
        if let Some(tfdt) = find(&traf, b"tfdt") {
            let mut o = Reader::new(tfdt);
            let version = o.u8()?;
            o.take(3)?;
            time = if version == 1 {
                o.u64()?
            } else {
                u64::from(o.u32()?)
            };
        }
        let base = tfhd.base_offset.unwrap_or(moof_start as u64);
        let duration0 = tfhd.default_duration.unwrap_or(init.default_duration);
        let size0 = tfhd.default_size.unwrap_or(init.default_size);
        // Without a data offset, a run continues where the previous one ended.
        let mut next = base;
        for (kind, trun) in &traf {
            if kind != b"trun" {
                continue;
            }
            let mut o = Reader::new(trun);
            let flags = o.u32()? & 0x00FF_FFFF;
            let count = o.u32()?;
            if count > MAX_SAMPLES {
                return error("trun: too many samples");
            }
            let mut pos = if flags & 0x01 != 0 {
                let d = o.u32()? as i32;
                base.checked_add_signed(i64::from(d))
                    .ok_or(Mp4Error("trun: bad data offset".into()))?
            } else {
                next
            };
            if flags & 0x04 != 0 {
                o.u32()?; // first sample flags
            }
            for _ in 0..count {
                let duration = if flags & 0x100 != 0 {
                    o.u32()?
                } else {
                    duration0
                };
                let size = if flags & 0x200 != 0 { o.u32()? } else { size0 };
                if flags & 0x400 != 0 {
                    o.u32()?;
                }
                if flags & 0x800 != 0 {
                    o.u32()?;
                }
                let start = pos as usize;
                let end = start
                    .checked_add(size as usize)
                    .filter(|&e| e <= segment.len())
                    .ok_or(Mp4Error("sample data past the end of the segment".into()))?;
                if size == 0 {
                    return error("sample without size");
                }
                out.push(FragSample {
                    time,
                    duration,
                    data: segment[start..end].to_vec(),
                });
                time = time.saturating_add(u64::from(duration));
                pos = end as u64;
            }
            next = pos;
        }
    }
    Ok(time)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: &[u8] = include_bytes!("../tests/data/hls/init.mp4");
    const SEGMENTS: [&[u8]; 3] = [
        include_bytes!("../tests/data/hls/data000.m4s"),
        include_bytes!("../tests/data/hls/data001.m4s"),
        include_bytes!("../tests/data/hls/data002.m4s"),
    ];

    /// ffmpeg: 12 s of a 440 Hz sine, 44.1 kHz stereo AAC-LC, HLS fMP4 with 5 s segments:
    /// `ffmpeg -f lavfi -i "aevalsrc=0.3*sin(2*PI*440*t):s=44100:d=12" -ac 2 -c:a aac -b:a 32k
    /// -f hls -hls_segment_type fmp4 -hls_time 5 -hls_playlist_type vod
    /// -hls_fmp4_init_filename init.mp4 -hls_segment_filename "data%03d.m4s" index.m3u8`
    #[test]
    fn init_segment() {
        let i = read_init(INIT).unwrap();
        assert_eq!(
            (i.sample_rate, i.channels, i.timescale),
            (44_100, 2, 44_100)
        );
        assert!(i.asc.len() >= 2);
        assert!(crate::mp4::read_moov(&INIT[8..]).is_err());
    }

    #[test]
    fn segments_are_continuous_and_decode() {
        let init = read_init(INIT).unwrap();
        let mut decoder = crate::aac::AacDecoder::new(&init.asc).unwrap();
        let mut end = 0u64;
        let (mut samples, mut power) = (0usize, 0f64);
        for s in SEGMENTS {
            let v = read_segment(s, &init, end).unwrap();
            assert!(!v.is_empty());
            assert_eq!(v[0].time, end, "a segment starts where the previous ended");
            for w in v.windows(2) {
                assert_eq!(w[1].time - w[0].time, 1024);
                assert_eq!(w[0].duration, 1024);
            }
            let last = v.last().unwrap();
            end = last.time + u64::from(last.duration);
            for x in &v {
                let pcm = decoder.decode(&x.data).unwrap();
                samples += pcm.len() / 2;
                power += pcm.iter().map(|&p| f64::from(p).powi(2)).sum::<f64>();
            }
        }
        // ~12 s (+ the encoder's priming frames).
        let ms = init.ms(end);
        assert!((12_000..12_200).contains(&ms), "{ms}");
        let rms = (power / (samples * 2) as f64).sqrt();
        // A mono sine of amplitude 0.3 (~0.21 RMS), upmixed to stereo by ffmpeg at -3 dB → ~0.15.
        assert!((0.13..0.17).contains(&rms), "{rms}");
    }

    #[test]
    fn corrupt_input_is_an_error_not_a_panic() {
        let init = read_init(INIT).unwrap();
        let s = SEGMENTS[0];
        for cut in [7, 50, 200, s.len() / 2, s.len() - 1] {
            let _ = read_segment(&s[..cut], &init, 0);
        }
        let mut bad = s.to_vec();
        for k in (0..bad.len().min(2000)).step_by(37) {
            bad[k] ^= 0xFF;
            let _ = read_segment(&bad, &init, 0);
        }
        assert!(read_init(&INIT[..100]).is_err());
    }
}
