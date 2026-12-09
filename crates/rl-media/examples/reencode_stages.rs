//! Where the time of the re-encoding path goes (a volume other than 100, no filters): Opus
//! decode, the (empty) filter chain, gain, peak limiter and Opus encode, each timed on its own,
//! then the encoder at every complexity and in the CELT-only mode, with the fidelity of each.
//!
//! `cargo run --release -p rl-media --example reencode_stages -- <in.webm> [seconds] [volume]`
//! Input: a WebM/Opus file as YouTube serves it. Times are ms of CPU per second of audio.

use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use rl_media::filter::limiter::Limiter;
use rl_media::filter::{FilterConfig, FilterPath, PcmChain};
use rl_media::webm::Parser;

const FRAME: usize = 960;
const BIT_RATE: i32 = 160_000;

fn packets(data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut parser = Parser::new();
    parser.feed(data);
    let mut v = Vec::new();
    while let Some(block) = parser.next_block().map_err(|e| e.to_string())? {
        if parser
            .info()
            .opus_track()
            .is_some_and(|t| block.track != t.number)
        {
            continue;
        }
        v.push(block.data.to_vec());
    }
    Ok(v)
}

fn ms(d: Duration, seconds: f64) -> f64 {
    d.as_secs_f64() * 1000.0 / seconds
}

/// SNR of `output` against `input`, `delay` samples per channel later, below ~12 kHz and whole.
fn snr(input: &[f32], output: &[f32], delay: usize) -> (f64, f64) {
    let n = (output.len() / 2).min(input.len() / 2) - delay;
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

/// Encodes `pcm` (whole 20 ms frames); returns ms per second, the two SNRs and kbps.
fn encode(
    pcm: &[f32],
    application: Application,
    complexity: i32,
) -> Result<(f64, f64, f64, f64), String> {
    let e = |x: opus::Error| x.to_string();
    let frames = pcm.len() / (FRAME * 2);
    let seconds = frames as f64 * 0.02;
    let mut enc = Encoder::new(48_000, Channels::Stereo, application).map_err(e)?;
    enc.set_bitrate(Bitrate::Bits(BIT_RATE)).map_err(e)?;
    enc.set_signal(Signal::Music).map_err(e)?;
    enc.set_complexity(complexity).map_err(e)?;
    let lookahead = enc.get_lookahead().map_err(e)? as usize;
    let mut out = Vec::with_capacity(frames);
    let t = Instant::now();
    for f in 0..frames {
        out.push(
            enc.encode_vec_float(&pcm[f * FRAME * 2..(f + 1) * FRAME * 2], 4000)
                .map_err(e)?,
        );
    }
    let took = t.elapsed();
    let mut dec = Decoder::new(48_000, Channels::Stereo).map_err(e)?;
    let mut back = vec![0f32; frames * FRAME * 2];
    for (f, p) in out.iter().enumerate() {
        dec.decode_float(p, &mut back[f * FRAME * 2..(f + 1) * FRAME * 2], false)
            .map_err(e)?;
    }
    let bits: usize = out.iter().map(|p| p.len() * 8).sum();
    let (whole, low) = snr(pcm, &back, lookahead);
    Ok((
        ms(took, seconds),
        whole,
        low,
        bits as f64 / seconds / 1000.0,
    ))
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = args
        .first()
        .ok_or("usage: reencode_stages <in.webm> [seconds] [volume]")?;
    let seconds: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(120.0);
    let volume: f32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.3);
    let source = packets(&std::fs::read(input).map_err(|e| e.to_string())?)?;
    let config = FilterConfig::default();

    // The stages one by one, as `FilterPath::feed` runs them, the file looped.
    let mut decoder = Decoder::new(48_000, Channels::Stereo).map_err(|e| e.to_string())?;
    let mut chain = PcmChain::new(&config);
    let mut limiter = Limiter::new();
    let mut pcm = vec![0f32; FRAME * 2 * 6];
    let mut temp = Vec::new();
    let mut gained: Vec<f32> = Vec::new();
    let mut t = [Duration::ZERO; 4];
    let mut done = 0f64;
    'all: loop {
        for p in &source {
            let a = Instant::now();
            let n = decoder
                .decode_float(p, &mut pcm, false)
                .map_err(|e| e.to_string())?;
            let b = Instant::now();
            temp.clear();
            chain.update(&config);
            chain.process(&pcm[..n * 2], &mut temp);
            let c = Instant::now();
            for x in &mut temp {
                *x *= volume;
            }
            let d = Instant::now();
            limiter.process(&mut temp);
            let e = Instant::now();
            t[0] += b - a;
            t[1] += c - b;
            t[2] += d - c;
            t[3] += e - d;
            gained.extend_from_slice(&temp);
            done += n as f64 / 48_000.0;
            if done >= seconds {
                break 'all;
            }
        }
    }
    gained.truncate(gained.len() / (FRAME * 2) * FRAME * 2);
    println!(
        "{done:.1} s of audio, {} packets in the file, volume {volume}",
        source.len()
    );
    println!("\nstage             ms per s");
    for (name, d) in ["Opus decode", "filter chain", "gain", "peak limiter"]
        .iter()
        .zip(t)
    {
        println!("{name:<16} {:>9.3}", ms(d, done));
    }

    println!("\nencoder                 ms per s  SNR dB  SNR<12k dB  kbps");
    for complexity in [10, 8, 7, 6, 5, 4, 3, 2, 1, 0] {
        let (time, whole, low, kbps) = encode(&gained, Application::Audio, complexity)?;
        println!(
            "audio, complexity {complexity:<2}   {time:>9.3}  {whole:>6.2}  {low:>10.2}  {kbps:>4.0}"
        );
    }
    for complexity in [6, 4, 2, 0] {
        let (time, whole, low, kbps) = encode(&gained, Application::LowDelay, complexity)?;
        println!(
            "CELT only, complexity {complexity} {time:>8.3}  {whole:>6.2}  {low:>10.2}  {kbps:>4.0}"
        );
    }

    // The whole path as the player runs it (default complexity, or RL_OPUS_COMPLEXITY).
    let mut path = FilterPath::new()?;
    path.open([])?;
    let mut out = 0f64;
    let started = Instant::now();
    'path: loop {
        for p in &source {
            path.feed(p, &config, volume)?;
            while path.next_frame()?.is_some() {
                out += 0.02;
            }
            if out >= seconds {
                break 'path;
            }
        }
    }
    println!(
        "\nwhole path (FilterPath) {:>8.3} ms per s",
        ms(started.elapsed(), out)
    );
    Ok(())
}
