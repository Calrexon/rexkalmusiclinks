use super::super::bit::BitReader;
use super::super::huffman::Codebook;
use super::super::sbr_tables as t;
use super::*;

/// Every SBR codebook: the codes satisfy the prefix condition, are complete (Kraft = 1) and
/// every code decodes to its own symbol.
#[test]
fn huffman_codebooks() {
    const COUNT: [usize; 10] = [121, 121, 49, 49, 63, 63, 25, 25, 63, 25];
    for (no, &(u, k)) in t::HUFFMAN.iter().enumerate() {
        let n = u.len();
        assert_eq!((n, k.len()), (COUNT[no], COUNT[no]), "codebook {no}: size");
        assert_eq!(
            t::HUFFMAN_OFFSET[no],
            -(n as i32 / 2),
            "codebook {no}: offset"
        );
        let kraft: f64 = u.iter().map(|&l| 0.5f64.powi(i32::from(l))).sum();
        assert!((kraft - 1.0).abs() < 1e-12, "codebook {no}: Kraft {kraft}");
        for a in 0..n {
            for b in 0..n {
                if a != b && u[a] <= u[b] {
                    assert_ne!(k[b] >> (u[b] - u[a]), k[a], "codebook {no}: prefix {a} {b}");
                }
            }
        }
        let book = Codebook::new(u, k);
        for s in 0..n {
            let x = (u64::from(k[s]) << (64 - u[s])).to_be_bytes();
            let mut b = BitReader::new(&x);
            assert_eq!(book.decode(&mut b).unwrap() as usize, s);
            assert_eq!(b.pos(), u[s] as usize);
        }
    }
    // Spec table 4.A.78 (t_huffman_env_1_5dB): delta 0 → "00", −1 → "01", +1 → "100".
    let (u, k) = t::HUFFMAN[0];
    assert_eq!((u[60], k[60]), (2, 0b00));
    assert_eq!((u[59], k[59]), (2, 0b01));
    assert_eq!((u[61], k[61]), (3, 0b100));
}

/// QMF only: 32-band analysis → 64-band synthesis (upper 32 bands empty) = 2× interpolation.
fn qmf_chain(input: &[f32]) -> Vec<f32> {
    let mut k = Channel::new();
    let mut x = [[[0f32; 2]; 64]; 38];
    let mut output = vec![0f32; 2048];
    let mut all = Vec::new();
    for piece in input.chunks_exact(1024) {
        qmf::analysis(&mut k, piece, 0);
        for (row, w) in x.iter_mut().zip(&k.w[0]) {
            *row = [[0.0; 2]; 64];
            row[..32].copy_from_slice(w);
        }
        qmf::synthesis(&mut k.synthesis, &x, &mut output);
        all.extend_from_slice(&output);
    }
    all
}

/// Impulse response: the same half-band interpolator in every polyphase component (input
/// position mod 32); delay 578 output samples, peak 1, neighbours sinc (2/π).
#[test]
fn qmf_impulse_response() {
    let main = {
        let mut g = vec![0f32; 4096];
        g[1500] = 1.0;
        qmf_chain(&g)
    };
    assert!((main[3578] - 1.0).abs() < 1e-3, "{}", main[3578]);
    assert!((main[3579] - 2.0 / std::f32::consts::PI).abs() < 1e-3);
    for p in 1501..1533 {
        let mut g = vec![0f32; 4096];
        g[p] = 1.0;
        let h = qmf_chain(&g);
        let s = 2 * (p - 1500);
        let diff = (0..main.len() - s)
            .map(|m| (main[m] - h[m + s]).abs())
            .fold(0f32, f32::max);
        assert!(diff < 1e-3, "position {p}: diff {diff}");
    }
}

