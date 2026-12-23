//! Dequantization (§4.6.18.3.5), high band generation (§4.6.18.6: LPC, chirp, patches) and high
//! band adjustment (§4.6.18.7: mapping, envelope estimation, gain + limiter, noise/sine addition,
//! time smoothing), building the synthesis input X.

use super::super::bit::AacResult;
use super::super::sbr_tables::NOISE;
use super::{ENV_OFFSET, SLOTS, SbrDecoder, T_HFGEN};

const NOISE_FLOOR_OFFSET: i32 = 6;

/// 2^x (integer x), exact.
fn exp2i(x: i32) -> f32 {
    if (-126..=127).contains(&x) {
        f32::from_bits(((x + 127) as u32) << 23)
    } else if x > 127 {
        f32::INFINITY
    } else if x > -150 {
        f32::from_bits(1 << (x + 149))
    } else {
        0.0
    }
}

/// 2^(q/2) in half steps (1.5 dB): 2^(q>>1) · (√2 or 1); product in f64, result f32.
fn exp2_half(q: i32, extra: i32) -> f32 {
    let tab = [1.0f64, std::f64::consts::SQRT_2];
    (f64::from(exp2i((q >> 1) + extra)) * tab[(q & 1) as usize]) as f32
}

fn sum_squares(x: &[[f32; 2]]) -> f32 {
    let (mut s0, mut s1) = (0f32, 0f32);
    for c in x.chunks_exact(2) {
        s0 += c[0][0] * c[0][0];
        s1 += c[0][1] * c[0][1];
        s0 += c[1][0] * c[1][0];
        s1 += c[1][1] * c[1][1];
    }
    s0 + s1
}

impl SbrDecoder {
    /// Converts the envelope and noise scalefactors to linear energy (coupled stereo included).
    pub(super) fn dequantize(&mut self, paired: bool) {
        let n = self.n;
        let n_q = self.n_q;
        if paired && self.coupled {
            let [k0, k1] = &mut self.channels;
            let pan = if k0.amp_res != 0 { 12 } else { 24 };
            for e in 1..=k0.num_env {
                for k in 0..n[k0.freq_res[e] as usize] {
                    let (q0, q1) = (k0.env_q[e][k], k1.env_q[e][k]);
                    let (mut t1, t2) = if k0.amp_res != 0 {
                        (exp2i(q0 + 7), exp2i(pan - q1))
                    } else {
                        (exp2_half(q0, 7), exp2_half(pan - q1, 0))
                    };
                    if t1 > 1e20 {
                        t1 = 1.0;
                    }
                    let f = t1 / (1.0 + t2);
                    k0.env[e][k] = f;
                    k1.env[e][k] = f * t2;
                }
            }
            for e in 1..=k0.num_noise {
                for k in 0..n_q {
                    let t1 = exp2i(NOISE_FLOOR_OFFSET - k0.noise_q[e][k] + 1);
                    let t2 = exp2i(12 - k1.noise_q[e][k]);
                    let f = t1 / (1.0 + t2);
                    k0.noise[e][k] = f;
                    k1.noise[e][k] = f * t2;
                }
            }
        } else {
            let nch = if paired { 2 } else { 1 };
            for kn in self.channels.iter_mut().take(nch) {
                for e in 1..=kn.num_env {
                    for k in 0..n[kn.freq_res[e] as usize] {
                        let q = kn.env_q[e][k];
                        let mut v = if kn.amp_res != 0 {
                            exp2i(q + 6)
                        } else {
                            exp2_half(q, 6)
                        };
                        if v > 1e20 {
                            v = 1.0;
                        }
                        kn.env[e][k] = v;
                    }
                }
                for e in 1..=kn.num_noise {
                    for k in 0..n_q {
                        kn.noise[e][k] = exp2i(NOISE_FLOOR_OFFSET - kn.noise_q[e][k]);
                    }
                }
            }
        }
    }

    /// Low band X_low: 8 slots from the previous frame (up to band kx[0]), 32 slots from this one.
    pub(super) fn low_band(&mut self, ch: usize) {
        let k = &self.channels[ch];
        let now = &k.w[k.ypos];
        let prev = &k.w[1 - k.ypos];
        for (b, row) in self.x_low.iter_mut().enumerate() {
            *row = [[0.0; 2]; 40];
            if b < self.kx[1] {
                for i in T_HFGEN..SLOTS + T_HFGEN {
                    row[i] = now[i - T_HFGEN][b];
                }
            }
            if b < self.kx[0] {
                for i in 0..T_HFGEN {
                    row[i] = prev[i + SLOTS - T_HFGEN][b];
                }
            }
        }
    }

