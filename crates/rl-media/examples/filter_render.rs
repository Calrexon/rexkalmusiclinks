//! Renders a WebM/Opus file through the engine's filter path (decode → filters → Opus encode)
//! and writes the result as a 16-bit stereo WAV, decoded again — exactly what a listener gets.
//! Used to check filters by ear outside Discord.
//!
//! `cargo run --release -p rl-media --example filter_render -- <in.webm> <out.wav> [8d|bassboost|nightcore|vaporwave|slowedreverb|<filters JSON>] [seconds]`

use std::io::Write;

use opus::{Channels, Decoder};
use rl_media::filter::{FilterConfig, FilterPath};
use rl_media::webm::Parser;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (input, output) = match (args.first(), args.get(1)) {
        (Some(i), Some(o)) => (i, o),
        _ => return Err("usage: filter_render <in.webm> <out.wav> [filter] [seconds]".into()),
    };
    let filter = args.get(2).map(String::as_str).unwrap_or("8d");
    let seconds: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(30.0);

    let mut config = FilterConfig::default();
    match filter {
        "8d" => config.rotation_hz = 0.125,
        "bassboost" => {
            for (b, g) in [
                (0, 0.25),
                (1, 0.25),
                (2, 0.2),
                (3, 0.15),
                (4, 0.1),
                (5, 0.05),
            ] {
                config.equalizer[b] = g;
            }
        }
        "slowedreverb" => {
            config.timescale.speed = 0.85;
            config.timescale.pitch = 0.85;
            config.reverb = Some(rl_media::filter::config::ReverbConfig {
                room_size: 0.8,
                damping: 0.5,
                width: 1.0,
                wet: 0.35,
                dry: 0.65,
            });
        }
        "nightcore" => {
            config.timescale.speed = 1.25;
            config.timescale.pitch = 1.25;
        }
        "vaporwave" => {
            config.timescale.speed = 0.85;
            config.timescale.pitch = 0.85;
        }
        // Any Lavalink `filters` object, e.g. '{"karaoke":{}}' or '{"tremolo":{"depth":0.75}}'.
        f => {
            let v: serde_json::Value =
                serde_json::from_str(f).map_err(|_| format!("unknown filter: {f}"))?;
            let (c, warnings) = FilterConfig::parse(&v);
            if !warnings.is_empty() {
                return Err(format!("{warnings:?}"));
            }
            config = c;
        }
    }

    let data = std::fs::read(input).map_err(|e| e.to_string())?;
    let mut parser = Parser::new();
    parser.feed(&data);
    let mut path = FilterPath::new()?;
    path.open([])?;
    let mut decoder = Decoder::new(48_000, Channels::Stereo).map_err(|e| e.to_string())?;
    let mut pcm = vec![0f32; 5760 * 2];
    let mut samples: Vec<i16> = Vec::new();
    let limit = (seconds * 48_000.0) as usize * 2;
    while samples.len() < limit {
        let Some(block) = parser.next_block().map_err(|e| e.to_string())? else {
            break;
        };
        // Only the Opus track (the header has been parsed by the time blocks arrive).
        if parser
            .info()
            .opus_track()
            .is_some_and(|t| block.track != t.number)
        {
            continue;
        }
        path.feed(&block.data, &config, 1.0)?;
        while let Some(frame) = path.next_frame()? {
            let n = decoder
                .decode_float(&frame, &mut pcm, false)
                .map_err(|e| e.to_string())?;
            samples.extend(
                pcm[..n * 2]
                    .iter()
                    .map(|x| (x.clamp(-1.0, 1.0) * 32767.0) as i16),
            );
        }
    }
    samples.truncate(limit.min(samples.len()));

    let mut f = std::fs::File::create(output).map_err(|e| e.to_string())?;
    let bytes = (samples.len() * 2) as u32;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + bytes).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&2u16.to_le_bytes()); // stereo
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    h.extend_from_slice(&4u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&bytes.to_le_bytes());
    f.write_all(&h).map_err(|e| e.to_string())?;
    for s in &samples {
        f.write_all(&s.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    println!(
        "{} s of '{filter}' written to {output}",
        samples.len() / 2 / 48_000
    );
    Ok(())
}
