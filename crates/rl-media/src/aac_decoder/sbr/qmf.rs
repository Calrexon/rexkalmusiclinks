//! QMF filter banks (ISO/IEC 14496-3 §4.6.18.4): 32-band complex analysis, 64-band complex
//! synthesis. Direct definition (precomputed cosine/sine tables, dot product).
//!
//! Analysis:  X(k) = Σₙ u(n) · 2·exp(iπ(k+½)(2n−½)/64),   u(n) = Σⱼ x(n+64j)·c(2(n+64j))
//! Synthesis: v(n) = (1/64) Σₖ Re{X(k) · exp(iπ(k+½)(2n−255)/128)}
//!
//! Scale: the analysis input is multiplied by 32768 (the SBR computations are on the 16-bit
//! scale), the synthesis output is divided by 32768 (folded into the table).
//!
//! The sign is as in the definition: since the noise table and sine phase are added to X
//! directly, the sign changes the output; the sign of the definition gave a result identical to
//! ffmpeg's output sample by sample (the opposite sign: ~2 dB in the high band). The window
//! values c(384) and c(512) are negative (as in the table).

use std::f64::consts::PI;
use std::sync::OnceLock;

use super::super::sbr_tables::QMF_WINDOW;
use super::{Channel, SLOTS};

struct Tables {
    /// Analysis: row 2k real, 2k+1 imaginary; each row 64 coefficients.
    analysis: Vec<f32>,
    /// Synthesis: row n (128), each row 128 coefficients (real, imaginary factor per band).
    synthesis: Vec<f32>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut analysis = vec![0f32; 64 * 64];
        for k in 0..32 {
            for n in 0..64 {
                let a = PI * (k as f64 + 0.5) * (2.0 * n as f64 - 0.5) / 64.0;
                analysis[(2 * k) * 64 + n] = (2.0 * a.cos()) as f32;
                analysis[(2 * k + 1) * 64 + n] = (2.0 * a.sin()) as f32;
            }
        }
        let mut synthesis = vec![0f32; 128 * 128];
        let scale = 1.0 / (64.0 * 32768.0);
        for n in 0..128 {
            for k in 0..64 {
                let a = PI * (k as f64 + 0.5) * (2.0 * n as f64 - 255.0) / 128.0;
                synthesis[n * 128 + 2 * k] = (a.cos() * scale) as f32;
                synthesis[n * 128 + 2 * k + 1] = (-a.sin() * scale) as f32;
            }
        }
        Tables {
            analysis,
            synthesis,
        }
    })
}

/// Dot product with eight accumulators (length a multiple of 8; the compiler vectorizes it).
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut t = [0f32; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for i in 0..8 {
            t[i] += x[i] * y[i];
        }
    }
    ((t[0] + t[4]) + (t[1] + t[5])) + ((t[2] + t[6]) + (t[3] + t[7]))
}

/// 1024 core samples → W[ypos] (32 slots × 32 bands).
pub(super) fn analysis(k: &mut Channel, input: &[f32], ypos: usize) {
    let t = tables();
    let x = &mut k.analysis;
    x.copy_within(1024..1312, 0);
    for (d, &s) in x[288..].iter_mut().zip(input) {
        *d = s * 32768.0;
    }
    let mut u = [0f32; 64];
    for i in 0..SLOTS {
        // x_spec(m) = x[32i + 319 − m] (newest sample m = 0).
        let win = &x[32 * i..32 * i + 320];
        for (n, un) in u.iter_mut().enumerate() {
            let mut s = 0f32;
            for j in 0..5 {
                let m = n + 64 * j;
                s += win[319 - m] * QMF_WINDOW[2 * m];
            }
            *un = s;
        }
        let w = &mut k.w[ypos][i];
        for (b, wb) in w.iter_mut().enumerate() {
            wb[0] = dot(&u, &t.analysis[(2 * b) * 64..(2 * b + 1) * 64]);
            wb[1] = dot(&u, &t.analysis[(2 * b + 1) * 64..(2 * b + 2) * 64]);
        }
    }
}

/// X (32 slots × 64 bands) → 2048 output samples (±1).
pub(super) fn synthesis(v: &mut [f32], x: &[[[f32; 2]; 64]; 38], output: &mut [f32]) {
    let t = tables();
    for (i, row) in x.iter().take(SLOTS).enumerate() {
        v.copy_within(0..1152, 128);
        let flat = row.as_flattened();
        for (n, vn) in v[..128].iter_mut().enumerate() {
            *vn = dot(flat, &t.synthesis[n * 128..(n + 1) * 128]);
        }
        let c = &QMF_WINDOW;
        let o = &mut output[64 * i..64 * i + 64];
        for (j, oj) in o.iter_mut().enumerate() {
            let mut s = 0f32;
            for l in 0..5 {
                s += v[256 * l + j] * c[128 * l + j];
                s += v[256 * l + 192 + j] * c[128 * l + 64 + j];
            }
            *oj = s;
        }
    }
}