    /// Inverse filtering: 2nd order covariance LPC coefficients for every band below k0.
    pub(super) fn inverse_filter(&mut self) {
        for k in 0..self.k[0].min(32) {
            let x = &self.x_low[k];
            // phi[i][j]: covariance layout of the spec (§4.6.18.6.2).
            let mut r2 = x[0][0] * x[2][0] + x[0][1] * x[2][1];
            let mut i2 = x[0][0] * x[2][1] - x[0][1] * x[2][0];
            let (mut r1, mut i1, mut r0) = (0f32, 0f32, 0f32);
            for i in 1..38 {
                r0 += x[i][0] * x[i][0] + x[i][1] * x[i][1];
                r1 += x[i][0] * x[i + 1][0] + x[i][1] * x[i + 1][1];
                i1 += x[i][0] * x[i + 1][1] - x[i][1] * x[i + 1][0];
                r2 += x[i][0] * x[i + 2][0] + x[i][1] * x[i + 2][1];
                i2 += x[i][0] * x[i + 2][1] - x[i][1] * x[i + 2][0];
            }
            let p011 = [r2, i2]; // phi[0][1]
            let p22 = r0 + x[0][0] * x[0][0] + x[0][1] * x[0][1]; // phi[2][1][0]
            let p10 = r0 + x[38][0] * x[38][0] + x[38][1] * x[38][1]; // phi[1][0][0]
            let p11 = [
                r1 + x[0][0] * x[1][0] + x[0][1] * x[1][1],
                i1 + x[0][0] * x[1][1] - x[0][1] * x[1][0],
            ]; // phi[1][1]
            let p00 = [
                r1 + x[38][0] * x[39][0] + x[38][1] * x[39][1],
                i1 + x[38][0] * x[39][1] - x[38][1] * x[39][0],
            ]; // phi[0][0]
            let dk = p22 * p10 - (p11[0] * p11[0] + p11[1] * p11[1]) / 1.000_001;
            let mut a1 = [0f32; 2];
            if dk != 0.0 {
                let re = p00[0] * p11[0] - p00[1] * p11[1] - p011[0] * p10;
                let im = p00[0] * p11[1] + p00[1] * p11[0] - p011[1] * p10;
                a1 = [re / dk, im / dk];
            }
            let mut a0 = [0f32; 2];
            if p10 != 0.0 {
                let re = p00[0] + a1[0] * p11[0] + a1[1] * p11[1];
                let im = p00[1] + a1[1] * p11[0] - a1[0] * p11[1];
                a0 = [-re / p10, -im / p10];
            }
            if a1[0] * a1[0] + a1[1] * a1[1] >= 16.0 || a0[0] * a0[0] + a0[1] * a0[1] >= 16.0 {
                a1 = [0.0; 2];
                a0 = [0.0; 2];
            }
            self.alpha0[k] = a0;
            self.alpha1[k] = a1;
        }
    }

    /// Chirp (bandwidth) factors.
    pub(super) fn chirp(&mut self, ch: usize) {
        const BW: [f32; 4] = [0.0, 0.75, 0.9, 0.98];
        let k = &mut self.channels[ch];
        for i in 0..self.n_q {
            let mut new = if k.invf[0][i] + k.invf[1][i] == 1 {
                0.6
            } else {
                BW[k.invf[0][i] as usize]
            };
            if new < k.bw[i] {
                new = 0.75 * new + 0.25 * k.bw[i];
            } else {
                new = 0.906_25 * new + 0.093_75 * k.bw[i];
            }
            k.bw[i] = if new < 0.015_625 { 0.0 } else { new };
        }
    }

