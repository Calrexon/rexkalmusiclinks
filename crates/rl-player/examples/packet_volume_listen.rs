//! Listening files for the packet volume experiment: one scripted session (volume changes, a
//! seek, a volume above 100, a filter switched on and off, a stop) run through the real `Playback`, once with the volume changed inside the Opus
//! packets and once on the re-encoding path, each decoded to a WAV as a Discord client would.
//!
//! `cargo run --release -p rl-player --features packet-gain --example packet_volume_listen --
//! <in.webm> <out-prefix>` writes `<out-prefix>-packet.wav` and `<out-prefix>-reencode.wav`.
//! With `damage` as the third argument it instead feeds damaged copies of every packet to the
//! packet path and decodes what comes out (it must neither crash nor produce an invalid packet);
//! `fuzz <seconds> <seed>` does that for a given time with more kinds of damage and changing
//! volumes; `shapes` measures how much of the band shapes survives the rewriting.

use std::time::Instant;

use rl_media::celt_gain::{self, PacketGain};
use rl_media::filter::FilterConfig;
use rl_media::webm::Parser;
use rl_player::playback::{Output, Playback, Source};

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

/// Volume at frame `i` of the session (50 frames a second).
fn volume(i: usize) -> u16 {
    match i / 50 {
        0..4 => 100,
        4..10 => 30,
        10..14 => 60,
        14..18 => 10,
        18..22 => 100,
        22..28 => 45, // a seek at 24 s
        28..32 => 80,
        32..36 => 130, // above 100: the re-encoding path
        36..44 => 70,  // a tremolo filter from 38 s to 41 s
        _ => 20,       // stopped at 47 s
    }
}

const SEEK_AT: usize = 24 * 50;
const STOP_AT: usize = 47 * 50;
const FILTER: std::ops::Range<usize> = 38 * 50..41 * 50;

fn session(source: &[Vec<u8>], packet: bool) -> Result<(Vec<f32>, String), String> {
    let none = FilterConfig::default();
    let (tremolo, _) =
        FilterConfig::parse(&serde_json::json!({"tremolo": {"frequency": 4, "depth": 0.5}}));
    let mut p = Playback::new(Source::memory(source.to_vec(), 0), 0)?.with_packet_volume(packet);
    let mut out = Vec::new();
    let started = Instant::now();
    for i in 0.. {
        if i == SEEK_AT {
            // To the middle of the file.
            p.seek(source.len() as u64 * 10);
        }
        if i == STOP_AT {
            p.start_fade();
        }
        let filter = if FILTER.contains(&i) { &tremolo } else { &none };
        match p.next_output(volume(i), filter) {
            Output::Audio(frame) => out.push(frame),
            Output::Finished => break,
            _ => {}
        }
    }
    let took = started.elapsed();
    let seconds = out.len() as f64 * 0.02;
    let note = format!(
        "{} frames: {} changed inside the packet, {} re-encoded, {} untouched; {:.2} ms of CPU per second",
        out.len(),
        p.packet_frames,
        p.reencoded,
        out.len() as u64 - p.packet_frames - p.reencoded,
        took.as_secs_f64() * 1000.0 / seconds
    );
    let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).map_err(|e| e.to_string())?;
    let mut pcm = Vec::with_capacity(out.len() * 1920);
    let mut frame = vec![0f32; 5760 * 2];
    for f in &out {
        let n = d
            .decode_float(f, &mut frame, false)
            .map_err(|e| e.to_string())?;
        pcm.extend_from_slice(&frame[..n * 2]);
    }
    Ok((pcm, note))
}

