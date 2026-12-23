//! SBR payload parsing (ISO/IEC 14496-3 §4.4.2.8, tables 4.62–4.71): header, grid, delta
//! direction, inverse filtering mode, envelope and noise floor (Huffman), harmonics, extension
//! (PS is skipped).

use std::sync::OnceLock;

use super::super::bit::{AacResult, BitReader};
use super::super::huffman::Codebook;
use super::super::lc::SbrPayload;
use super::super::sbr_tables as t;
use super::{Channel, FIXFIX, SbrDecoder, SpectrumParams, VARFIX};

/// Codebook indices (the order in `sbr_tables::HUFFMAN`).
const T_ENV_15: usize = 0;
const F_ENV_15: usize = 1;
const T_BAL_15: usize = 2;
const F_BAL_15: usize = 3;
const T_ENV_30: usize = 4;
const F_ENV_30: usize = 5;
const T_BAL_30: usize = 6;
const F_BAL_30: usize = 7;
const T_NOISE_30: usize = 8;
const T_NOISE_BAL_30: usize = 9;

fn codebooks() -> &'static [Codebook] {
    static K: OnceLock<Vec<Codebook>> = OnceLock::new();
    K.get_or_init(|| {
        t::HUFFMAN
            .iter()
            .map(|&(u, k)| Codebook::new(u, k))
            .collect()
    })
}

fn huffman(b: &mut BitReader, no: usize) -> AacResult<i32> {
    Ok(i32::from(codebooks()[no].decode(b)?) + t::HUFFMAN_OFFSET[no])
}

/// ceil(log2(i + 1)): number of bs_pointer bits.
const CEIL_LOG2: [u32; 6] = [0, 1, 2, 2, 3, 3];

impl SbrDecoder {
    /// sbr_extension_data: skips the CRC, reads the header and the data. Error → pure upsampling.
    pub(super) fn read_payload(&mut self, y: &SbrPayload) {
        self.reset_flag = false;
        let mut b = BitReader::limited(&y.data, y.bits);
        // kx/M of the previous frame (for build_x).
        self.kx[0] = self.kx[1];
        self.m[0] = self.m[1];
        self.kx_m_pushed = true;
        if self.read_payload_body(&mut b, y).is_err() {
            self.turn_off();
        }
    }

    fn read_payload_body(&mut self, b: &mut BitReader, y: &SbrPayload) -> AacResult<()> {
        if y.kind == 0xE {
            b.skip(10)?; // bs_sbr_crc_bits (not checked)
        }
        if b.bit()? {
            self.read_header(b)?;
        }
        if self.reset_flag && self.build_tables().is_err() {
            self.turn_off();
        }
        if self.started {
            self.paired = y.paired;
            self.ready_for_dequant = true;
            if y.paired {
                self.read_cpe(b)?;
            } else {
                self.read_sce(b)?;
            }
            // bs_extended_data: all extensions, PS included, are skipped.
            if b.bit()? {
                let mut n = b.read(4)? as usize;
                if n == 15 {
                    n += b.read(8)? as usize;
                }
                b.skip(n * 8)?;
            }
        }
        Ok(())
    }

    fn read_header(&mut self, b: &mut BitReader) -> AacResult<()> {
        self.started = true;
        self.ready_for_dequant = false;
        let old = self.spectrum;
        let old_limiter = self.limiter_bands;
        self.header_amp_res = b.read(1)? as u8;
        let mut s = SpectrumParams {
            start: b.read(4)? as i8,
            stop: b.read(4)? as i8,
            xover: b.read(3)? as i8,
            scale: 2,
            alter_scale: 1,
            noise_bands: 2,
        };
        b.skip(2)?; // bs_reserved
        let extra1 = b.bit()?;
        let extra2 = b.bit()?;
        if extra1 {
            s.scale = b.read(2)? as i8;
            s.alter_scale = b.read(1)? as i8;
            s.noise_bands = b.read(2)? as i8;
        }
        self.spectrum = s;
        if s != old {
            self.reset_flag = true;
        }
        if extra2 {
            self.limiter_bands = b.read(2)? as u8;
            self.limiter_gains = b.read(2)? as u8;
            self.interpol_freq = b.bit()?;
            self.smoothing_mode = b.bit()?;
        } else {
            self.limiter_bands = 2;
            self.limiter_gains = 2;
            self.interpol_freq = true;
            self.smoothing_mode = true;
        }
        if self.limiter_bands != old_limiter && !self.reset_flag && self.n_master > 0 {
            self.limiter_table();
        }
        Ok(())
    }