/// Sine: reconstruction error (after a least squares fit with free amplitude/phase) < −70 dB.
#[test]
fn qmf_sine_reconstruction() {
    use std::f64::consts::PI;
    for hz in [300.0, 1000.0, 5000.0, 9000.0] {
        let f = hz / 22050.0;
        let g: Vec<f32> = (0..8192)
            .map(|i| (0.5 * (2.0 * PI * f * i as f64).sin()) as f32)
            .collect();
        let y = qmf_chain(&g);
        let w = PI * f;
        let ar = 4096..14000;
        let (mut ss, mut sc, mut cc, mut xs, mut xc) = (0f64, 0f64, 0f64, 0f64, 0f64);
        for n in ar.clone() {
            let (s, c) = ((w * n as f64).sin(), (w * n as f64).cos());
            let v = f64::from(y[n]);
            ss += s * s;
            sc += s * c;
            cc += c * c;
            xs += v * s;
            xc += v * c;
        }
        let det = ss * cc - sc * sc;
        let a = (xs * cc - xc * sc) / det;
        let b = (xc * ss - xs * sc) / det;
        let (mut e, mut p) = (0f64, 0f64);
        for n in ar {
            let expected = a * (w * n as f64).sin() + b * (w * n as f64).cos();
            e += (f64::from(y[n]) - expected).powi(2);
            p += expected * expected;
        }
        let amplitude = (a * a + b * b).sqrt();
        let snr = 10.0 * (p / e).log10();
        assert!(
            (amplitude - 0.5).abs() < 0.005,
            "{hz} Hz amplitude {amplitude}"
        );
        assert!(snr > 70.0, "{hz} Hz SNR {snr:.1} dB");
    }
}

/// The header of duman.mp4 (HE-AAC, 22.05 → 44.1 kHz): start 12, stop 9, xover 0, freq_scale 2,
/// alter_scale 1, noise_bands 3, limiter_bands 2. The tables come from the decoding that matches
/// the ffmpeg output at 133 dB.
fn reference_header() -> Box<SbrDecoder> {
    let mut s = SbrDecoder::new(22050);
    s.spectrum = SpectrumParams {
        start: 12,
        stop: 9,
        xover: 0,
        scale: 2,
        alter_scale: 1,
        noise_bands: 3,
    };
    s.limiter_bands = 2;
    s
}

#[test]
fn frequency_tables() {
    let mut s = reference_header();
    s.build_tables().unwrap();
    assert_eq!((s.k[0], s.k[2]), (23, 47));
    assert_eq!((s.kx[1], s.m[1]), (23, 24));
    assert_eq!(
        &s.f_master[..=s.n_master],
        &[23, 24, 26, 28, 30, 32, 35, 38, 41, 44, 47]
    );
    assert_eq!(s.n, [5, 10]);
    assert_eq!(&s.f_high[..=10], &s.f_master[..=10]);
    assert_eq!(&s.f_low[..=5], &[23, 26, 30, 35, 41, 47]);
    assert_eq!(&s.f_noise[..=s.n_q], &[23, 26, 35, 47]);
    assert_eq!(
        (s.num_patches, &s.patch_bands[..2], &s.patch_start[..2]),
        (2, &[21, 3][..], &[1, 20][..])
    );
    assert_eq!(&s.f_lim[..=s.n_lim], &[23, 30, 44, 47]);
    // Limiter off: a single band.
    s.limiter_bands = 0;
    s.limiter_table();
    assert_eq!(&s.f_lim[..=s.n_lim], &[23, 47]);
}

/// MSB-first bit writer for tests.
#[derive(Default)]
struct Writer(Vec<bool>);

impl Writer {
    fn write(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            self.0.push((v >> i) & 1 == 1);
        }
    }
    fn huffman(&mut self, book: usize, delta: i32) {
        let (u, k) = t::HUFFMAN[book];
        let s = (delta - t::HUFFMAN_OFFSET[book]) as usize;
        self.write(k[s], u32::from(u[s]));
    }
    fn payload(&self) -> SbrPayload {
        let mut data = vec![0u8; self.0.len().div_ceil(8)];
        for (i, &b) in self.0.iter().enumerate() {
            if b {
                data[i >> 3] |= 0x80 >> (i & 7);
            }
        }
        SbrPayload {
            kind: 0xD,
            data,
            bits: self.0.len(),
            paired: false,
        }
    }
}

