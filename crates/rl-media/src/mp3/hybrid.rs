//! Hybrid synthesis (§2.4.3.4.10.3–4): per subband a 36-point IMDCT (long blocks) or three
//! 12-point IMDCTs (short blocks), windowing by block type, overlap-add with the previous
//! granule, and frequency inversion of the odd subbands.

use std::f64::consts::PI;
use std::sync::OnceLock;

use super::layer3::{GranuleChannel, LINES};

struct Tables {
    /// `cos36[i * 18 + k]`: cos(π/72 · (2i + 1 + 18) · (2k + 1)).
    cos36: Vec<f32>,
    /// `cos12[i * 6 + k]`: cos(π/24 · (2i + 1 + 6) · (2k + 1)).
    cos12: Vec<f32>,
    /// Long windows by block type 0, 1 (start), 3 (end); index 2 unused.
    window: [[f32; 36]; 4],
    short_window: [f32; 12],
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let cos36 = (0..36)
            .flat_map(|i| {
                (0..18).map(move |k| {
                    (PI / 72.0 * (2 * i + 1 + 18) as f64 * (2 * k + 1) as f64).cos() as f32
                })
            })
            .collect();
        let cos12 = (0..12)
            .flat_map(|i| {
                (0..6).map(move |k| {
                    (PI / 24.0 * (2 * i + 1 + 6) as f64 * (2 * k + 1) as f64).cos() as f32
                })
            })
            .collect();
        let sin36 = |i: usize| (PI / 36.0 * (i as f64 + 0.5)).sin() as f32;
        let sin12 = |i: usize| (PI / 12.0 * (i as f64 + 0.5)).sin() as f32;
        let mut window = [[0f32; 36]; 4];
        #[allow(clippy::needless_range_loop)]
        for i in 0..36 {
            window[0][i] = sin36(i);
            window[1][i] = match i {
                0..18 => sin36(i),
                18..24 => 1.0,
                24..30 => sin12(i - 18),
                _ => 0.0,
            };
            window[3][i] = match i {
                0..6 => 0.0,
                6..12 => sin12(i - 6),
                12..18 => 1.0,
                _ => sin36(i),
            };
        }
        let mut short_window = [0f32; 12];
        for (i, w) in short_window.iter_mut().enumerate() {
            *w = sin12(i);
        }
        Tables {
            cos36,
            cos12,
            window,
            short_window,
        }
    })
}

/// IMDCT + overlap for one channel: `xr` (after reorder / alias reduction) → `out[t][sb]`, the 18
/// time samples of each of the 32 subbands. `overlap` carries the second halves over.
pub fn synthesize(
    g: &GranuleChannel,
    xr: &[f32; LINES],
    overlap: &mut [[f32; 18]; 32],
    out: &mut [[f32; 32]; 18],
) {
    let t = tables();
    let mut y = [0f32; 36];
    for sb in 0..32 {
        let x = &xr[sb * 18..sb * 18 + 18];
        let short = g.short() && !(g.mixed && sb < 2);
        y.fill(0.0);
        if x.iter().all(|&v| v == 0.0) {
            // Silent subband: only the overlap is left.
        } else if short {
            for w in 0..3 {
                for i in 0..12 {
                    let mut s = 0f32;
                    for k in 0..6 {
                        s += x[3 * k + w] * t.cos12[i * 6 + k];
                    }
                    y[6 + 6 * w + i] += s * t.short_window[i];
                }
            }
        } else {
            let block = if g.window_switching && !(g.mixed && sb < 2) {
                usize::from(g.block_type)
            } else {
                0
            };
            let window = &t.window[block];
            for i in 0..36 {
                let mut s = 0f32;
                let c = &t.cos36[i * 18..i * 18 + 18];
                for k in 0..18 {
                    s += x[k] * c[k];
                }
                y[i] = s * window[i];
            }
        }
        for i in 0..18 {
            let mut v = y[i] + overlap[sb][i];
            // Frequency inversion: odd time samples of odd subbands.
            if sb % 2 == 1 && i % 2 == 1 {
                v = -v;
            }
            out[i][sb] = v;
            overlap[sb][i] = y[i + 18];
        }
    }
}