    /// High band generation: copies the low band up with patches, whitens it with LPC.
    pub(super) fn hf_generate(&mut self, ch: usize) -> AacResult<()> {
        let kn = &self.channels[ch];
        let start = 2 * kn.t_env[0] as usize;
        let end = 2 * kn.t_env[kn.num_env] as usize;
        let mut g: i32 = 0;
        let mut k = self.kx[1];
        for j in 0..self.num_patches {
            for x in 0..self.patch_bands[j] {
                let p = self.patch_start[j] + x;
                while g <= self.n_q as i32 && k >= self.f_noise[g as usize] {
                    g += 1;
                }
                g -= 1;
                if g < 0 || p >= 32 || k >= 64 {
                    return Err("SBR: subband not found".into());
                }
                let bw = kn.bw[g as usize];
                let a = [
                    self.alpha1[p][0] * bw * bw,
                    self.alpha1[p][1] * bw * bw,
                    self.alpha0[p][0] * bw,
                    self.alpha0[p][1] * bw,
                ];
                let xl = &self.x_low[p];
                let xh = &mut self.x_high[k];
                for i in start + ENV_OFFSET..end + ENV_OFFSET {
                    xh[i][0] = xl[i - 2][0] * a[0] - xl[i - 2][1] * a[1] + xl[i - 1][0] * a[2]
                        - xl[i - 1][1] * a[3]
                        + xl[i][0];
                    xh[i][1] = xl[i - 2][1] * a[0]
                        + xl[i - 2][0] * a[1]
                        + xl[i - 1][1] * a[2]
                        + xl[i - 1][0] * a[3]
                        + xl[i][1];
                }
                k += 1;
            }
        }
        let top = self.m[1] + self.kx[1];
        for row in self.x_high.iter_mut().take(top).skip(k) {
            *row = [[0.0; 2]; 40];
        }
        Ok(())
    }

    /// Maps the envelope/noise/sine values onto the QMF bands.
    pub(super) fn map_bands(&mut self, ch: usize) -> AacResult<()> {
        let kx = self.kx[1];
        let kn = &mut self.channels[ch];
        for s in kn.s_index.iter_mut().skip(1) {
            *s = [0; 48];
        }
        for e in 0..kn.num_env {
            let res = kn.freq_res[e + 1] as usize;
            let ilim = self.n[res];
            let table: &[usize] = if res == 1 { &self.f_high } else { &self.f_low };
            if table[0] != kx {
                return Err("SBR: kx does not match the table start".into());
            }
            for i in 0..ilim {
                for m in table[i]..table[i + 1] {
                    self.e_orig[e][m - kx] = kn.env[e + 1][i];
                }
            }
            let kq = usize::from(kn.num_noise > 1 && kn.t_env[e] >= kn.t_q[1]);
            for i in 0..self.n_q {
                for m in self.f_noise[i]..self.f_noise[i + 1] {
                    self.q_mapped[e][m - kx] = kn.noise[kq + 1][i];
                }
            }
            if kn.has_harmonic {
                for i in 0..self.n[1] {
                    let mid = (self.f_high[i] + self.f_high[i + 1]) >> 1;
                    let on = e as i32 >= kn.e_a[1] || kn.s_index[0][mid - kx] == 1;
                    kn.s_index[e + 1][mid - kx] = kn.harmonic[i] * u8::from(on);
                }
            }
            for i in 0..ilim {
                let any = (table[i]..table[i + 1]).any(|m| kn.s_index[e + 1][m - kx] != 0);
                for m in table[i]..table[i + 1] {
                    self.s_mapped[e][m - kx] = u8::from(any);
                }
            }
        }
        kn.s_index[0] = kn.s_index[kn.num_env];
        Ok(())
    }

    /// Per-envelope estimate of the current high band energy.
    pub(super) fn estimate_envelope(&mut self, ch: usize) {
        let kn = &self.channels[ch];
        let kx = self.kx[1];
        for e in 0..kn.num_env {
            let ilb = (kn.t_env[e] * 2) as usize + ENV_OFFSET;
            let iub = (kn.t_env[e + 1] * 2) as usize + ENV_OFFSET;
            if ilb >= 40 {
                return;
            }
            let iub = iub.min(40);
            if self.interpol_freq {
                let inv = 0.5 / (kn.t_env[e + 1] - kn.t_env[e]) as f32;
                for m in 0..self.m[1] {
                    let s = sum_squares(&self.x_high[m + kx][ilb..iub]);
                    self.e_curr[e][m] = s * inv;
                }
            } else {
                let res = kn.freq_res[e + 1] as usize;
                let table: &[usize] = if res == 1 { &self.f_high } else { &self.f_low };
                let len = 2 * (kn.t_env[e + 1] - kn.t_env[e]);
                for p in 0..self.n[res] {
                    let mut s = 0f32;
                    let denom = len * (table[p + 1] - table[p]) as i32;
                    for row in &self.x_high[table[p]..table[p + 1]] {
                        s += sum_squares(&row[ilb..iub]);
                    }
                    s /= denom as f32;
                    for k in table[p]..table[p + 1] {
                        self.e_curr[e][k - kx] = s;
                    }
                }
            }
        }
    }

