//! SBR frequency band tables (ISO/IEC 14496-3 §4.6.18.3): master table (f_master), high/low
//! resolution, noise floor, patches and limiter bands.
//!
//! The floating point steps (pow, log2, round to nearest — ties to even) are done in f32; the
//! product is accumulated step by step so that the band borders come out exactly the same as in
//! the reference decoders.

use super::super::bit::AacResult;
use super::super::sbr_tables as t;
use super::SbrDecoder;

/// Splits `start`–`end` into `count` logarithmic bands; the band widths.
fn make_bands(start: i32, end: i32, count: usize) -> Vec<i32> {
    let base = (end as f32 / start as f32).powf(1.0 / count as f32);
    let mut product = start as f32;
    let mut prev = start;
    let mut v = vec![0i32; count];
    for x in v.iter_mut().take(count - 1) {
        product *= base;
        let now = product.round_ties_even() as i32;
        *x = now - prev;
        prev = now;
    }
    v[count - 1] = end - prev;
    v
}

/// lrintf(x): to nearest, ties to even.
fn lrint(x: f32) -> i32 {
    x.round_ties_even() as i32
}

impl SbrDecoder {
    /// When the header changes: master and derived tables. Error → the caller turns SBR off.
    pub(super) fn build_tables(&mut self) -> AacResult<()> {
        self.master_table()?;
        self.derived_tables()
    }

    fn master_table(&mut self) -> AacResult<()> {
        let sp = self.spectrum;
        let rate = self.sample_rate;
        let offset = match rate {
            16000 => &t::OFFSET[0],
            22050 => &t::OFFSET[1],
            24000 => &t::OFFSET[2],
            32000 => &t::OFFSET[3],
            44100 | 48000 | 64000 => &t::OFFSET[4],
            88200 | 96000 | 128_000 | 176_400 | 192_000 => &t::OFFSET[5],
            _ => return Err(format!("SBR: {rate} Hz is not supported")),
        };
        let temp: u32 = if rate < 32000 {
            3000
        } else if rate < 64000 {
            4000
        } else {
            5000
        };
        let start_min = ((temp << 7) + (rate >> 1)) / rate;
        let stop_min = ((temp << 8) + (rate >> 1)) / rate;
        let k0 = start_min as i32 + i32::from(offset[sp.start as usize]);
        let mut k2 = match sp.stop {
            0..=13 => {
                let mut d = make_bands(stop_min as i32, 64, 13);
                d.sort_unstable();
                stop_min as i32 + d.iter().take(sp.stop as usize).sum::<i32>()
            }
            14 => 2 * k0,
            15 => 3 * k0,
            _ => return Err("SBR bs_stop_freq invalid".into()),
        };
        k2 = k2.min(64);
        let max = if rate <= 32000 {
            48
        } else if rate == 44100 {
            35
        } else if rate >= 48000 {
            32
        } else {
            return Err(format!("SBR: {rate} Hz is not supported"));
        };
        if k0 <= 0 || k2 - k0 > max {
            return Err(format!("SBR: too many QMF subbands ({})", k2 - k0));
        }
        let xover = sp.xover as usize;
        let mut f = [0i32; 49];
        let n_master;
        if sp.scale == 0 {
            let dk = i32::from(sp.alter_scale) + 1;
            let n = (((k2 - k0 + (dk & 2)) >> dk) << 1) as usize;
            if n == 0 || xover >= n || n > 48 {
                return Err("SBR n_master invalid".into());
            }
            for x in f.iter_mut().take(n + 1).skip(1) {
                *x = dk;
            }
            let diff = k2 - k0 - n as i32 * dk;
            if diff < 0 {
                f[1] -= 1;
                if diff < -1 {
                    f[2] -= 1;
                }
            } else if diff > 0 {
                f[n] += 1;
            }
            f[0] = k0;
            for i in 1..=n {
                f[i] += f[i - 1];
            }
            n_master = n;
        } else {
            let half = 7 - i32::from(sp.scale);
            let two_regions = 49 * k2 > 110 * k0;
            let k1 = if two_regions { 2 * k0 } else { k2 };
            let nb0 = lrint(half as f32 * (k1 as f32 / k0 as f32).log2()) * 2;
            if nb0 <= 0 {
                return Err("SBR num_bands_0 invalid".into());
            }
            let nb0 = nb0 as usize;
            let mut vk0 = make_bands(k0, k1, nb0);
            vk0.sort_unstable();
            let vdk0_max = vk0[nb0 - 1];
            let mut v0 = vec![k0];
            for &d in &vk0 {
                if d <= 0 {
                    return Err("SBR vDk0 invalid".into());
                }
                v0.push(v0[v0.len() - 1] + d);
            }
            let mut all = v0;
            if two_regions {
                let factor = if sp.alter_scale != 0 {
                    0.769_230_8_f32
                } else {
                    1.0
                };
                let nb1 = lrint(half as f32 * factor * (k2 as f32 / k1 as f32).log2()) * 2;
                if nb1 <= 0 {
                    return Err("SBR num_bands_1 invalid".into());
                }
                let nb1 = nb1 as usize;
                let mut vk1 = make_bands(k1, k2, nb1);
                let vdk1_min = *vk1.iter().min().unwrap_or(&0);
                if vdk1_min < vdk0_max {
                    vk1.sort_unstable();
                    let change = (vdk0_max - vk1[0]).min((vk1[nb1 - 1] - vk1[0]) >> 1);
                    vk1[0] += change;
                    vk1[nb1 - 1] -= change;
                }
                vk1.sort_unstable();
                let mut end = k1;
                for &d in &vk1 {
                    if d <= 0 {
                        return Err("SBR vDk1 invalid".into());
                    }
                    end += d;
                    all.push(end);
                }
            }
            n_master = all.len() - 1;
            if xover >= n_master || n_master > 48 {
                return Err("SBR n_master invalid".into());
            }
            f[..=n_master].copy_from_slice(&all);
        }
        self.k = [k0 as usize, 0, k2 as usize];
        self.n_master = n_master;
        for (d, &s) in self.f_master.iter_mut().zip(&f) {
            *d = s.max(0) as usize;
        }
        Ok(())
    }