/// A hand-built single-channel (SCE) SBR payload: the duman.mp4 header + FIXFIX single
/// envelope, flat envelope `env` (1.5 dB steps), flat noise floor.
fn sce_payload(env: u32, header: bool) -> SbrPayload {
    let mut y = Writer::default();
    y.write(u32::from(header), 1); // bs_header_flag
    if header {
        y.write(1, 1); // amp_res (drops to 1.5 dB with a single envelope)
        y.write(12, 4);
        y.write(9, 4);
        y.write(0, 3);
        y.write(0, 2);
        y.write(1, 1); // extra_1
        y.write(0, 1); // extra_2 (defaults)
        y.write(2, 2);
        y.write(1, 1);
        y.write(3, 2);
    }
    y.write(0, 1); // bs_data_extra
    y.write(0, 2); // FIXFIX
    y.write(0, 2); // 1 envelope
    y.write(1, 1); // high frequency resolution
    y.write(0, 1); // df_env
    y.write(0, 1); // df_noise
    for _ in 0..3 {
        y.write(2, 2); // invf
    }
    y.write(env, 7);
    for _ in 1..10 {
        y.huffman(1, 0); // f_huffman_env_1_5dB, delta 0
    }
    y.write(10, 5);
    for _ in 1..3 {
        y.huffman(5, 0); // f_huffman_env_3_0dB, delta 0
    }
    y.write(0, 1); // add_harmonic
    y.write(0, 1); // extended_data
    y.payload()
}

/// Applies SBR to a noise input; (high band, total) energy, diagnostics of the last frame.
fn sbr_decode(env: u32) -> (f64, f64, SbrDiag) {
    let mut s = SbrDecoder::new(22050);
    let mut r = 1u32;
    let mut output = vec![Vec::new()];
    let (mut high, mut all) = (0f64, 0f64);
    let mut diag = None;
    for c in 0..12 {
        let input: Vec<f32> = (0..1024)
            .map(|_| {
                r = r.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (r >> 8) as f32 / 16_777_216.0 * 0.2 - 0.1
            })
            .collect();
        let payload = sce_payload(env, c % 4 == 0);
        s.apply(Some(&payload), &[input], &mut output);
        assert_eq!(output[0].len(), 2048);
        if c >= 4 {
            // High band: a rough measure instead of a high-pass difference filter — the energy of
            // successive differences dominates in the high band; only ratios are compared.
            let x = &output[0];
            all += x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
            high += x
                .windows(4)
                .map(|w| f64::from(w[3] - 3.0 * w[2] + 3.0 * w[1] - w[0]).powi(2))
                .sum::<f64>();
        }
        diag = Some(s.diag());
    }
    (high, all, diag.unwrap())
}

/// End to end: a hand-built payload is parsed, the tables are built, the envelope level is
/// reflected in the high band (10 steps × 1.5 dB = 15 dB energy difference).
#[test]
fn synthetic_payload_end_to_end() {
    let (high_loud, _, diag) = sbr_decode(60);
    assert!(diag.started);
    assert_eq!((diag.kx, diag.m, diag.n, diag.n_q), (23, 24, [5, 10], 3));
    assert_eq!(
        (diag.frame_class, diag.num_env, diag.coupled),
        (0, 1, false)
    );
    let (high_quiet, _, _) = sbr_decode(50);
    let db = 10.0 * (high_loud / high_quiet).log10();
    assert!((13.0..17.0).contains(&db), "envelope difference {db:.1} dB");
}

/// SBR turns off in a frame without an SBR payload (pure 2× upsampling), the output is still
/// 2048 samples.
#[test]
fn turns_off_without_payload() {
    let mut s = SbrDecoder::new(22050);
    let mut output = vec![Vec::new()];
    let input = vec![vec![0.01f32; 1024]];
    s.apply(Some(&sce_payload(40, true)), &input, &mut output);
    assert!(s.diag().started);
    s.apply(None, &input, &mut output);
    assert!(!s.diag().started);
    assert_eq!(output[0].len(), 2048);
    // Corrupt (truncated) payload: no panic, SBR off.
    let mut truncated = sce_payload(40, true);
    truncated.bits = 20;
    s.apply(Some(&truncated), &input, &mut output);
    assert!(!s.diag().started);
}
