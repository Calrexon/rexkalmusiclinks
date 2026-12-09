//! Compares our Vorbis decoder with ffmpeg's reference PCM.
//! `cargo run --release -p rl-media --example vorbis_compare -- file.ogg ref.f32`
//! ref.f32: `ffmpeg -i file.ogg -f f32le -ac <channels> ref.f32`. The offset is found by
//! correlation. Prints the overall SNR, the worst 1024-sample block and the decoding speed.

use rl_media::ogg::OggReader;
use rl_media::vorbis::{VorbisDecoder, is_header};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("ogg");
    let reference: Vec<f32> = std::fs::read(&a[2])
        .expect("ref")
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let mut r = OggReader::vorbis();
    r.feed(&data);
    let packets: Vec<Vec<u8>> = std::iter::from_fn(|| r.next_packet()).collect();
    let headers: Vec<&Vec<u8>> = packets.iter().filter(|p| is_header(p)).collect();
    let mut dec = VorbisDecoder::new(headers[0], headers[2]).expect("setup");
    let ch = usize::from(dec.info().channels);
    if std::env::var_os("SUMMARY").is_some() {
        println!("{}", dec.summary());
    }
    let mut ours = Vec::new();
    let t = std::time::Instant::now();
    for p in packets.iter().filter(|p| !is_header(p)) {
        dec.decode(p, &mut ours).expect("packet");
    }
    // ffmpeg writes WAV order.
    let map = rl_media::vorbis::wav_order(ch);
    let ours: Vec<f32> = ours
        .chunks_exact(ch)
        .flat_map(|f| map.iter().map(|&i| f[i]).collect::<Vec<_>>())
        .collect();
    let elapsed = t.elapsed().as_secs_f64();
    let secs = ours.len() as f64 / ch as f64 / f64::from(dec.info().rate);
    println!(
        "{} packets, {secs:.2} s decoded in {elapsed:.3} s ({:.0}× real time), ours {} ref {} samples",
        packets.len(),
        secs / elapsed,
        ours.len() / ch,
        reference.len() / ch
    );
    let n = (reference.len() / ch).min(200_000);
    let mut best = (0i64, f64::MIN);
    for s in -4096i64..=4096 {
        let mut c = 0f64;
        for i in (0..n).step_by(3) {
            let j = i as i64 + s;
            if j < 0 || j as usize >= ours.len() / ch {
                continue;
            }
            c += f64::from(reference[i * ch]) * f64::from(ours[j as usize * ch]);
        }
        if c > best.1 {
            best = (s, c);
        }
    }
    let s = best.0;
    let (mut power, mut diff, mut bp, mut bd) = (0f64, 0f64, 0f64, 0f64);
    let mut worst = (f64::MAX, 0usize);
    let mut ratio = (0f64, 0f64);
    let total = (reference.len() / ch).min((ours.len() as i64 / ch as i64 - s.max(0)) as usize);
    for i in 0..total {
        let j = i as i64 + s;
        if j < 0 {
            continue;
        }
        for k in 0..ch {
            let x = f64::from(reference[i * ch + k]);
            let y = f64::from(ours[j as usize * ch + k]);
            power += x * x;
            diff += (x - y) * (x - y);
            bp += x * x;
            bd += (x - y) * (x - y);
            ratio.0 += x * y;
            ratio.1 += y * y;
        }
        if i % 1024 == 1023 {
            if std::env::var_os("BLOCKS").is_some() {
                println!(
                    "block {} snr {:.1}",
                    i / 1024,
                    10.0 * (bp / bd.max(1e-30)).log10()
                );
            }
            if bp > 1e-6 {
                let snr = 10.0 * (bp / bd.max(1e-30)).log10();
                if snr < worst.0 {
                    worst = (snr, i / 1024);
                }
            }
            bp = 0.0;
            bd = 0.0;
        }
    }
    println!(
        "offset {s} samples, SNR {:.1} dB, worst block {:.1} dB (#{}), best gain ref/ours {:.4}",
        10.0 * (power / diff.max(1e-30)).log10(),
        worst.0,
        worst.1,
        ratio.0 / ratio.1.max(1e-30)
    );
}