    /// Gain, noise and sine levels; limiter and gain boost.
    pub(super) fn compute_gains(&mut self, ch: usize) {
        const LIMITER_GAINS: [f32; 4] = [0.70795, 1.0, 1.41254, 10_000_000_000.0];
        let kn = &self.channels[ch];
        let kx = self.kx[1];
        for e in 0..kn.num_env {
            let ei = e as i32;
            let delta = !(ei == kn.e_a[1] || ei == kn.e_a[0]);
            let deltaf = if delta { 1.0f32 } else { 0.0 };
            for k in 0..self.n_lim {
                let range = self.f_lim[k] - kx..self.f_lim[k + 1] - kx;
                for m in range.clone() {
                    let orig = self.e_orig[e][m];
                    let q = self.q_mapped[e][m];
                    let curr = self.e_curr[e][m];
                    let temp = orig / (1.0 + q);
                    self.q_m[e][m] = (temp * q).sqrt();
                    self.s_m[e][m] = (temp * f32::from(kn.s_index[e + 1][m])).sqrt();
                    let g = if self.s_mapped[e][m] == 0 {
                        (orig / ((1.0 + curr) * (1.0 + q * deltaf))).sqrt()
                    } else {
                        (orig * q / ((1.0 + curr) * (1.0 + q))).sqrt()
                    };
                    self.gain[e][m] = g + f32::MIN_POSITIVE;
                }
                let (mut t0, mut t1) = (0f32, 0f32);
                for m in range.clone() {
                    t0 += self.e_orig[e][m];
                    t1 += self.e_curr[e][m];
                }
                let max = LIMITER_GAINS[self.limiter_gains as usize]
                    * ((f32::EPSILON + t0) / (f32::EPSILON + t1)).sqrt();
                let max = max.min(100_000.0);
                for m in range.clone() {
                    let q_max = self.q_m[e][m] * max / self.gain[e][m];
                    self.q_m[e][m] = self.q_m[e][m].min(q_max);
                    self.gain[e][m] = self.gain[e][m].min(max);
                }
                let (mut t0, mut t1) = (0f32, 0f32);
                for m in range.clone() {
                    t0 += self.e_orig[e][m];
                    let g = self.gain[e][m];
                    let s = self.s_m[e][m];
                    let qq = if delta && s == 0.0 {
                        self.q_m[e][m] * self.q_m[e][m]
                    } else {
                        0.0
                    };
                    t1 += self.e_curr[e][m] * g * g + s * s + qq;
                }
                let boost = ((f32::EPSILON + t0) / (f32::EPSILON + t1)).sqrt();
                let boost = boost.min(1.584_893_2);
                for m in range {
                    self.gain[e][m] *= boost;
                    self.q_m[e][m] *= boost;
                    self.s_m[e][m] *= boost;
                }
            }
        }
    }

