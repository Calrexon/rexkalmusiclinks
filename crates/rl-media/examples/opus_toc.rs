//! Which kinds of Opus packets a WebM file holds: mode, bandwidth, frame size, frames per packet
//! (RFC 6716 §3.1), and the packet sizes. `cargo run --release -p rl-media --example opus_toc -- <in.webm>…`
//! With `RL_DUMP=<file>` the packets of the last file are also written there, each as a 16-bit
//! little-endian length and the bytes (input for experiments outside Rust).

use std::collections::BTreeMap;

use rl_media::webm::Parser;

fn main() -> Result<(), String> {
    for path in std::env::args().skip(1) {
        let data = std::fs::read(&path).map_err(|e| e.to_string())?;
        let mut parser = Parser::new();
        parser.feed(&data);
        let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
        let (mut n, mut bytes, mut min, mut max) = (0usize, 0usize, usize::MAX, 0usize);
        let mut dump = Vec::new();
        while let Some(block) = parser.next_block().map_err(|e| e.to_string())? {
            if parser
                .info()
                .opus_track()
                .is_some_and(|t| block.track != t.number)
            {
                continue;
            }
            let Some(&toc) = block.data.first() else {
                continue;
            };
            dump.extend_from_slice(&(block.data.len() as u16).to_le_bytes());
            dump.extend_from_slice(&block.data);
            let config = toc >> 3;
            let mode = match config {
                0..=11 => "SILK",
                12..=15 => "hybrid",
                _ => "CELT",
            };
            let ms = match config {
                0..=11 => [10.0, 20.0, 40.0, 60.0][(config & 3) as usize],
                12..=15 => [10.0, 20.0][(config & 1) as usize],
                _ => [2.5, 5.0, 10.0, 20.0][(config & 3) as usize],
            };
            let band = match config {
                16..=19 => "NB",
                20..=23 => "WB",
                24..=27 => "SWB",
                28..=31 => "FB",
                _ => "-",
            };
            let stereo = if toc & 4 != 0 { "stereo" } else { "mono" };
            let code = toc & 3;
            *kinds
                .entry(format!("{mode} {band} {ms} ms {stereo} code {code}"))
                .or_default() += 1;
            n += 1;
            bytes += block.data.len();
            min = min.min(block.data.len());
            max = max.max(block.data.len());
        }
        println!(
            "{path}: {n} packets, {} bytes on average ({min}–{max})",
            bytes / n.max(1)
        );
        for (k, c) in kinds {
            println!("  {c:>7}  {k}");
        }
        if let Ok(out) = std::env::var("RL_DUMP") {
            std::fs::write(out, dump).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
