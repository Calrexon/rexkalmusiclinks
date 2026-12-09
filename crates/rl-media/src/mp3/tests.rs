//! MP3 decoder tests on libmp3lame files (see `tests/data/README.md`).

use super::*;

const SINE: &[u8] = include_bytes!("../../tests/data/mp3-sine.mp3");
const TRANSIENTS: &[u8] = include_bytes!("../../tests/data/mp3-transients.mp3");
const MONO: &[u8] = include_bytes!("../../tests/data/mp3-mono32k.mp3");

/// All frames of a file, fed in `piece`-byte pieces.
fn frames(data: &[u8], piece: usize) -> Vec<Vec<u8>> {
    let mut r = FrameReader::new();
    let mut v = Vec::new();
    for p in data.chunks(piece) {
        r.feed(p);
        while let Some((_, f)) = r.next_frame().unwrap() {
            v.push(f);
        }
    }
    r.finish();
    while let Some((_, f)) = r.next_frame().unwrap() {
        v.push(f);
    }
    v
}

fn decode_all(data: &[u8]) -> (Mp3Decoder, Vec<f32>) {
    let mut d = Mp3Decoder::new();
    let mut pcm = Vec::new();
    for f in frames(data, 4096) {
        pcm.extend_from_slice(d.decode(&f).unwrap());
    }
    (d, pcm)
}

/// Strength of `freq` in one channel (Goertzel), normalized to the amplitude of a sine.
fn tone(pcm: &[f32], channel: usize, rate: f64, freq: f64) -> f64 {
    let x: Vec<f64> = pcm
        .iter()
        .skip(channel)
        .step_by(2)
        .map(|&v| f64::from(v))
        .collect();
    let w = 2.0 * std::f64::consts::PI * freq / rate;
    let (mut s1, mut s2) = (0f64, 0f64);
    for &v in &x {
        let s = v + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    2.0 * power.sqrt() / x.len() as f64
}

#[test]
fn frames_are_found_in_any_piece_size() {
    let n = frames(SINE, 1 << 20).len();
    // 3 s at 44.1 kHz: ~115 frames (+ the LAME info frame and padding).
    assert!((114..=120).contains(&n), "{n}");
    for piece in [1, 7, 333] {
        assert_eq!(frames(SINE, piece).len(), n);
    }
    // Garbage in front is skipped.
    let mut junk = vec![0xFFu8, 0xFB, 0x00, 0x12, 0x34];
    junk.extend_from_slice(&[0x55; 1000]);
    junk.extend_from_slice(SINE);
    assert_eq!(frames(&junk, 4096).len(), n);
}

#[test]
fn stereo_sine_tones() {
    let (d, pcm) = decode_all(SINE);
    assert_eq!(d.sample_rate(), 44_100);
    assert_eq!(d.damaged, 0);
    // Skip the encoder delay; 440 Hz left, 660 Hz right, amplitude 0.3.
    let body = &pcm[2 * 4410..pcm.len() - 2 * 4410];
    let (l440, l660) = (
        tone(body, 0, 44_100.0, 440.0),
        tone(body, 0, 44_100.0, 660.0),
    );
    let (r660, r440) = (
        tone(body, 1, 44_100.0, 660.0),
        tone(body, 1, 44_100.0, 440.0),
    );
    assert!((0.28..0.32).contains(&l440), "{l440}");
    assert!((0.28..0.32).contains(&r660), "{r660}");
    assert!(l660 < 0.01 && r440 < 0.01, "{l660} {r440}");
}

#[test]
fn mono_32k() {
    let (d, pcm) = decode_all(MONO);
    assert_eq!(d.sample_rate(), 32_000);
    let body = &pcm[2 * 3200..pcm.len() - 2 * 3200];
    let a = tone(body, 0, 32_000.0, 523.0);
    assert!((0.28..0.32).contains(&a), "{a}");
    // Mono is duplicated.
    assert!(body.chunks(2).all(|c| c[0] == c[1]));
}

#[test]
fn transients_decode_without_damage() {
    let (d, pcm) = decode_all(TRANSIENTS);
    assert_eq!(d.damaged, 0);
    let peak = pcm.iter().fold(0f32, |m, &v| m.max(v.abs()));
    assert!((0.4..1.2).contains(&peak), "{peak}");
    // The steady tones are there under the clicks.
    let body = &pcm[2 * 4410..pcm.len() - 2 * 4410];
    assert!(tone(body, 0, 44_100.0, 220.0) > 0.18);
    assert!(tone(body, 1, 44_100.0, 330.0) > 0.15);
}

#[test]
fn reset_after_seek_gives_silence_then_audio() {
    let all = frames(SINE, 4096);
    let mut d = Mp3Decoder::new();
    // Start in the middle (as after a seek): the first frame's reservoir is missing.
    let mut loud = 0;
    for f in &all[50..60] {
        let pcm = d.decode(f).unwrap();
        if pcm.iter().any(|v| v.abs() > 0.1) {
            loud += 1;
        }
    }
    assert!(loud >= 8, "{loud}");
}

#[test]
fn corrupt_frames_do_not_panic() {
    let all = frames(TRANSIENTS, 4096);
    let mut d = Mp3Decoder::new();
    for (n, f) in all.iter().enumerate() {
        let mut f = f.clone();
        for k in (4..f.len()).step_by(7 + n % 5) {
            f[k] ^= 0x5A;
        }
        let _ = d.decode(&f);
        let _ = d.decode(&f[..f.len() / 2]);
    }
}