    fn derived_tables(&mut self) -> AacResult<()> {
        let xover = self.spectrum.xover as usize;
        self.n[1] = self.n_master - xover;
        self.n[0] = (self.n[1] + 1) >> 1;
        let n1 = self.n[1];
        self.f_high[..=n1].copy_from_slice(&self.f_master[xover..=xover + n1]);
        self.m[1] = self.f_high[n1] - self.f_high[0];
        self.kx[1] = self.f_high[0];
        if self.kx[1] + self.m[1] > 64 {
            return Err("SBR stop border too high".into());
        }
        if self.kx[1] > 32 {
            return Err("SBR start border too high".into());
        }
        self.f_low[0] = self.f_high[0];
        let odd = n1 & 1;
        for k in 1..=self.n[0] {
            self.f_low[k] = self.f_high[2 * k - odd];
        }
        let nq = lrint(
            f32::from(self.spectrum.noise_bands) * (self.k[2] as f32 / self.kx[1] as f32).log2(),
        )
        .max(1) as usize;
        if nq > 5 {
            self.n_q = 1;
            return Err(format!("SBR: too many noise bands ({nq})"));
        }
        self.n_q = nq;
        self.f_noise[0] = self.f_low[0];
        let mut temp = 0;
        for k in 1..=nq {
            temp += (self.n[0] - temp) / (nq + 1 - k);
            self.f_noise[k] = self.f_low[temp];
        }
        self.patches()?;
        self.limiter_table();
        self.channels[0].noise_index = 0;
        self.channels[1].noise_index = 0;
        Ok(())
    }

