//! Polyphase synthesis filterbank (§2.4.3.2.2, Figure A.2): 32 subband samples → 32 PCM samples,
//! with the 1024-value V buffer kept between calls.

use std::f64::consts::PI;
use std::sync::OnceLock;

use super::tables::SYNTHESIS_D;

/// `N[i][k] = cos((16 + i)(2k + 1)π / 64)`, i < 64, k < 32.
fn matrix() -> &'static [[f32; 32]; 64] {
    static M: OnceLock<[[f32; 32]; 64]> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = [[0f32; 32]; 64];
        for (i, row) in m.iter_mut().enumerate() {
            for (k, v) in row.iter_mut().enumerate() {
                *v = ((16 + i) as f64 * (2 * k + 1) as f64 * PI / 64.0).cos() as f32;
            }
        }
        m
    })
}

pub struct Synthesis {
    v: [f32; 1024],
    /// Start of the newest 64 values in `v` (a ring instead of shifting).
    offset: usize,
}

impl Default for Synthesis {
    fn default() -> Self {
        Synthesis {
            v: [0.0; 1024],
            offset: 0,
        }
    }
}

impl Synthesis {
    /// One time slot: `s` (32 subband samples) → `pcm` (32 samples).
    pub fn slot(&mut self, s: &[f32; 32], pcm: &mut [f32; 32]) {
        let n = matrix();
        self.offset = (self.offset + 1024 - 64) & 1023;
        for (i, row) in n.iter().enumerate() {
            let mut sum = 0f32;
            for k in 0..32 {
                sum += row[k] * s[k];
            }
            self.v[(self.offset + i) & 1023] = sum;
        }
        // U from V: per 128-value block, its first 32 and last 32 values; windowed by D.
        for (j, out) in pcm.iter_mut().enumerate() {
            let mut sum = 0f32;
            for i in 0..16 {
                let base = (i / 2) * 128 + if i % 2 == 0 { j } else { 96 + j };
                sum += SYNTHESIS_D[j + 32 * i] * self.v[(self.offset + base) & 1023];
            }
            *out = sum;
        }
    }
}
