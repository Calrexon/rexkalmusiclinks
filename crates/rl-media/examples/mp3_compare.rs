//! Compares our MP3 decoder with ffmpeg's reference PCM.
//! `cargo run --release -p rl-media --example mp3_compare -- file.mp3 ref.f32`
//! ref.f32: `ffmpeg -i file.mp3 -f f32le -ac 2 ref.f32` (ffmpeg drops the encoder delay; the
//! offset is found by correlation). Prints the overall SNR, the worst 1152-sample block and the
//! decoding speed.

use rl_media::mp3::{FrameReader, Mp3Decoder};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("mp3");
    let reference: Vec<f32> = std::fs::read(&a[2])
        .expect("ref")
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let mut reader = FrameReader::new();
    reader.feed(&data);
    reader.finish();
    let mut dec = Mp3Decoder::new();
    let mut ours = Vec::new();
    let t = std::time::Instant::now();
    let mut frames = 0;
    while let Some((_, f)) = reader.next_frame().unwrap() {
        ours.extend_from_slice(dec.decode(&f).unwrap());
        frames += 1;
    }
    let elapsed = t.elapsed().as_secs_f64();
    let secs = ours.len() as f64 / 2.0 / f64::from(dec.sample_rate());
    println!(
        "frames {frames}, damaged granules {}, {secs:.1} s decoded in {elapsed:.3} s ({:.0}× real time)",
        dec.damaged,
        secs / elapsed
    );
    // reference[i] ≈ ours[i + s]
    let n = (reference.len() / 2).min(200_000);
    let mut best = (0i64, f64::MIN);
    for s in -3000i64..=3000 {
        let mut c = 0f64;
        for i in (0..n).step_by(3) {
            let j = i as i64 + s;
            if j < 0 || j as usize >= ours.len() / 2 {
                continue;
            }
            c += f64::from(reference[i * 2]) * f64::from(ours[j as usize * 2]);
        }
        if c > best.1 {
            best = (s, c);
        }
    }
    let s = best.0;
    let (mut power, mut diff) = (0f64, 0f64);
    let (mut bp, mut bd, mut worst) = (0f64, 0f64, (f64::MAX, 0usize));
    let mut max_err = 0f64;
    let total = (reference.len() / 2).min((ours.len() as i64 / 2 - s.max(0)) as usize);
    for i in 0..total {
        let j = i as i64 + s;
        if j < 0 {
            continue;
        }
        for k in 0..2 {
            let x = f64::from(reference[i * 2 + k]);
            let y = f64::from(ours[j as usize * 2 + k]);
            power += x * x;
            diff += (x - y) * (x - y);
            bp += x * x;
            bd += (x - y) * (x - y);
            max_err = max_err.max((x - y).abs());
        }
        if i % 1152 == 1151 {
            if bp > 1e-6 {
                let snr = 10.0 * (bp / bd.max(1e-30)).log10();
                if snr < worst.0 {
                    worst = (snr, i / 1152);
                }
            }
            bp = 0.0;
            bd = 0.0;
        }
    }
    println!(
        "offset {s} samples, SNR {:.1} dB, worst block {:.1} dB (#{}), max |error| {max_err:.2e}",
        10.0 * (power / diff.max(1e-30)).log10(),
        worst.0,
        worst.1
    );
}