    /// Patch construction (§4.6.18.6.3, figure 4.46).
    fn patches(&mut self) -> AacResult<()> {
        let k0 = self.k[0] as i32;
        let kx = self.kx[1] as i32;
        let goal_end = (self.kx[1] + self.m[1]) as i32;
        let mut msb = k0;
        let mut usb = kx;
        let goal = ((1000 << 11) + (self.sample_rate as i32 >> 1)) / self.sample_rate as i32;
        let f = |i: i32| -> AacResult<i32> {
            if i < 0 {
                return Err("SBR patches could not be built".into());
            }
            Ok(self.f_master[i as usize] as i32)
        };
        let mut k: i32 = if goal < goal_end {
            let mut k = 0;
            while f(k)? < goal {
                k += 1;
            }
            k
        } else {
            self.n_master as i32
        };
        let (mut last_k, mut last_msb) = (-1, -1);
        let mut sb;
        let mut count = 0usize;
        let mut bands = [0usize; 6];
        let mut start = [0usize; 6];
        for round in 0.. {
            if (k == last_k && msb == last_msb) || round > 64 {
                return Err("SBR patches could not be built".into());
            }
            last_k = k;
            last_msb = msb;
            let mut i = k;
            sb = f(i)?;
            let mut odd = (sb + k0) & 1;
            while sb > k0 - 1 + msb - odd {
                i -= 1;
                sb = f(i)?;
                odd = (sb + k0) & 1;
            }
            if count > 5 {
                return Err(format!("SBR: too many patches ({count})"));
            }
            let nb = (sb - usb).max(0);
            bands[count] = nb as usize;
            start[count] = (k0 - odd - nb).max(0) as usize;
            if nb > 0 {
                usb = sb;
                msb = sb;
                count += 1;
            } else {
                msb = kx;
            }
            if f(k)? - sb < 3 {
                k = self.n_master as i32;
            }
            if sb == goal_end {
                break;
            }
        }
        if count > 1 && bands[count - 1] < 3 {
            count -= 1;
        }
        self.num_patches = count;
        self.patch_bands = bands;
        self.patch_start = start;
        Ok(())
    }

    /// Limiter band table (§4.6.18.3.6).
    pub(super) fn limiter_table(&mut self) {
        let n0 = self.n[0];
        if self.limiter_bands > 0 {
            const BANDS_PER_OCTAVE: [f32; 3] = [1.327_151_7, 1.185_092_8, 1.119_871_6];
            let ratio = BANDS_PER_OCTAVE[self.limiter_bands as usize - 1];
            let np = self.num_patches;
            let mut borders = [0usize; 7];
            borders[0] = self.kx[1];
            for k in 1..=np {
                borders[k] = borders[k - 1] + self.patch_bands[k - 1];
            }
            let is_patch_border = |x: usize| borders[..=np].contains(&x);
            let mut l: Vec<usize> = self.f_low[..=n0].to_vec();
            if np > 1 {
                l.extend_from_slice(&borders[1..np]);
            }
            l.sort_unstable();
            let mut n_lim = (n0 + np).saturating_sub(1);
            let (mut out, mut inp) = (0usize, 1usize);
            while out < n_lim && inp < l.len() {
                if l[inp] as f32 >= l[out] as f32 * ratio {
                    out += 1;
                    l[out] = l[inp];
                    inp += 1;
                } else if l[inp] == l[out] || !is_patch_border(l[inp]) {
                    inp += 1;
                    n_lim -= 1;
                } else if !is_patch_border(l[out]) {
                    l[out] = l[inp];
                    inp += 1;
                    n_lim -= 1;
                } else {
                    out += 1;
                    l[out] = l[inp];
                    inp += 1;
                }
            }
            self.n_lim = n_lim;
            for (d, &s) in self.f_lim.iter_mut().zip(&l) {
                *d = s;
            }
        } else {
            self.f_lim[0] = self.f_low[0];
            self.f_lim[1] = self.f_low[n0];
            self.n_lim = 1;
        }
    }
}
