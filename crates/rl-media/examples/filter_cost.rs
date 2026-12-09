//! CPU cost of each filter on the engine's filter path (decode → filters → Opus encode), per
//! second of audio. The baseline is the path with only the player volume changed: decoding and
//! encoding again with nothing else to do. A filter's own cost is its time minus the baseline.
//!
//! `cargo run --release -p rl-media --example filter_cost -- <in.webm> [seconds]`

use std::time::Instant;

use rl_media::filter::{FilterConfig, FilterPath};
use rl_media::webm::Parser;
use serde_json::json;

fn presets() -> Vec<(&'static str, serde_json::Value)> {
    let gains = [0.25, 0.25, 0.2, 0.15, 0.1, 0.05];
    let eq: Vec<_> = gains
        .iter()
        .enumerate()
        .map(|(b, g)| json!({"band": b, "gain": g}))
        .collect();
    vec![
        ("8d (rotation)", json!({"rotation": {"rotationHz": 0.125}})),
        ("bassboost (equalizer)", json!({"equalizer": eq})),
        (
            "nightcore (timescale)",
            json!({"timescale": {"speed": 1.25, "pitch": 1.25}}),
        ),
        ("karaoke", json!({"karaoke": {}})),
        (
            "tremolo",
            json!({"tremolo": {"frequency": 4, "depth": 0.75}}),
        ),
        (
            "vibrato",
            json!({"vibrato": {"frequency": 4, "depth": 0.75}}),
        ),
        (
            "distortion",
            json!({"distortion": {"sinScale": 0.5, "scale": 1.5}}),
        ),
        (
            "channelMix (mono)",
            json!({"channelMix": {"leftToLeft": 0.5, "leftToRight": 0.5, "rightToLeft": 0.5, "rightToRight": 0.5}}),
        ),
        ("lowPass", json!({"lowPass": {"smoothing": 20}})),
        ("highPass", json!({"highPass": {"smoothing": 20}})),
        (
            "echo",
            json!({"echo": {"delay": 300, "feedback": 0.4, "mix": 0.3}}),
        ),
        ("reverb", json!({"reverb": {"roomSize": 0.7, "mix": 0.35}})),
        ("chorus", json!({"chorus": {"rate": 1.5, "depth": 0.5}})),
        (
            "flanger",
            json!({"flanger": {"rate": 0.3, "depth": 0.8, "feedback": 0.5}}),
        ),
        (
            "phaser",
            json!({"phaser": {"rate": 0.5, "stages": 6, "feedback": 0.5}}),
        ),
        ("compressor", json!({"compressor": {}})),
        (
            "slowed + reverb",
            json!({"timescale": {"speed": 0.85, "pitch": 0.85}, "reverb": {"roomSize": 0.8, "mix": 0.35}}),
        ),
        (
            "all six new",
            json!({"karaoke": {}, "tremolo": {"depth": 0.5}, "vibrato": {"depth": 0.5},
                   "distortion": {"scale": 1.2}, "channelMix": {"leftToRight": 0.2},
                   "lowPass": {}}),
        ),
    ]
}

/// Runs `seconds` of audio (the file looped) through the path; returns ms of CPU per second.
fn run(data: &[u8], config: &FilterConfig, volume: f32, seconds: f64) -> Result<f64, String> {
    let mut path = FilterPath::new()?;
    path.open([])?;
    let mut done = 0f64;
    let started = Instant::now();
    while done < seconds {
        let mut parser = Parser::new();
        parser.feed(data);
        while let Some(block) = parser.next_block().map_err(|e| e.to_string())? {
            if parser
                .info()
                .opus_track()
                .is_some_and(|t| block.track != t.number)
            {
                continue;
            }
            path.feed(&block.data, config, volume)?;
            while path.next_frame()?.is_some() {
                done += 0.02;
            }
        }
    }
    Ok(started.elapsed().as_secs_f64() * 1000.0 / done)
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = args
        .first()
        .ok_or("usage: filter_cost <in.webm> [seconds]")?;
    let seconds: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(120.0);
    let data = std::fs::read(input).map_err(|e| e.to_string())?;
    // Warm up.
    run(&data, &FilterConfig::default(), 0.5, 5.0)?;
    let base = run(&data, &FilterConfig::default(), 0.5, seconds)?;
    println!("{:<24} {:>9} {:>12}", "filter", "ms per s", "own ms per s");
    println!("{:<24} {:>9.3} {:>12}", "decode + encode only", base, "-");
    for (name, v) in presets() {
        let (config, warnings) = FilterConfig::parse(&v);
        assert!(warnings.is_empty(), "{name}: {warnings:?}");
        let t = run(&data, &config, 1.0, seconds)?;
        println!("{name:<24} {t:>9.3} {:>12.3}", t - base);
    }
    Ok(())
}
