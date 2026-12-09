//! Inverse MDCT (IMDCT) and AAC windows (sine, KBD).
//!
//! IMDCT definition (ISO/IEC 14496-3 §4.6.11.3.1): x[n] = 2/N Σ X[k] cos(2π/N (n + n0)(k + ½)),
//! n0 = (N/2 + 1)/2. Fast path: N/4-point complex FFT. Pre/post twiddle factor
//! exp(−i·2π(k + ⅛)/N); the output mapping was derived by numerically comparing against the
//! direct formula (test: `fast_matches_direct`).

use std::f64::consts::PI;

#[derive(Clone, Copy, Default)]
struct C {
    re: f32,
    im: f32,
}

impl C {
    fn mul(self, o: C) -> C {
        C {
            re: self.re * o.re - self.im * o.im,
            im: self.re * o.im + self.im * o.re,
        }
    }
}

/// Radix-2 complex FFT (forward, exp(−i2πkn/N)).
struct Fft {
    n: usize,
    twiddle: Vec<C>,
    bit_reverse: Vec<usize>,
}

impl Fft {
    fn new(n: usize) -> Self {
        assert!(n.is_power_of_two());
        let bits = n.trailing_zeros();
        let bit_reverse = (0..n)
            .map(|i| i.reverse_bits() >> (usize::BITS - bits))
            .collect();
        let twiddle = (0..n / 2)
            .map(|k| {
                let a = -2.0 * PI * k as f64 / n as f64;
                C {
                    re: a.cos() as f32,
                    im: a.sin() as f32,
                }
            })
            .collect();
        Fft {
            n,
            twiddle,
            bit_reverse,
        }
    }

    fn apply(&self, x: &mut [C]) {
        for i in 0..self.n {
            let j = self.bit_reverse[i];
            if i < j {
                x.swap(i, j);
            }
        }
        let mut size = 2;
        while size <= self.n {
            let step = self.n / size;
            for start in (0..self.n).step_by(size) {
                for k in 0..size / 2 {
                    let w = self.twiddle[k * step];
                    let a = x[start + k];
                    let b = x[start + k + size / 2].mul(w);
                    x[start + k] = C {
                        re: a.re + b.re,
                        im: a.im + b.im,
                    };
                    x[start + k + size / 2] = C {
                        re: a.re - b.re,
                        im: a.im - b.im,
                    };
                }
            }
            size *= 2;
        }
    }
}

pub struct Imdct {
    n: usize,
    fft: Fft,
    twiddle: Vec<C>,
    z: Vec<C>,
}

impl Imdct {
    /// `n`: output length (2048 or 256); the input is n/2 coefficients.
    pub fn new(n: usize) -> Self {
        let twiddle = (0..n / 4)
            .map(|k| {
                let a = -2.0 * PI * (k as f64 + 0.125) / n as f64;
                C {
                    re: a.cos() as f32,
                    im: a.sin() as f32,
                }
            })
            .collect();
        Imdct {
            n,
            fft: Fft::new(n / 4),
            twiddle,
            z: vec![C::default(); n / 4],
        }
    }

    pub fn apply(&mut self, x: &[f32], y: &mut [f32]) {
        let n = self.n;
        let (n2, n4, n8) = (n / 2, n / 4, n / 8);
        for k in 0..n4 {
            let c = C {
                re: x[2 * k],
                im: x[n2 - 1 - 2 * k],
            };
            self.z[k] = c.mul(self.twiddle[k]);
        }
        self.fft.apply(&mut self.z);
        let scale = 2.0 / n as f32;
        for k in 0..n4 {
            let v = self.z[k].mul(self.twiddle[k]);
            self.z[k] = C {
                re: v.re * scale,
                im: v.im * scale,
            };
        }
        let z = &self.z;
        for j in 0..n8 {
            y[2 * j] = z[n8 + j].re;
            y[2 * j + 1] = -z[n8 - 1 - j].im;
            y[n4 + 2 * j] = z[j].im;
            y[n4 + 2 * j + 1] = -z[n4 - 1 - j].re;
            y[n2 + 2 * j] = z[n8 + j].im;
            y[n2 + 2 * j + 1] = -z[n8 - 1 - j].re;
            y[n2 + n4 + 2 * j] = -z[j].re;
            y[n2 + n4 + 2 * j + 1] = z[n4 - 1 - j].im;
        }
    }
}

/// Bessel I0 (series).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let y = x * x / 4.0;
    for k in 1..60 {
        term *= y / (k * k) as f64;
        sum += term;
        if term < 1e-15 * sum {
            break;
        }
    }
    sum
}

/// The rising half of the window (n/2 values): shape 0 sine, 1 KBD (long α=4, short α=6).
fn rising(n: usize, kbd: bool) -> Vec<f32> {
    if !kbd {
        return (0..n / 2)
            .map(|i| (PI / n as f64 * (i as f64 + 0.5)).sin() as f32)
            .collect();
    }
    let alpha = if n == 2048 { 4.0 } else { 6.0 };
    let half = n / 2;
    let w: Vec<f64> = (0..=half)
        .map(|j| {
            let r = (j as f64 - half as f64 / 2.0) / (half as f64 / 2.0);
            bessel_i0(PI * alpha * (1.0 - r * r).max(0.0).sqrt())
        })
        .collect();
    let sum: f64 = w.iter().sum();
    let mut acc = 0.0;
    (0..half)
        .map(|i| {
            acc += w[i];
            (acc / sum).sqrt() as f32
        })
        .collect()
}

pub struct Windows {
    /// [shape] → rising half.
    pub long: [Vec<f32>; 2],
    pub short: [Vec<f32>; 2],
}

impl Default for Windows {
    fn default() -> Self {
        Self::new()
    }
}

impl Windows {
    pub fn new() -> Self {
        Windows {
            long: [rising(2048, false), rising(2048, true)],
            short: [rising(256, false), rising(256, true)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct(x: &[f32]) -> Vec<f64> {
        let n = x.len() * 2;
        let n0 = (n as f64 / 2.0 + 1.0) / 2.0;
        (0..n)
            .map(|i| {
                2.0 / n as f64
                    * x.iter()
                        .enumerate()
                        .map(|(k, &v)| {
                            f64::from(v)
                                * (2.0 * PI / n as f64 * (i as f64 + n0) * (k as f64 + 0.5)).cos()
                        })
                        .sum::<f64>()
            })
            .collect()
    }

    #[test]
    fn fast_matches_direct() {
        for n in [256usize, 2048] {
            let mut s = 12345u32;
            let x: Vec<f32> = (0..n / 2)
                .map(|_| {
                    s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (s >> 8) as f32 / (1 << 24) as f32 * 2.0 - 1.0
                })
                .collect();
            let expected = direct(&x);
            let mut y = vec![0f32; n];
            Imdct::new(n).apply(&x, &mut y);
            let error = expected
                .iter()
                .zip(&y)
                .map(|(a, b)| (a - f64::from(*b)).abs())
                .fold(0.0, f64::max);
            assert!(error < 1e-4, "n={n} error {error}");
        }
    }

    #[test]
    fn window_condition() {
        // Princen-Bradley: w[i]² + w[N/2-1-i]² = 1 (its symmetric partner in the rising half).
        let p = Windows::new();
        for w in p.long.iter().chain(p.short.iter()) {
            let n = w.len();
            for i in 0..n {
                let a = w[i] * w[i] + w[n - 1 - i] * w[n - 1 - i];
                assert!((a - 1.0).abs() < 1e-5, "{a}");
            }
        }
    }
}
