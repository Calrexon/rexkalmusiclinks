//! Decoding the libvorbis fixtures (`tests/data/vorbis-*.ogg`). Accuracy against ffmpeg is
//! measured with `examples/vorbis_compare.rs` (136 dB SNR on these); here: the structure, the
//! tones that must come out, and that damaged input never panics.

use super::*;
use crate::ogg::OggReader;

const STEREO: &[u8] = include_bytes!("../../tests/data/vorbis-stereo.ogg");
const CLICKS: &[u8] = include_bytes!("../../tests/data/vorbis-mono-clicks.ogg");

fn packets(file: &[u8]) -> Vec<Vec<u8>> {
    let mut r = OggReader::vorbis();
    for c in file.chunks(1_000) {
        r.feed(c);
    }
    std::iter::from_fn(|| r.next_packet()).collect()
}

fn decode(file: &[u8]) -> (VorbisInfo, Vec<f32>) {
    let p = packets(file);
    let mut d = VorbisDecoder::new(&p[0], &p[2]).unwrap();
    let mut out = Vec::new();
    for x in &p[3..] {
        d.decode(x, &mut out).unwrap();
    }
    (d.info(), out)
}

/// Power of `freq` in `x` (Goertzel), relative to the total power.
fn tone(x: &[f32], rate: u32, freq: f32) -> f32 {
    let w = 2.0 * std::f32::consts::PI * freq / rate as f32;
    let (mut s1, mut s2) = (0f32, 0f32);
    for &v in x {
        let s = v + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let p = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    let total: f32 = x.iter().map(|v| v * v).sum();
    p / (total * x.len() as f32 / 2.0).max(1e-9)
}

#[test]
fn stereo_tones() {
    let (info, out) = decode(STEREO);
    assert_eq!((info.channels, info.rate), (2, 44_100));
    assert_eq!(packets(STEREO).iter().filter(|p| is_header(p)).count(), 3);
    // 2 s, plus the last block's tail (no end trimming here).
    let frames = out.len() / 2;
    assert!((88_200..=89_300).contains(&frames), "{frames}");
    // The first half second: 330 Hz left, 331 Hz right.
    let left: Vec<f32> = out[4_410 * 2..22_050 * 2]
        .iter()
        .step_by(2)
        .copied()
        .collect();
    assert!(
        tone(&left, 44_100, 330.0) > 0.5,
        "{}",
        tone(&left, 44_100, 330.0)
    );
    assert!(tone(&left, 44_100, 1_000.0) < 0.01);
    let rms = (left.iter().map(|v| v * v).sum::<f32>() / left.len() as f32).sqrt();
    assert!((0.18..0.25).contains(&rms), "{rms}");
}

#[test]
fn short_blocks_and_mono() {
    let (info, out) = decode(CLICKS);
    assert_eq!((info.channels, info.rate), (1, 44_100));
    assert!(info.block0 < info.block1);
    // Both block sizes are used (mode bit after the packet type bit).
    let modes: Vec<u8> = packets(CLICKS)[3..]
        .iter()
        .map(|p| (p[0] >> 1) & 1)
        .collect();
    assert!(modes.contains(&0) && modes.contains(&1), "{modes:?}");
    // Clicks of 0.8 every 250 ms: loud peaks there, quiet tone between.
    let peak = out[..11_025].iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(peak > 0.5, "{peak}");
    let quiet = out[2_000..10_000].iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(quiet < 0.2, "{quiet}");
}

#[test]
fn channel_order() {
    assert_eq!(wav_order(6), &[0, 2, 1, 5, 3, 4]);
    assert_eq!(wav_order(2), &[0, 1]);
    for n in 1..=8 {
        let m = wav_order(n);
        assert_eq!(m.len(), n.max(4).min(n.max(1)).max(m.len()));
        let mut s = m.to_vec();
        s.sort();
        assert!(s.windows(2).all(|w| w[0] != w[1]));
    }
}

#[test]
fn damaged_input_does_not_panic() {
    let p = packets(STEREO);
    // Cut or flipped setup headers: an error, not a panic.
    for cut in (0..p[2].len()).step_by(37) {
        let _ = VorbisDecoder::new(&p[0], &p[2][..cut]);
    }
    for at in (7..p[2].len()).step_by(53) {
        let mut s = p[2].clone();
        s[at] ^= 0xA5;
        if let Ok(mut d) = VorbisDecoder::new(&p[0], &s) {
            let mut out = Vec::new();
            for x in &p[3..20] {
                let _ = d.decode(x, &mut out);
            }
        }
    }
    // Damaged audio packets: decoded as far as they go.
    let mut d = VorbisDecoder::new(&p[0], &p[2]).unwrap();
    let mut out = Vec::new();
    let mut x: u32 = 7;
    for (i, pk) in p[3..].iter().enumerate() {
        let mut b = pk.clone();
        match i % 3 {
            0 => b.truncate(b.len() / 2),
            1 => {
                for _ in 0..4 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let at = x as usize % b.len().max(1);
                    if let Some(v) = b.get_mut(at) {
                        *v ^= (x >> 8) as u8;
                    }
                }
            }
            _ => b = vec![0; 3],
        }
        let _ = d.decode(&b, &mut out);
    }
    assert!(out.iter().all(|v| v.is_finite()));
    assert!(read_info(&p[0][..20]).is_err());
}

#[test]
fn setup_memory_is_bounded() {
    let p = packets(STEREO);
    assert!(VorbisDecoder::with_budget(&p[0], &p[2], SETUP_BUDGET).is_ok());
    let e = VorbisDecoder::with_budget(&p[0], &p[2], 1_000)
        .err()
        .unwrap();
    assert!(e.contains("too large"), "{e}");
}