    /// Writes the adjusted high band into Y: gain (time smoothed), noise or sine.
    pub(super) fn hf_assemble(&mut self, ch: usize) {
        const SMOOTH: [f32; 5] = [
            0.333_333_33,
            0.301_502_83,
            0.218_169_5,
            0.115_163_83,
            0.031_830_5,
        ];
        let h_sl = if self.smoothing_mode { 0 } else { 4 };
        let kx = self.kx[1];
        let m_max = self.m[1];
        let reset = self.reset_flag;
        let kn = &mut self.channels[ch];
        let ypos = kn.ypos;
        let t0 = 2 * kn.t_env[0] as usize;
        if reset {
            for i in 0..h_sl {
                kn.g_temp[i + t0][..m_max].copy_from_slice(&self.gain[0][..m_max]);
                kn.q_temp[i + t0][..m_max].copy_from_slice(&self.q_m[0][..m_max]);
            }
        } else if h_sl > 0 {
            let old = 2 * kn.t_env_prev as usize;
            for i in 0..4 {
                kn.g_temp[i + t0] = kn.g_temp[i + old];
                kn.q_temp[i + t0] = kn.q_temp[i + old];
            }
        }
        for e in 0..kn.num_env {
            for i in 2 * kn.t_env[e] as usize..2 * kn.t_env[e + 1] as usize {
                kn.g_temp[h_sl + i][..m_max].copy_from_slice(&self.gain[e][..m_max]);
                kn.q_temp[h_sl + i][..m_max].copy_from_slice(&self.q_m[e][..m_max]);
            }
        }
        let mut ig = kn.noise_index;
        let mut is = kn.sine_index;
        let sign_kx: f32 = if kx & 1 == 1 { -1.0 } else { 1.0 };
        let mut g_filt = [0f32; 48];
        let mut q_filt = [0f32; 48];
        for e in 0..kn.num_env {
            let transient = e as i32 == kn.e_a[0] || e as i32 == kn.e_a[1];
            for i in 2 * kn.t_env[e] as usize..2 * kn.t_env[e + 1] as usize {
                if h_sl > 0 && !transient {
                    let idx = i + h_sl;
                    for m in 0..m_max {
                        let (mut g, mut q) = (0f32, 0f32);
                        for (j, &h) in SMOOTH.iter().enumerate() {
                            g += kn.g_temp[idx - j][m] * h;
                            q += kn.q_temp[idx - j][m] * h;
                        }
                        g_filt[m] = g;
                        q_filt[m] = q;
                    }
                } else {
                    g_filt[..m_max].copy_from_slice(&kn.g_temp[i + h_sl][..m_max]);
                    // Noise row `i` (without the h_SL shift), as the reference decoder does;
                    // since no noise is added in a transient envelope, it is only used when
                    // h_SL = 0.
                    q_filt[..m_max].copy_from_slice(&kn.q_temp[i][..m_max]);
                }
                let y = &mut kn.y[ypos][i];
                for m in 0..m_max {
                    let xh = self.x_high[kx + m][i + ENV_OFFSET];
                    y[kx + m] = [xh[0] * g_filt[m], xh[1] * g_filt[m]];
                }
                // Sine phase: index 0..3 → (1, 0), (0, ±1), (−1, 0), (0, ∓1); the imaginary part
                // changes sign per band ((−1)^(kx+m)).
                let (f0, mut f1) = match is {
                    0 => (1.0f32, 0.0f32),
                    1 => (0.0, sign_kx),
                    2 => (-1.0, 0.0),
                    _ => (0.0, -sign_kx),
                };
                let s_m = &self.s_m[e];
                let mut gi = ig;
                for m in 0..m_max {
                    gi = (gi + 1) & 0x1ff;
                    let yy = &mut y[kx + m];
                    if s_m[m] != 0.0 || transient {
                        yy[0] += s_m[m] * f0;
                        yy[1] += s_m[m] * f1;
                    } else {
                        yy[0] += q_filt[m] * NOISE[gi][0];
                        yy[1] += q_filt[m] * NOISE[gi][1];
                    }
                    f1 = -f1;
                }
                ig = (ig + m_max) & 0x1ff;
                is = (is + 1) & 3;
            }
        }
        kn.noise_index = ig;
        kn.sine_index = is;
    }

    /// Synthesis input: the low band from X_low, the high band from Y (including the overflowing
    /// part of the previous frame).
    pub(super) fn build_x(&mut self, ch: usize) {
        let kn = &self.channels[ch];
        let y0 = &kn.y[1 - kn.ypos];
        let y1 = &kn.y[kn.ypos];
        let i_temp = (2 * kn.t_env_prev - SLOTS as i32).max(0) as usize;
        let x = &mut self.x[ch];
        *x = [[[0.0; 2]; 64]; 38];
        for (i, row) in x.iter_mut().enumerate() {
            let (kx, m, prev) = if i < i_temp {
                (self.kx[0], self.m[0], true)
            } else {
                (self.kx[1], self.m[1], false)
            };
            for (d, xd) in row.iter_mut().zip(&self.x_low).take(kx.min(32)) {
                *d = xd[i + ENV_OFFSET];
            }
            let top = (kx + m).min(64);
            if prev {
                row[kx..top].copy_from_slice(&y0[i + SLOTS][kx..top]);
            } else if i < SLOTS {
                row[kx..top].copy_from_slice(&y1[i][kx..top]);
            }
        }
    }
}