    fn read_sce(&mut self, b: &mut BitReader) -> AacResult<()> {
        if b.bit()? {
            b.skip(4)?; // bs_reserved
        }
        self.coupled = false;
        read_grid(&mut self.channels[0], b, self.header_amp_res)?;
        read_dtdf(&mut self.channels[0], b)?;
        read_invf(&mut self.channels[0], b, self.n_q)?;
        self.read_envelope(b, 0)?;
        self.read_noise(b, 0)?;
        read_harmonic(&mut self.channels[0], b, self.n[1])
    }

    fn read_cpe(&mut self, b: &mut BitReader) -> AacResult<()> {
        if b.bit()? {
            b.skip(8)?; // bs_reserved
        }
        self.coupled = b.bit()?;
        if self.coupled {
            read_grid(&mut self.channels[0], b, self.header_amp_res)?;
            let [k0, k1] = &mut self.channels;
            copy_grid(k1, k0);
            read_dtdf(&mut self.channels[0], b)?;
            read_dtdf(&mut self.channels[1], b)?;
            read_invf(&mut self.channels[0], b, self.n_q)?;
            self.channels[1].invf[1] = self.channels[1].invf[0];
            self.channels[1].invf[0] = self.channels[0].invf[0];
            self.read_envelope(b, 0)?;
            self.read_noise(b, 0)?;
            self.read_envelope(b, 1)?;
            self.read_noise(b, 1)?;
        } else {
            read_grid(&mut self.channels[0], b, self.header_amp_res)?;
            read_grid(&mut self.channels[1], b, self.header_amp_res)?;
            read_dtdf(&mut self.channels[0], b)?;
            read_dtdf(&mut self.channels[1], b)?;
            read_invf(&mut self.channels[0], b, self.n_q)?;
            read_invf(&mut self.channels[1], b, self.n_q)?;
            self.read_envelope(b, 0)?;
            self.read_envelope(b, 1)?;
            self.read_noise(b, 0)?;
            self.read_noise(b, 1)?;
        }
        read_harmonic(&mut self.channels[0], b, self.n[1])?;
        read_harmonic(&mut self.channels[1], b, self.n[1])
    }

    /// Envelope scalefactors (sbr_envelope).
    fn read_envelope(&mut self, b: &mut BitReader, ch: usize) -> AacResult<()> {
        let balance = self.coupled && ch == 1;
        let delta = if balance { 2 } else { 1 };
        let odd = self.n[1] & 1;
        let n = self.n;
        let k = &mut self.channels[ch];
        let (bits, t_no, f_no) = match (balance, k.amp_res != 0) {
            (true, true) => (5, T_BAL_30, F_BAL_30),
            (true, false) => (6, T_BAL_15, F_BAL_15),
            (false, true) => (6, T_ENV_30, F_ENV_30),
            (false, false) => (7, T_ENV_15, F_ENV_15),
        };
        for i in 0..k.num_env {
            let res = k.freq_res[i + 1];
            let bands = n[res as usize];
            if k.df_env[i] {
                // Delta in time: the value of the previous envelope (resolution mapped if needed).
                for j in 0..bands {
                    let prev = if res == k.freq_res[i] {
                        k.env_q[i][j]
                    } else if res == 1 {
                        k.env_q[i][(j + odd) >> 1]
                    } else {
                        k.env_q[i][if j == 0 { 0 } else { 2 * j - odd }]
                    };
                    let v = prev + delta * huffman(b, t_no)?;
                    if !(0..=127).contains(&v) {
                        return Err(format!("SBR envelope value {v} invalid"));
                    }
                    k.env_q[i + 1][j] = v;
                }
            } else {
                k.env_q[i + 1][0] = delta * b.read(bits)? as i32;
                for j in 1..bands {
                    let v = k.env_q[i + 1][j - 1] + delta * huffman(b, f_no)?;
                    if !(0..=127).contains(&v) {
                        return Err(format!("SBR envelope value {v} invalid"));
                    }
                    k.env_q[i + 1][j] = v;
                }
            }
        }
        k.env_q[0] = k.env_q[k.num_env];
        Ok(())
    }