fn wav(path: &str, pcm: &[f32]) -> Result<(), String> {
    let bytes = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + pcm.len() * 2);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + bytes).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&48_000u32.to_le_bytes());
    v.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&bytes.to_le_bytes());
    for x in pcm {
        v.extend_from_slice(&((x.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    std::fs::write(path, v).map_err(|e| e.to_string())
}

/// Damaged copies of every packet through the packet path; whatever comes out must decode.
fn damage(source: &[Vec<u8>]) -> Result<(), String> {
    let mut g = PacketGain::new().ok_or("built without the packet-gain feature")?;
    let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).map_err(|e| e.to_string())?;
    let mut pcm = vec![0f32; 5760 * 2];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut fed, mut refused, mut handled, mut undecodable) = (0u64, 0u64, 0u64, 0u64);
    for (i, p) in source.iter().enumerate() {
        let mut q = p.clone();
        match i % 4 {
            0 => {
                for _ in 0..1 + next() % 8 {
                    let at = 1 + (next() as usize) % (q.len() - 1);
                    q[at] ^= 1 << (next() % 8);
                }
            }
            1 => q.truncate(1 + (next() as usize) % q.len()),
            2 => {
                for b in q.iter_mut().skip(1) {
                    *b = next() as u8;
                }
            }
            _ => {}
        }
        fed += 1;
        if !celt_gain::handles(&q) {
            refused += 1;
            continue;
        }
        match g.apply(&q, 0.3) {
            Some(out) => {
                handled += 1;
                if d.decode_float(&out, &mut pcm, false).is_err() {
                    undecodable += 1;
                }
            }
            None => {
                refused += 1;
                g = PacketGain::new().ok_or("no packet gain")?;
            }
        }
    }
    println!(
        "{fed} packets (3 in 4 damaged): {handled} handled, {refused} refused, {undecodable} outputs a decoder rejected"
    );
    if undecodable > 0 {
        return Err("invalid packets produced".into());
    }
    Ok(())
}

/// Damaged packets and changing volumes for `seconds`. A failed internal check of libopus ends
/// the process, so a clean exit is the result.
#[cfg(feature = "packet-gain")]
fn fuzz(source: &[Vec<u8>], seconds: u64, seed: u64) -> Result<(), String> {
    let mut g = PacketGain::new().ok_or("no packet gain")?;
    let mut d = opus::Decoder::new(48_000, opus::Channels::Stereo).map_err(|e| e.to_string())?;
    let mut pcm = vec![0f32; 5760 * 2];
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let started = Instant::now();
    let (mut fed, mut handled, mut refused, mut undecodable) = (0u64, 0u64, 0u64, 0u64);
    let mut gain = 1.0f32;
    while started.elapsed().as_secs() < seconds {
        for _ in 0..2000 {
            let mut q = source[(next() as usize) % source.len()].clone();
            match next() % 8 {
                // A few flipped bits anywhere.
                0 | 1 => {
                    for _ in 0..1 + next() % 8 {
                        let at = 1 + (next() as usize) % (q.len() - 1);
                        q[at] ^= 1 << (next() % 8);
                    }
                }
                // Flipped bits in the header (flags, energies, allocation).
                2 | 3 => {
                    for _ in 0..1 + next() % 6 {
                        let at = 1 + (next() as usize) % 24.min(q.len() - 1);
                        q[at] ^= 1 << (next() % 8);
                    }
                }
                // Cut short, often to a few bytes.
                4 => {
                    let keep = if next() % 2 == 0 { 12 } else { q.len() };
                    q.truncate(1 + (next() as usize) % keep.min(q.len()));
                }
                // The head of one packet on the tail of another.
                5 => {
                    let other = &source[(next() as usize) % source.len()];
                    let at = 1 + (next() as usize) % 40.min(q.len() - 1);
                    q.truncate(at);
                    q.extend_from_slice(&other[at.min(other.len())..]);
                }
                // Random bytes after a real start.
                6 => {
                    let from = 1 + (next() as usize) % 12.min(q.len() - 1);
                    for b in q.iter_mut().skip(from) {
                        *b = next() as u8;
                    }
                }
                // Untouched, to keep the states near real ones.
                _ => {}
            }
            if next() % 20 == 0 {
                gain = [1.0, 0.99, 0.7, 0.3, 0.06, 0.01, 0.001, 0.0][(next() % 8) as usize];
            }
            if next() % 500 == 0 {
                g.open([], gain, next() % 2 == 0);
                if next() % 2 == 0 {
                    g.listener_heard((next() % 3000) as f32 / 1000.0);
                }
            }
            if next() % 300 == 0 {
                g.silence_sent();
            }
            fed += 1;
            match g.apply(&q, gain) {
                Some(out) => {
                    handled += 1;
                    if d.decode_float(&out, &mut pcm, false).is_err() {
                        undecodable += 1;
                    }
                }
                None => refused += 1,
            }
        }
    }
    println!(
        "seed {seed}: {fed} packets, {handled} handled, {refused} refused, {undecodable} outputs a decoder rejected"
    );
    if undecodable > 0 {
        return Err("invalid packets produced".into());
    }
    Ok(())
}

/// How much of the band shapes is written back exactly as read, at several volumes: the shapes
/// read from the source against the shapes read back from our own output.
#[cfg(feature = "packet-gain")]
fn shapes(source: &[Vec<u8>]) -> Result<(), String> {
    // Band edges of the 48 kHz mode, in units of 8 coefficients (a 20 ms frame).
    const EDGES: [usize; 22] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
    ];
    println!(
        "bands kept exactly (all, below 3.2 kHz, above) and shape SNR of the changed ones (below, above)"
    );
    for gain in [1.0f32, 0.8, 0.5, 0.3, 0.1] {
        let mut g = PacketGain::new().ok_or("no packet gain")?;
        let mut probe = PacketGain::new().ok_or("no packet gain")?;
        g.shapes();
        probe.shapes();
        let mut frames = 0u64;
        // Below and above 3.2 kHz (band 13): bands, kept exactly, signal, error.
        let mut part = [(0u64, 0u64, 0f64, 0f64); 2];
        for p in source.iter().take(3000) {
            let Some(out) = g.apply(p, gain) else {
                continue;
            };
            // A silence frame, or the volume still on its way: not what is measured.
            if out == *p && gain < 1.0 || (g.current_gain() - gain).abs() > 1e-3 {
                continue;
            }
            if probe.apply(&out, 1.0).is_none() {
                return Err("our own output was refused".into());
            }
            let (a, b) = (g.shapes(), probe.shapes());
            for c in 0..2 {
                for (i, w) in EDGES.windows(2).enumerate() {
                    let t = &mut part[usize::from(i >= 13)];
                    let r = c * 960 + w[0] * 8..c * 960 + w[1] * 8;
                    let e: f64 = a[r.clone()]
                        .iter()
                        .zip(&b[r.clone()])
                        .map(|(x, y)| f64::from(x - y).powi(2))
                        .sum();
                    t.0 += 1;
                    if e < 1e-9 {
                        t.1 += 1;
                    } else {
                        t.2 += a[r].iter().map(|x| f64::from(*x).powi(2)).sum::<f64>();
                        t.3 += e;
                    }
                }
            }
            frames += 1;
        }
        let [low, high] = part;
        let percent = |kept: u64, of: u64| kept as f64 * 100.0 / of as f64;
        println!(
            "volume {gain:>4}, {frames} frames: {:.1}% {:.1}% {:.1}%   {:.1} dB {:.1} dB",
            percent(low.1 + high.1, low.0 + high.0),
            percent(low.1, low.0),
            percent(high.1, high.0),
            10.0 * (low.2 / low.3).log10(),
            10.0 * (high.2 / high.3).log10()
        );
    }
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (input, prefix) = match (args.first(), args.get(1)) {
        (Some(i), Some(p)) => (i, p),
        _ => return Err("usage: packet_volume_listen <in.webm> <out-prefix> [damage]".into()),
    };
    let source = packets(&std::fs::read(input).map_err(|e| e.to_string())?)?;
    let kind = source.iter().filter(|p| celt_gain::handles(p)).count();
    println!(
        "{} packets, {kind} of the kind the packet path handles",
        source.len()
    );
    if args.get(2).is_some_and(|a| a == "damage") {
        return damage(&source);
    }
    #[cfg(feature = "packet-gain")]
    match args.get(2).map(String::as_str) {
        Some("fuzz") => {
            let number = |i: usize| args.get(i).and_then(|s| s.parse().ok());
            return fuzz(&source, number(3).unwrap_or(60), number(4).unwrap_or(1));
        }
        Some("shapes") => return shapes(&source),
        _ => {}
    }
    for (name, packet) in [("packet", true), ("reencode", false)] {
        let (pcm, note) = session(&source, packet)?;
        let path = format!("{prefix}-{name}.wav");
        wav(&path, &pcm)?;
        println!("{path}: {note}");
    }
    Ok(())
}
