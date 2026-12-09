//! Opus encoder complexity: speed and fidelity per setting, to choose the re-encoding complexity.
//!
//! `cargo run --release -p rl-media --example opus_complexity -- music.f32 [kbps]`
//! Input: 48 kHz two-channel interleaved f32 PCM (`ffmpeg -i x -f f32le -ar 48000 -ac 2 x.f32`).
//! For each complexity: encode time per second of audio, and SNR / band-limited SNR (below
//! 12 kHz, where most of the audible error is) of the decoded output against the input.

use std::time::Instant;

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};

const FRAME: usize = 960;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: opus_complexity music.f32 [kbps]")?;
    let kbps: i32 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(160);
    let bytes = std::fs::read(path)?;
    let pcm: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let frames = pcm.len() / (FRAME * 2);
    let seconds = frames as f64 * 0.02;
    println!("{seconds:.1} s of audio, {kbps} kbps");
    println!("complexity  encode ms/s  decode ms/s  SNR dB  SNR<12k dB  kbps");
    for complexity in [10, 9, 8, 7, 6, 5, 4, 3, 2, 0] {
        let mut enc = Encoder::new(48_000, Channels::Stereo, Application::Audio)?;
        enc.set_bitrate(Bitrate::Bits(kbps * 1000))?;
        enc.set_signal(Signal::Music)?;
        enc.set_complexity(complexity)?;
        let lookahead = enc.get_lookahead()? as usize;
        let mut packets = Vec::with_capacity(frames);
        let t = Instant::now();
        for f in 0..frames {
            let s = &pcm[f * FRAME * 2..(f + 1) * FRAME * 2];
            packets.push(enc.encode_vec_float(s, 4000)?);
        }
        let encode = t.elapsed().as_secs_f64();
        let mut dec = Decoder::new(48_000, Channels::Stereo)?;
        let mut out = vec![0f32; frames * FRAME * 2];
        let t = Instant::now();
        for (f, p) in packets.iter().enumerate() {
            dec.decode_float(p, &mut out[f * FRAME * 2..(f + 1) * FRAME * 2], false)?;
        }
        let decode = t.elapsed().as_secs_f64();
        let bits: usize = packets.iter().map(|p| p.len() * 8).sum();
        let (snr, snr_low) = snr(&pcm, &out, lookahead);
        println!(
            "{complexity:>10}  {:>11.2}  {:>11.2}  {snr:>6.2}  {snr_low:>10.2}  {:>4.0}",
            encode * 1000.0 / seconds,
            decode * 1000.0 / seconds,
            bits as f64 / seconds / 1000.0
        );
    }
    Ok(())
}

/// Whole-band SNR, and SNR after a simple low-pass (one-pole pair at ~12 kHz) applied to both
/// signals. `delay`: encoder lookahead in samples per channel.
fn snr(input: &[f32], output: &[f32], delay: usize) -> (f64, f64) {
    let n = output.len() / 2 - delay;
    let a = 1.0 - (-2.0 * std::f64::consts::PI * 12_000.0 / 48_000.0).exp();
    let (mut s, mut e, mut sl, mut el) = (0.0, 0.0, 0.0, 0.0);
    let mut lp = [[0.0f64; 2]; 2];
    let mut lq = [[0.0f64; 2]; 2];
    for i in 0..n {
        for c in 0..2 {
            let x = f64::from(input[i * 2 + c]);
            let y = f64::from(output[(i + delay) * 2 + c]);
            s += x * x;
            e += (x - y) * (x - y);
            lp[c][0] += a * (x - lp[c][0]);
            lp[c][1] += a * (lp[c][0] - lp[c][1]);
            lq[c][0] += a * (y - lq[c][0]);
            lq[c][1] += a * (lq[c][0] - lq[c][1]);
            sl += lp[c][1] * lp[c][1];
            el += (lp[c][1] - lq[c][1]) * (lp[c][1] - lq[c][1]);
        }
    }
    (10.0 * (s / e).log10(), 10.0 * (sl / el).log10())
}