    /// Noise floor scalefactors (sbr_noise).
    fn read_noise(&mut self, b: &mut BitReader, ch: usize) -> AacResult<()> {
        let balance = self.coupled && ch == 1;
        let delta = if balance { 2 } else { 1 };
        let (t_no, f_no) = if balance {
            (T_NOISE_BAL_30, F_BAL_30)
        } else {
            (T_NOISE_30, F_ENV_30)
        };
        let n_q = self.n_q;
        let k = &mut self.channels[ch];
        for i in 0..k.num_noise {
            if k.df_noise[i] {
                for j in 0..n_q {
                    let v = k.noise_q[i][j] + delta * huffman(b, t_no)?;
                    if !(0..=30).contains(&v) {
                        return Err(format!("SBR noise value {v} invalid"));
                    }
                    k.noise_q[i + 1][j] = v;
                }
            } else {
                k.noise_q[i + 1][0] = delta * b.read(5)? as i32;
                for j in 1..n_q {
                    let v = k.noise_q[i + 1][j - 1] + delta * huffman(b, f_no)?;
                    if !(0..=30).contains(&v) {
                        return Err(format!("SBR noise value {v} invalid"));
                    }
                    k.noise_q[i + 1][j] = v;
                }
            }
        }
        k.noise_q[0] = k.noise_q[k.num_noise];
        Ok(())
    }
}

