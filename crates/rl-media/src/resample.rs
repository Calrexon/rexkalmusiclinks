//! Sample rate conversion (e.g. the 44.1 kHz AAC of itag 18 → Discord's 48 kHz). The code is
//! ours: rational-ratio polyphase FIR; the prototype filter is a Blackman-windowed sinc.
//!
//! 44,100 → 48,000: L/M = 160/147. 32 coefficients per phase (~74 dB rejection, delay ~0.35 ms).
//! Input/output is two-channel, interleaved `f32`.

const CHANNELS: usize = 2;
/// Coefficients per phase.
const K: usize = 32;

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

pub struct Resampler {
    l: usize,
    m: usize,
    /// `h[p * K + j]`: the j-th coefficient of phase p.
    h: Vec<f32>,
    /// Input history (frame × channel), K-1 frames of history at the start.
    history: Vec<f32>,
    /// Position of the next output in upsampled time (relative to history[0]).
    t: u64,
    passthrough: bool,
}

impl Resampler {
    pub fn new(input: u32, output: u32) -> Self {
        let g = gcd(u64::from(input), u64::from(output)).max(1);
        let l = (u64::from(output) / g) as usize;
        let m = (u64::from(input) / g) as usize;
        let passthrough = input == output;
        let n = l * K;
        // Cutoff: 90% of the Nyquist of the lower rate, relative to the upsampled rate.
        let fc = 0.45 * f64::from(input.min(output)) / (f64::from(input) * l as f64);
        let mid = (n as f64 - 1.0) / 2.0;
        let mut raw = vec![0f64; n];
        for (i, h) in raw.iter_mut().enumerate() {
            let x = i as f64 - mid;
            let sinc = if x.abs() < 1e-12 {
                2.0 * fc
            } else {
                (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
            };
            let a = 2.0 * std::f64::consts::PI * i as f64 / (n as f64 - 1.0);
            let w = 0.42 - 0.5 * a.cos() + 0.08 * (2.0 * a).cos();
            *h = sinc * w;
        }
        let mut h = vec![0f32; n];
        for p in 0..l {
            // The DC gain of every phase is 1.
            let sum: f64 = (0..K).map(|j| raw[p + j * l]).sum();
            for j in 0..K {
                h[p * K + j] = (raw[p + j * l] / sum) as f32;
            }
        }
        Resampler {
            l,
            m,
            h,
            history: vec![0.0; (K - 1) * CHANNELS],
            t: ((K - 1) * l) as u64,
            passthrough,
        }
    }

    /// Forget the previous audio (seeking).
    pub fn reset(&mut self) {
        self.history.clear();
        self.history.resize((K - 1) * CHANNELS, 0.0);
        self.t = ((K - 1) * self.l) as u64;
    }

    /// Converts `input` and appends it to `output`.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if self.passthrough {
            output.extend_from_slice(input);
            return;
        }
        self.history.extend_from_slice(input);
        let frames = self.history.len() / CHANNELS;
        let (l, m) = (self.l as u64, self.m as u64);
        loop {
            let n = (self.t / l) as usize;
            if n >= frames {
                break;
            }
            let p = (self.t % l) as usize;
            let coefs = &self.h[p * K..p * K + K];
            let (mut left, mut right) = (0f32, 0f32);
            for (j, &c) in coefs.iter().enumerate() {
                let i = (n - j) * CHANNELS;
                left += c * self.history[i];
                right += c * self.history[i + 1];
            }
            output.push(left);
            output.push(right);
            self.t += m;
        }
        // Drop the used input, keep K-1 frames of history.
        let n = (self.t / l) as usize;
        let drop = n.saturating_sub(K - 1).min(frames.saturating_sub(K - 1));
        if drop > 0 {
            self.history.drain(..drop * CHANNELS);
            self.t -= drop as u64 * l;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f64, seconds: f64) -> Vec<f32> {
        let n = (f64::from(rate) * seconds) as usize;
        (0..n)
            .flat_map(|i| {
                let x = (0.5 * (2.0 * std::f64::consts::PI * hz * i as f64 / f64::from(rate)).sin())
                    as f32;
                [x, x]
            })
            .collect()
    }

    /// Amplitude of the `hz` component with Goertzel (one channel).
    fn amplitude(v: &[f32], rate: u32, hz: f64) -> f64 {
        let w = 2.0 * std::f64::consts::PI * hz / f64::from(rate);
        let (mut s1, mut s2) = (0f64, 0f64);
        let n = v.len() / 2;
        for i in 0..n {
            let s = f64::from(v[i * 2]) + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2).sqrt() * 2.0 / n as f64
    }

    #[test]
    fn rate_and_amplitude() {
        let input = sine(44_100, 1000.0, 1.0);
        let mut d = Resampler::new(44_100, 48_000);
        let mut c = Vec::new();
        // Feed in irregular pieces.
        for p in input.chunks(2 * 1023) {
            d.process(p, &mut c);
        }
        let n = c.len() / 2;
        assert!((47_990..=48_000).contains(&n), "{n}");
        let skip = 200 * 2;
        let a = amplitude(&c[skip..c.len() - skip], 48_000, 1000.0);
        assert!((a - 0.5).abs() < 0.01, "1 kHz amplitude {a}");
        // No leakage into another frequency.
        let b = amplitude(&c[skip..c.len() - skip], 48_000, 1100.0);
        assert!(b < 0.01, "leakage {b}");
    }

    #[test]
    fn above_nyquist_rejected() {
        // 23 kHz at 48 kHz is above the Nyquist (22.05 kHz) when going down to 44.1 kHz: it must
        // be rejected.
        let input = sine(48_000, 23_000.0, 0.5);
        let mut d = Resampler::new(48_000, 44_100);
        let mut c = Vec::new();
        d.process(&input, &mut c);
        let sum: f64 =
            c[400..].iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / (c.len() - 400) as f64;
        assert!(sum.sqrt() < 0.01, "aliasing {}", sum.sqrt());
    }

    #[test]
    fn same_rate_passthrough() {
        let mut d = Resampler::new(48_000, 48_000);
        let mut c = Vec::new();
        d.process(&[0.1, 0.2], &mut c);
        assert_eq!(c, vec![0.1, 0.2]);
    }
}
