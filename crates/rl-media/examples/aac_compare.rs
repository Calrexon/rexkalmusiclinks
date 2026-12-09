//! Compares our AAC decoder (AAC-LC and HE-AAC/SBR) with ffmpeg's reference PCM.
//! `cargo run --release -p rl-media --example aac_compare -- file.mp4 ref.f32`
//! ref.f32: `ffmpeg -ignore_editlist 1 -i file.mp4 -map 0:a -f f32le ref.f32` (two channels, at
//! the output rate of the decoder). `OUR_OUTPUT=path`: also writes our output. `BAND_CHANNEL=1`:
//! band split on the right channel. `CORRELATED=1`: the spec's correlated noise in PNS bands with
//! M/S.

use std::collections::BTreeMap;

use rl_media::aac::AacDecoder;
use rl_media::aac_decoder::asc;
use rl_media::mp4::{self, MoovLocation, SampleSplitter};

/// Small in-place radix-2 complex FFT (diagnostics only).
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut b = n >> 1;
        while j & b != 0 {
            j ^= b;
            b >>= 1;
        }
        j |= b;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let a = -2.0 * std::f64::consts::PI / len as f64;
        for s in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (c, si) = ((a * k as f64).cos(), (a * k as f64).sin());
                let (xr, xi) = (re[s + k + len / 2], im[s + k + len / 2]);
                let (tr, ti) = (xr * c - xi * si, xr * si + xi * c);
                re[s + k + len / 2] = re[s + k] - tr;
                im[s + k + len / 2] = im[s + k] - ti;
                re[s + k] += tr;
                im[s + k] += ti;
            }
        }
        len <<= 1;
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("mp4");
    let r = std::fs::read(&a[2]).expect("ref");
    let reference: Vec<f32> = r
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let info = match mp4::find_moov(&data).unwrap() {
        MoovLocation::Here { start, end } => {
            mp4::read_moov(&data[start as usize..end as usize]).unwrap()
        }
        _ => panic!("moov is not at the start"),
    };
    let c = asc::parse(&info.asc).unwrap();
    println!("ASC: {c:?}");
    let mut dec = AacDecoder::new(&info.asc).unwrap();
    // ffmpeg does not use correlated noise in common PNS bands with M/S (spec §4.6.13.3 does);
    // decode like it for a sample-by-sample comparison. CORRELATED=1: spec behaviour.
    let correlated = std::env::var("CORRELATED").is_ok();
    dec.set_correlated_noise(correlated);
    println!(
        "PNS: {}",
        if correlated {
            "correlated (spec)"
        } else {
            "per channel (ffmpeg)"
        }
    );
    let mut splitter = SampleSplitter::new(&info, 0);
    splitter.feed(&data[splitter.start() as usize..]);
    let mut ours: Vec<f32> = Vec::new();
    let mut errors = 0;
    let mut diags: Vec<[u8; 6]> = Vec::new();
    let mut sbr_diags = Vec::new();
    let mut frame_len = 1024usize;
    let t = std::time::Instant::now();
    while let Some((_, frame)) = splitter.next_sample() {
        match dec.decode(&frame) {
            Ok(pcm) => {
                frame_len = pcm.len() / 2;
                ours.extend_from_slice(pcm);
            }
            Err(h) => {
                if errors < 5 {
                    println!("frame {}: {h}", diags.len());
                }
                errors += 1;
                ours.extend(std::iter::repeat_n(0.0, frame_len * 2));
            }
        }
        diags.push(dec.lc_diag()[0]);
        sbr_diags.push(dec.sbr_diag());
    }
    let elapsed = t.elapsed().as_secs_f64();
    if let Ok(path) = std::env::var("OUR_OUTPUT") {
        let v: Vec<u8> = ours.iter().flat_map(|x| x.to_le_bytes()).collect();
        std::fs::write(path, v).unwrap();
    }
    let rate = dec.sample_rate();
    let secs = ours.len() as f64 / 2.0 / f64::from(rate);
    println!(
        "frames {}, failed {errors}, output {rate} Hz, {secs:.1} s of audio decoded in {elapsed:.2} s ({:.0}×)",
        diags.len(),
        secs / elapsed
    );
    if dec.has_sbr() {
        // The paths used by SBR (which code was really exercised).
        let mut headers: BTreeMap<String, usize> = BTreeMap::new();
        let mut classes: BTreeMap<String, usize> = BTreeMap::new();
        let mut off = 0;
        for s in sbr_diags.iter().flatten() {
            if !s.started {
                off += 1;
                continue;
            }
            *headers
                .entry(format!(
                    "{:?} kx {} M {} n {:?} n_q {} n_lim {} patches {}",
                    s.header, s.kx, s.m, s.n, s.n_q, s.n_lim, s.num_patches
                ))
                .or_default() += 1;
            *classes
                .entry(format!(
                    "class {} envelopes {} coupled {} harmonic {} transient {}",
                    s.frame_class, s.num_env, s.coupled, s.harmonic, s.transient
                ))
                .or_default() += 1;
        }
        println!("SBR off frames: {off}");
        println!(
            "SBR headers [amp_res, start, stop, xover, freq_scale, alter, noise_bands, lim_bands, lim_gains, interpol, smoothing]:"
        );
        for (k, n) in &headers {
            println!("  {n:5} × {k}");
        }
        println!("SBR grids:");
        for (k, n) in &classes {
            println!("  {n:5} × {k}");
        }
    }
    // Alignment: reference = ours shifted (s sample frames).
    let n = 200_000.min(reference.len() / 2).min(ours.len() / 2);
    let mut best = (0i64, f64::MIN);
    for s in -4096i64..=4096 {
        let mut c = 0f64;
        for i in (0..n).step_by(7) {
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
    let mut frame_snr: Vec<(f64, usize)> = Vec::new();
    let (mut cg, mut cf) = (0f64, 0f64);
    let fb = frame_len;
    let total = (reference.len() / 2).min((ours.len() as i64 / 2 - s.max(0)) as usize);
    // Band split (SBR): below/above the cutoff kx·rate/128 Hz, with a 2048-point FFT.
    let cutoff = sbr_diags.iter().flatten().find(|t| t.started).map(|t| t.kx);
    let mut band = [(0f64, 0f64); 2];
    let mut our_upper = 0f64;
    // BAND_CHANNEL=1: band split on the right channel.
    let bk: usize = std::env::var("BAND_CHANNEL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let (mut br, mut bi) = (vec![], vec![0f64; 2048]);
    let (mut fr, mut fi, mut er, mut ei) = (vec![], vec![], vec![], vec![]);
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
            cg += x * x;
            cf += (x - y) * (x - y);
        }
        if cutoff.is_some() {
            fr.push(f64::from(reference[i * 2 + bk]));
            er.push(f64::from(reference[i * 2 + bk]) - f64::from(ours[j as usize * 2 + bk]));
            br.push(f64::from(ours[j as usize * 2 + bk]));
        }
        if i % fb == fb - 1 {
            if cg > 1e-4 {
                let v = 10.0 * (cg / cf.max(1e-30)).log10();
                frame_snr.push((v, i / fb));
            }
            cg = 0.0;
            cf = 0.0;
            if let Some(kx) = cutoff
                && fr.len() == 2048
            {
                fi = vec![0.0; 2048];
                ei = vec![0.0; 2048];
                fft(&mut fr, &mut fi);
                fft(&mut er, &mut ei);
                bi.fill(0.0);
                fft(&mut br, &mut bi);
                let limit = kx * 2048 / 128;
                for b in 0..1024 {
                    let upper = usize::from(b >= limit);
                    band[upper].0 += fr[b] * fr[b] + fi[b] * fi[b];
                    band[upper].1 += er[b] * er[b] + ei[b] * ei[b];
                    if upper == 1 {
                        our_upper += br[b] * br[b] + bi[b] * bi[b];
                    }
                }
            }
            fr.clear();
            er.clear();
            br.clear();
        }
    }
    let _ = (&fi, &ei);
    let avg = frame_snr.iter().map(|x| x.0).sum::<f64>() / frame_snr.len().max(1) as f64;
    frame_snr.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    println!(
        "shift {s} samples, SNR {:.1} dB, per-frame avg. {avg:.1} dB, worst frame {:.1} dB",
        10.0 * (power / diff.max(1e-30)).log10(),
        frame_snr.first().map(|x| x.0).unwrap_or(0.0)
    );
    if let Some(kx) = cutoff {
        let db = |(p, e): (f64, f64)| 10.0 * (p / e.max(1e-30)).log10();
        println!(
            "channel {bk} band SNR: below cutoff ({} Hz) {:.1} dB, above {:.1} dB",
            kx * rate as usize / 128,
            db(band[0]),
            db(band[1])
        );
        println!("upper band energy ours/ref: {:.3}", our_upper / band[1].0);
    }
    // Average SNR by window sequence.
    let mut seq = [(0f64, 0usize); 4];
    for &(v, i) in &frame_snr {
        if let Some(t) = diags.get(i) {
            seq[t[0] as usize].0 += v;
            seq[t[0] as usize].1 += 1;
        }
    }
    for (k, (t, n)) in seq.iter().enumerate() {
        if *n > 0 {
            println!("sequence {k}: {n} frames, avg. SNR {:.1} dB", t / *n as f64);
        }
    }
    println!("worst 12 frames (SNR, index, [sequence, tns, pns, intensity, ms, pulse]; SBR):");
    let channel_snr = |c: usize, k: usize| {
        let (mut p, mut e) = (0f64, 0f64);
        for i in c * fb..(c + 1) * fb {
            let j = i as i64 + s;
            if j < 0 || i >= total {
                continue;
            }
            let x = f64::from(reference[i * 2 + k]);
            let y = f64::from(ours[j as usize * 2 + k]);
            p += x * x;
            e += (x - y) * (x - y);
        }
        10.0 * (p / e.max(1e-30)).log10()
    };
    if dec.has_sbr() {
        let mut group = [[(0f64, 0usize); 2]; 2];
        for &(_, i) in &frame_snr {
            if let Some(Some(t)) = sbr_diags.get(i) {
                for (k, g) in group[usize::from(t.coupled)].iter_mut().enumerate() {
                    g.0 += channel_snr(i, k);
                    g.1 += 1;
                }
            }
        }
        for (e, g) in group.iter().enumerate() {
            println!(
                "coupled {}: L avg. {:.1} dB, R avg. {:.1} dB ({} frames)",
                e == 1,
                g[0].0 / g[0].1.max(1) as f64,
                g[1].0 / g[1].1.max(1) as f64,
                g[0].1
            );
        }
    }
    for &(v, i) in frame_snr.iter().take(12) {
        let sbr = sbr_diags.get(i).cloned().flatten().map(|t| {
            format!(
                "class {} envelopes {} transient {} harmonic {} coupled {}",
                t.frame_class, t.num_env, t.transient, t.harmonic, t.coupled
            )
        });
        println!(
            "  {v:6.1} dB (L {:.1}, R {:.1})  #{i}  {:?}  {sbr:?}",
            channel_snr(i, 0),
            channel_snr(i, 1),
            diags.get(i)
        );
    }
}