/// sbr_grid: envelope and noise time borders, frequency resolutions, transient envelope.
fn read_grid(k: &mut Channel, b: &mut BitReader, header_amp_res: u8) -> AacResult<()> {
    const NUM_SLOTS: i32 = 16;
    let old_count = k.num_env;
    k.freq_res[0] = k.freq_res[old_count];
    k.amp_res = header_amp_res;
    k.t_env_prev = k.t_env[old_count];
    let mut last_border = NUM_SLOTS;
    let mut pointer = 0u32;
    let class = b.read(2)? as u8;
    match class {
        FIXFIX => {
            let n = 1usize << b.read(2)?;
            if n > 5 {
                return Err(format!("SBR FIXFIX {n} envelopes"));
            }
            k.num_env = n;
            if n == 1 {
                k.amp_res = 0;
            }
            k.t_env[0] = 0;
            k.t_env[n] = last_border;
            let step = (last_border + (n as i32 >> 1)) / n as i32;
            for i in 0..n - 1 {
                k.t_env[i + 1] = k.t_env[i] + step;
            }
            k.freq_res[1] = b.read(1)? as u8;
            for i in 1..n {
                k.freq_res[i + 1] = k.freq_res[1];
            }
        }
        1 => {
            // FIXVAR
            last_border += b.read(2)? as i32;
            let rel = b.read(2)? as usize;
            let n = rel + 1;
            k.num_env = n;
            k.t_env[0] = 0;
            k.t_env[n] = last_border;
            for i in 0..rel {
                k.t_env[n - 1 - i] = k.t_env[n - i] - 2 * b.read(2)? as i32 - 2;
            }
            pointer = b.read(CEIL_LOG2[n])?;
            for i in 0..n {
                k.freq_res[n - i] = b.read(1)? as u8;
            }
        }
        VARFIX => {
            k.t_env[0] = b.read(2)? as i32;
            let rel = b.read(2)? as usize;
            let n = rel + 1;
            k.num_env = n;
            k.t_env[n] = last_border;
            for i in 0..rel {
                k.t_env[i + 1] = k.t_env[i] + 2 * b.read(2)? as i32 + 2;
            }
            pointer = b.read(CEIL_LOG2[n])?;
            for i in 0..n {
                k.freq_res[i + 1] = b.read(1)? as u8;
            }
        }
        _ => {
            // VARVAR
            k.t_env[0] = b.read(2)? as i32;
            last_border += b.read(2)? as i32;
            let rel_lead = b.read(2)? as usize;
            let rel_trail = b.read(2)? as usize;
            let n = rel_lead + rel_trail + 1;
            if n > 5 {
                return Err(format!("SBR VARVAR {n} envelopes"));
            }
            k.num_env = n;
            k.t_env[n] = last_border;
            for i in 0..rel_lead {
                k.t_env[i + 1] = k.t_env[i] + 2 * b.read(2)? as i32 + 2;
            }
            for i in 0..rel_trail {
                k.t_env[n - 1 - i] = k.t_env[n - i] - 2 * b.read(2)? as i32 - 2;
            }
            pointer = b.read(CEIL_LOG2[n])?;
            for i in 0..n {
                k.freq_res[i + 1] = b.read(1)? as u8;
            }
        }
    }
    k.frame_class = class;
    let n = k.num_env;
    if pointer as usize > n + 1 {
        return Err("SBR bs_pointer out of range".into());
    }
    for i in 1..=n {
        if k.t_env[i - 1] >= k.t_env[i] {
            return Err("SBR time borders not increasing".into());
        }
    }
    k.num_noise = if n > 1 { 2 } else { 1 };
    k.t_q[0] = k.t_env[0];
    k.t_q[k.num_noise] = k.t_env[n];
    if k.num_noise > 1 {
        let p = pointer as usize;
        let idx = if class == FIXFIX {
            n >> 1
        } else if class & 1 == 1 {
            n - p.saturating_sub(1).max(1)
        } else if p == 0 {
            1
        } else if p == 1 {
            n - 1
        } else {
            p - 1
        };
        k.t_q[1] = k.t_env[idx];
    }
    k.e_a[0] = if k.e_a[1] != old_count as i32 { -1 } else { 0 };
    k.e_a[1] = -1;
    if class & 1 == 1 && pointer > 0 {
        k.e_a[1] = n as i32 + 1 - pointer as i32;
    } else if class == VARFIX && pointer > 1 {
        k.e_a[1] = pointer as i32 - 1;
    }
    Ok(())
}

/// Coupled CPE: the second channel uses the grid of the first (previous frame values are kept).
fn copy_grid(h: &mut Channel, k: &Channel) {
    h.freq_res[0] = h.freq_res[h.num_env];
    h.t_env_prev = h.t_env[h.num_env];
    h.e_a[0] = if h.e_a[1] != h.num_env as i32 { -1 } else { 0 };
    h.freq_res[1..].copy_from_slice(&k.freq_res[1..]);
    h.t_env = k.t_env;
    h.t_q = k.t_q;
    h.num_env = k.num_env;
    h.amp_res = k.amp_res;
    h.num_noise = k.num_noise;
    h.frame_class = k.frame_class;
    h.e_a[1] = k.e_a[1];
}

fn read_dtdf(k: &mut Channel, b: &mut BitReader) -> AacResult<()> {
    for i in 0..k.num_env {
        k.df_env[i] = b.bit()?;
    }
    for i in 0..k.num_noise {
        k.df_noise[i] = b.bit()?;
    }
    Ok(())
}

fn read_invf(k: &mut Channel, b: &mut BitReader, n_q: usize) -> AacResult<()> {
    k.invf[1] = k.invf[0];
    for slot in k.invf[0].iter_mut().take(n_q) {
        *slot = b.read(2)? as u8;
    }
    Ok(())
}

fn read_harmonic(k: &mut Channel, b: &mut BitReader, n_high: usize) -> AacResult<()> {
    k.has_harmonic = b.bit()?;
    if k.has_harmonic {
        for slot in k.harmonic.iter_mut().take(n_high) {
            *slot = b.read(1)? as u8;
        }
    }
    Ok(())
}
