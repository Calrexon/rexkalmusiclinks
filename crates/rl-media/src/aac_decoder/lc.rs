//! AAC-LC frame decoder (ISO/IEC 14496-3 §4.4.2, §4.5.2, §4.6): raw_data_block → SCE/CPE →
//! individual_channel_stream (ics_info, section, scalefactor, pulse, TNS, spectral) → inverse
//! quantization → PNS, M/S, intensity → TNS → IMDCT + window + overlap-add.
//! The SBR payloads inside FIL are collected as raw bits (handed to the SBR decoder).

// The DSP loops access several arrays with the same index; the iterator form hurts readability.
#![allow(clippy::needless_range_loop)]

use super::bit::{AacResult, BitReader, signed};
use super::huffman;
use super::imdct::{Imdct, Windows};
use super::tables::SWB_TABLES;

const ONLY_LONG: u8 = 0;
const LONG_START: u8 = 1;
const EIGHT_SHORT: u8 = 2;
const LONG_STOP: u8 = 3;

const ZERO_HCB: u8 = 0;
const ESC_HCB: u8 = 11;
const NOISE_HCB: u8 = 13;
const INTENSITY_HCB2: u8 = 14;
const INTENSITY_HCB: u8 = 15;

/// TNS max bands (LC), by sample rate index: (long, short).
const TNS_MAX_BANDS: [(usize, usize); 13] = [
    (31, 9),
    (31, 9),
    (34, 10),
    (40, 14),
    (42, 14),
    (51, 14),
    (46, 14),
    (46, 14),
    (42, 14),
    (42, 14),
    (42, 14),
    (39, 14),
    (39, 14),
];

#[derive(Clone, Default)]
struct IcsInfo {
    sequence: u8,
    shape: u8,
    max_sfb: usize,
    /// Lengths of the window groups ([1] for a long window).
    groups: Vec<usize>,
}

impl IcsInfo {
    fn is_short(&self) -> bool {
        self.sequence == EIGHT_SHORT
    }
}

#[derive(Clone, Default)]
struct TnsFilter {
    length: usize,
    direction: bool,
    coef: Vec<f32>,
}

/// The decoded data of one channel in one frame.
#[derive(Clone)]
struct ChannelData {
    info: IcsInfo,
    /// [group][sfb] → codebook.
    codebook: Vec<Vec<u8>>,
    /// [group][sfb] → scalefactor / intensity position / noise energy.
    scale: Vec<Vec<i32>>,
    /// [window] → filters.
    tns: Option<Vec<Vec<TnsFilter>>>,
    /// 1024 coefficients (window × 128 for short windows).
    spectrum: Vec<f32>,
}

/// The state of a channel between frames.
struct ChannelState {
    prev_shape: u8,
    overlap: Vec<f32>,
}

/// The SBR payload in a FIL element (the bits after the extension type).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbrPayload {
    /// 0xD (without CRC) or 0xE (with CRC).
    pub kind: u8,
    pub data: Vec<u8>,
    pub bits: usize,
    /// Whether the element before the payload was a CPE (two-channel SBR data).
    pub paired: bool,
}

pub struct LcDecoder {
    rate_index: usize,
    channels: usize,
    swb_long: &'static [u16],
    swb_short: &'static [u16],
    state: Vec<ChannelState>,
    windows: Windows,
    imdct_long: Imdct,
    imdct_short: Imdct,
    random: u32,
    /// Output of the last frame: 1024 samples per channel (scale ±1).
    pub output: Vec<Vec<f32>>,
    /// SBR payloads of the last frame.
    pub sbr: Vec<SbrPayload>,
    /// Diagnostics: per channel (window sequence, TNS, PNS, intensity, M/S, pulse).
    pub diag: Vec<[u8; 6]>,
    /// In common noise (PNS) bands with M/S both channels use the same random vector (spec
    /// §4.6.13.3; default). `false`: like ffmpeg, each channel uses its own noise — only for a
    /// sample-by-sample comparison with the ffmpeg reference.
    pub correlated_noise: bool,
}

impl LcDecoder {
    pub fn new(sample_rate: u32, rate_index: usize, channels: usize) -> AacResult<Self> {
        if !(1..=2).contains(&channels) {
            return Err(format!("{channels} channels are not supported"));
        }
        let (_, long, short) = SWB_TABLES
            .iter()
            .find(|(min, _, _)| sample_rate >= *min)
            .copied()
            .unwrap_or(SWB_TABLES[SWB_TABLES.len() - 1]);
        Ok(LcDecoder {
            rate_index: rate_index.min(12),
            channels,
            swb_long: long,
            swb_short: short,
            state: (0..channels)
                .map(|_| ChannelState {
                    prev_shape: 0,
                    overlap: vec![0.0; 1024],
                })
                .collect(),
            windows: Windows::new(),
            imdct_long: Imdct::new(2048),
            imdct_short: Imdct::new(256),
            random: 0x1F2E_3D4C,
            output: vec![vec![0.0; 1024]; channels],
            sbr: Vec::new(),
            diag: vec![[0; 6]; channels],
            correlated_noise: true,
        })
    }

    pub fn reset(&mut self) {
        for d in &mut self.state {
            d.prev_shape = 0;
            d.overlap.fill(0.0);
        }
    }

    fn random(&mut self) -> f32 {
        self.random = self
            .random
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        self.random as i32 as f32
    }

    /// Decodes an AAC frame (raw_data_block); the result is in `output` and `sbr`.
    pub fn decode(&mut self, frame: &[u8]) -> AacResult<()> {
        let mut b = BitReader::new(frame);
        self.sbr.clear();
        for t in &mut self.diag {
            t[4] = 0;
            t[5] = 0;
        }
        let mut channel = 0usize;
        let mut last_paired = false;
        let mut decoded: Vec<Option<ChannelData>> = vec![None; self.channels];
        while b.remaining() >= 3 {
            let id = b.read(3)?;
            match id {
                0 | 3 => {
                    // SCE / LFE
                    b.read(4)?;
                    let v = self.ics(&mut b, None)?;
                    if channel < self.channels {
                        decoded[channel] = Some(v);
                    }
                    channel += 1;
                    last_paired = false;
                }
                1 => {
                    // CPE
                    b.read(4)?;
                    let common = b.bit()?;
                    let mut ms: Option<Vec<Vec<bool>>> = None;
                    let mut info = None;
                    if common {
                        let i = self.ics_info(&mut b)?;
                        let ms_present = b.read(2)?;
                        let gn = i.groups.len();
                        ms = match ms_present {
                            0 => None,
                            1 => {
                                let mut m = vec![vec![false; i.max_sfb]; gn];
                                for g in &mut m {
                                    for x in g.iter_mut() {
                                        *x = b.bit()?;
                                    }
                                }
                                Some(m)
                            }
                            2 => Some(vec![vec![true; i.max_sfb]; gn]),
                            _ => return Err("ms_mask_present 3".into()),
                        };
                        info = Some(i);
                    }
                    let mut l = self.ics(&mut b, info.clone())?;
                    let mut r = self.ics(&mut b, info)?;
                    // M/S and intensity are only defined with a common window.
                    self.diag[0][4] = ms.is_some() as u8;
                    if common {
                        self.stereo(&mut l, &mut r, ms.as_deref())?;
                    }
                    if channel + 1 < self.channels {
                        decoded[channel] = Some(l);
                        decoded[channel + 1] = Some(r);
                    } else if channel < self.channels {
                        decoded[channel] = Some(l);
                    }
                    channel += 2;
                    last_paired = true;
                }
                4 => {
                    // DSE
                    b.read(4)?;
                    let align = b.bit()?;
                    let mut n = b.read(8)? as usize;
                    if n == 255 {
                        n += b.read(8)? as usize;
                    }
                    if align {
                        b.align();
                    }
                    b.skip(n * 8)?;
                }
                6 => {
                    // FIL
                    let mut n = b.read(4)? as usize;
                    if n == 15 {
                        n += b.read(8)? as usize - 1;
                    }
                    if n > 0 {
                        let kind = b.read(4)? as u8;
                        let rest = n * 8 - 4;
                        if kind == 0xD || kind == 0xE {
                            let data = b.copy_bits(rest)?;
                            self.sbr.push(SbrPayload {
                                kind,
                                data,
                                bits: rest,
                                paired: last_paired,
                            });
                        } else {
                            b.skip(rest)?;
                        }
                    }
                }
                7 => break,
                2 => return Err("CCE is not supported".into()),
                _ => return Err("PCE is not supported".into()),
            }
        }
        for (k, v) in decoded.into_iter().enumerate() {
            if let Some(v) = &v {
                let has =
                    |c: &[u8]| v.codebook.iter().any(|g| g.iter().any(|x| c.contains(x))) as u8;
                self.diag[k] = [
                    v.info.sequence,
                    v.tns.is_some() as u8,
                    has(&[NOISE_HCB]),
                    has(&[INTENSITY_HCB, INTENSITY_HCB2]),
                    self.diag[k][4],
                    self.diag[k][5],
                ];
            }
            match v {
                Some(mut v) => {
                    self.apply_tns(&mut v);
                    self.synthesis(k, &v);
                }
                None => self.output[k].fill(0.0),
            }
        }
        Ok(())
    }

    fn ics_info(&self, b: &mut BitReader) -> AacResult<IcsInfo> {
        b.bit()?; // reserved
        let sequence = b.read(2)? as u8;
        let shape = b.read(1)? as u8;
        if sequence == EIGHT_SHORT {
            let max_sfb = b.read(4)? as usize;
            let grouping = b.read(7)?;
            let mut groups = vec![1usize];
            for i in (0..7).rev() {
                if (grouping >> i) & 1 == 1 {
                    *groups.last_mut().unwrap() += 1;
                } else {
                    groups.push(1);
                }
            }
            if max_sfb > self.swb_short.len() - 1 {
                return Err("max_sfb (short) too large".into());
            }
            Ok(IcsInfo {
                sequence,
                shape,
                max_sfb,
                groups,
            })
        } else {
            let max_sfb = b.read(6)? as usize;
            if b.bit()? {
                return Err("predictor data (Main/LTP) is not supported".into());
            }
            if max_sfb > self.swb_long.len() - 1 {
                return Err("max_sfb (long) too large".into());
            }
            Ok(IcsInfo {
                sequence,
                shape,
                max_sfb,
                groups: vec![1],
            })
        }
    }

    fn swb(&self, i: &IcsInfo) -> &'static [u16] {
        if i.is_short() {
            self.swb_short
        } else {
            self.swb_long
        }
    }

    fn ics(&mut self, b: &mut BitReader, common: Option<IcsInfo>) -> AacResult<ChannelData> {
        let global = b.read(8)? as i32;
        let info = match common {
            Some(i) => i,
            None => self.ics_info(b)?,
        };
        let swb = self.swb(&info);
        let gn = info.groups.len();
        let short = info.is_short();

        // section_data
        let (bits, escape) = if short { (3, 7) } else { (5, 31) };
        let mut codebook = vec![vec![ZERO_HCB; info.max_sfb]; gn];
        for g in codebook.iter_mut() {
            let mut k = 0;
            while k < info.max_sfb {
                let cb = b.read(4)? as u8;
                if cb == 12 {
                    return Err("reserved codebook 12".into());
                }
                let mut length = 0usize;
                loop {
                    let a = b.read(bits)? as usize;
                    length += a;
                    if a != escape {
                        break;
                    }
                }
                if k + length > info.max_sfb {
                    return Err("section limit exceeded".into());
                }
                for x in g.iter_mut().skip(k).take(length) {
                    *x = cb;
                }
                k += length;
            }
        }

        // scale_factor_data
        let mut scale = vec![vec![0i32; info.max_sfb]; gn];
        let mut sf = global;
        let mut intensity = 0i32;
        let mut noise = global - 90;
        let mut first_noise = true;
        let hk = huffman::scalefactor();
        for g in 0..gn {
            for s in 0..info.max_sfb {
                match codebook[g][s] {
                    ZERO_HCB => {}
                    INTENSITY_HCB | INTENSITY_HCB2 => {
                        intensity += hk.decode(b)? as i32 - 60;
                        scale[g][s] = intensity;
                    }
                    NOISE_HCB => {
                        if first_noise {
                            first_noise = false;
                            noise += b.read(9)? as i32 - 256;
                        } else {
                            noise += hk.decode(b)? as i32 - 60;
                        }
                        scale[g][s] = noise;
                    }
                    _ => {
                        sf += hk.decode(b)? as i32 - 60;
                        scale[g][s] = sf;
                    }
                }
            }
        }

        // pulse_data
        let mut pulse: Option<(usize, Vec<(usize, i32)>)> = None;
        if b.bit()? {
            if short {
                return Err("pulse data in a short window".into());
            }
            let n = b.read(2)? as usize + 1;
            let start = b.read(6)? as usize;
            let mut l = Vec::with_capacity(n);
            for _ in 0..n {
                let ofs = b.read(5)? as usize;
                let amp = b.read(4)? as i32;
                l.push((ofs, amp));
            }
            pulse = Some((start, l));
            if let Some(t) = self.diag.first_mut() {
                t[5] = 1;
            }
        }

        // tns_data
        let mut tns = None;
        if b.bit()? {
            let windows = if short { 8 } else { 1 };
            let (n_bit, l_bit, o_bit) = if short { (1, 4, 3) } else { (2, 6, 5) };
            let mut t = Vec::with_capacity(windows);
            for _ in 0..windows {
                let n = b.read(n_bit)? as usize;
                let mut filters = Vec::new();
                if n > 0 {
                    let resolution = b.read(1)?;
                    for _ in 0..n {
                        let length = b.read(l_bit)? as usize;
                        let order = b.read(o_bit)? as usize;
                        let mut f = TnsFilter {
                            length,
                            ..Default::default()
                        };
                        if order > 0 {
                            f.direction = b.bit()?;
                            let compress = b.read(1)?;
                            let res = resolution + 3;
                            let kb = res - compress;
                            let p = std::f32::consts::FRAC_PI_2;
                            let iq = ((1 << (res - 1)) as f32 - 0.5) / p;
                            let iqm = ((1 << (res - 1)) as f32 + 0.5) / p;
                            for _ in 0..order {
                                let c = signed(b.read(kb)?, kb) as f32;
                                f.coef.push((c / if c >= 0.0 { iq } else { iqm }).sin());
                            }
                        }
                        filters.push(f);
                    }
                }
                t.push(filters);
            }
            tns = Some(t);
        }

        if b.bit()? {
            return Err("gain control (SSR) is not supported".into());
        }

        // spectral_data
        let mut spectrum = vec![0f32; 1024];
        let mut window_no = 0usize;
        for (g, &glen) in info.groups.iter().enumerate() {
            for s in 0..info.max_sfb {
                let cb = codebook[g][s];
                let (a, z) = (swb[s] as usize, swb[s + 1] as usize);
                for w in 0..glen {
                    let base = (window_no + w) * 128;
                    let base = if short { base } else { 0 };
                    if cb == ZERO_HCB || cb >= NOISE_HCB {
                        continue;
                    }
                    let book = huffman::spectral(cb as usize);
                    let mut k = a;
                    while k < z {
                        let idx = book.decode(b)? as i32;
                        let mut v = [0i32; 4];
                        let dim = if cb <= 4 { 4 } else { 2 };
                        let unsigned = matches!(cb, 3 | 4 | 7 | 8 | 9 | 10 | 11);
                        if cb <= 4 {
                            v[0] = idx / 27;
                            v[1] = (idx / 9) % 3;
                            v[2] = (idx / 3) % 3;
                            v[3] = idx % 3;
                            if !unsigned {
                                for x in &mut v {
                                    *x -= 1;
                                }
                            }
                        } else {
                            let m = match cb {
                                5 | 6 => 9,
                                7 | 8 => 8,
                                9 | 10 => 13,
                                _ => 17,
                            };
                            v[0] = idx / m;
                            v[1] = idx % m;
                            if !unsigned {
                                v[0] -= 4;
                                v[1] -= 4;
                            }
                        }
                        if unsigned {
                            for x in v.iter_mut().take(dim) {
                                if *x != 0 && b.bit()? {
                                    *x = -*x;
                                }
                            }
                        }
                        if cb == ESC_HCB {
                            for x in v.iter_mut().take(2) {
                                if x.abs() == 16 {
                                    let mut n = 4u32;
                                    while b.bit()? {
                                        n += 1;
                                        if n > 12 {
                                            return Err("escape too long".into());
                                        }
                                    }
                                    let e = (1i32 << n) + b.read(n)? as i32;
                                    *x = if *x < 0 { -e } else { e };
                                }
                            }
                        }
                        for (i, &q) in v.iter().take(dim).enumerate() {
                            spectrum[base + k + i] = q as f32;
                        }
                        k += dim;
                    }
                }
            }
            window_no += glen;
        }

        // Pulse (on the quantized values).
        if let Some((start, l)) = pulse {
            let mut k = swb[start.min(swb.len() - 1)] as usize;
            for (ofs, amp) in l {
                k += ofs;
                if k >= 1024 {
                    return Err("pulse position overflowed".into());
                }
                let q = spectrum[k];
                spectrum[k] = if q > 0.0 {
                    q + amp as f32
                } else {
                    q - amp as f32
                };
            }
        }

        // Inverse quantization: sign · |q|^(4/3) · 2^((sf−100)/4).
        let mut window_no = 0usize;
        for (g, &glen) in info.groups.iter().enumerate() {
            for s in 0..info.max_sfb {
                let cb = codebook[g][s];
                if cb == ZERO_HCB || cb >= NOISE_HCB {
                    continue;
                }
                let gain = 2f32.powf(0.25 * (scale[g][s] - 100) as f32);
                let (a, z) = (swb[s] as usize, swb[s + 1] as usize);
                for w in 0..glen {
                    let base = if short { (window_no + w) * 128 } else { 0 };
                    for x in &mut spectrum[base + a..base + z] {
                        let q = *x;
                        *x = q.signum() * q.abs().powf(4.0 / 3.0) * gain;
                    }
                }
            }
            window_no += glen;
        }

        let mut v = ChannelData {
            info,
            codebook,
            scale,
            tns,
            spectrum,
        };
        self.noise(&mut v, None);
        Ok(v)
    }

    /// PNS: fills the noise bands with random values. `copy`: the same random sequence (in noise
    /// bands with M/S the two channels are correlated).
    fn noise(&mut self, v: &mut ChannelData, copy: Option<&ChannelData>) {
        let swb = self.swb(&v.info);
        let mut window_no = 0usize;
        for g in 0..v.info.groups.len() {
            let glen = v.info.groups[g];
            for s in 0..v.info.max_sfb {
                if v.codebook[g][s] != NOISE_HCB {
                    continue;
                }
                let (a, z) = (swb[s] as usize, swb[s + 1] as usize);
                for w in 0..glen {
                    let base = if v.info.is_short() {
                        (window_no + w) * 128
                    } else {
                        0
                    };
                    let r = base + a..base + z;
                    if let Some(k) = copy {
                        v.spectrum[r.clone()].copy_from_slice(&k.spectrum[r.clone()]);
                    } else {
                        for i in r.clone() {
                            v.spectrum[i] = self.random();
                        }
                    }
                    let energy: f32 = v.spectrum[r.clone()].iter().map(|x| x * x).sum();
                    let scale = 2f32.powf(0.25 * v.scale[g][s] as f32) / energy.max(1e-30).sqrt();
                    for x in &mut v.spectrum[r] {
                        *x *= scale;
                    }
                }
            }
            window_no += glen;
        }
    }

    /// M/S and intensity stereo (CPE).
    fn stereo(
        &mut self,
        l: &mut ChannelData,
        r: &mut ChannelData,
        ms: Option<&[Vec<bool>]>,
    ) -> AacResult<()> {
        let swb = self.swb(&l.info);
        let short = l.info.is_short();
        // Noise in both channels + M/S: the right channel gets the same noise as the left (spec
        // §4.6.13.3).
        if let Some(m) = ms {
            let mut redo = false;
            for g in 0..r.codebook.len().min(m.len()) {
                for s in 0..r.info.max_sfb.min(m[g].len()) {
                    if m[g][s] && l.codebook[g][s] == NOISE_HCB && r.codebook[g][s] == NOISE_HCB {
                        redo = true;
                    }
                }
            }
            if redo && self.correlated_noise {
                let copy = l.clone();
                // Use the left one only in the common noise bands.
                let mut temp = r.clone();
                self.noise(&mut temp, Some(&copy));
                let mut window_no = 0;
                for g in 0..r.codebook.len() {
                    let glen = r.info.groups[g];
                    for s in 0..r.info.max_sfb {
                        if m[g][s] && l.codebook[g][s] == NOISE_HCB && r.codebook[g][s] == NOISE_HCB
                        {
                            for w in 0..glen {
                                let base = if short { (window_no + w) * 128 } else { 0 };
                                let rr = base + swb[s] as usize..base + swb[s + 1] as usize;
                                r.spectrum[rr.clone()].copy_from_slice(&temp.spectrum[rr]);
                            }
                        }
                    }
                    window_no += glen;
                }
            }
        }
        let mut window_no = 0;
        for g in 0..l.info.groups.len() {
            let glen = l.info.groups[g];
            for s in 0..l.info.max_sfb {
                let ms_band = ms.is_some_and(|m| m[g][s]);
                let rc = r.codebook[g][s];
                let (a, z) = (swb[s] as usize, swb[s + 1] as usize);
                for w in 0..glen {
                    let base = if short { (window_no + w) * 128 } else { 0 };
                    if rc == INTENSITY_HCB || rc == INTENSITY_HCB2 {
                        let mut sign = if rc == INTENSITY_HCB { 1.0 } else { -1.0 };
                        if ms_band {
                            sign = -sign;
                        }
                        let scale = sign * 0.5f32.powf(0.25 * r.scale[g][s] as f32);
                        for k in base + a..base + z {
                            r.spectrum[k] = l.spectrum[k] * scale;
                        }
                    } else if ms_band && rc != NOISE_HCB && l.codebook[g][s] != NOISE_HCB {
                        for k in base + a..base + z {
                            let (m, s2) = (l.spectrum[k], r.spectrum[k]);
                            l.spectrum[k] = m + s2;
                            r.spectrum[k] = m - s2;
                        }
                    }
                }
            }
            window_no += glen;
        }
        Ok(())
    }

    fn apply_tns(&self, v: &mut ChannelData) {
        let Some(tns) = v.tns.take() else { return };
        let short = v.info.is_short();
        let swb = self.swb(&v.info);
        let swb_count = swb.len() - 1;
        let (max_bands, max_order) = if short {
            (TNS_MAX_BANDS[self.rate_index].1, 7)
        } else {
            (TNS_MAX_BANDS[self.rate_index].0, 12)
        };
        let limit = max_bands.min(v.info.max_sfb);
        for (w, filters) in tns.iter().enumerate() {
            let base = if short { w * 128 } else { 0 };
            let mut bottom = swb_count;
            for f in filters {
                let top = bottom;
                bottom = top.saturating_sub(f.length);
                let order = f.coef.len().min(max_order);
                if order == 0 {
                    continue;
                }
                // PARCOR → LPC.
                let mut lpc = vec![1.0f32; order + 1];
                for m in 1..=order {
                    let prev = lpc.clone();
                    for i in 1..m {
                        lpc[i] = prev[i] + f.coef[m - 1] * prev[m - i];
                    }
                    lpc[m] = f.coef[m - 1];
                }
                let start = swb[bottom.min(limit)] as usize;
                let end = swb[top.min(limit)] as usize;
                if end <= start {
                    continue;
                }
                let x = &mut v.spectrum[base..base + if short { 128 } else { 1024 }];
                let mut state = vec![0f32; order];
                let n = end - start;
                for j in 0..n {
                    let i = if f.direction { end - 1 - j } else { start + j };
                    let mut y = x[i];
                    for k in 0..order {
                        y -= lpc[k + 1] * state[k];
                    }
                    state.rotate_right(1);
                    state[0] = y;
                    x[i] = y;
                }
            }
        }
    }

    /// IMDCT + window + overlap-add.
    fn synthesis(&mut self, k: usize, v: &ChannelData) {
        let d = &mut self.state[k];
        let p = &self.windows;
        let (prev, now) = (d.prev_shape as usize, v.info.shape as usize);
        let mut buffer = vec![0f32; 2048];
        if v.info.is_short() {
            let mut x = vec![0f32; 256];
            for w in 0..8 {
                self.imdct_short
                    .apply(&v.spectrum[w * 128..w * 128 + 128], &mut x);
                let rise = if w == 0 {
                    &p.short[prev]
                } else {
                    &p.short[now]
                };
                let fall = &p.short[now];
                let ofs = 448 + 128 * w;
                for n in 0..128 {
                    buffer[ofs + n] += x[n] * rise[n];
                    buffer[ofs + 128 + n] += x[128 + n] * fall[127 - n];
                }
            }
        } else {
            let mut x = vec![0f32; 2048];
            self.imdct_long.apply(&v.spectrum, &mut x);
            for n in 0..1024 {
                let w = match v.info.sequence {
                    LONG_STOP => {
                        if n < 448 {
                            0.0
                        } else if n < 576 {
                            p.short[prev][n - 448]
                        } else {
                            1.0
                        }
                    }
                    _ => p.long[prev][n],
                };
                buffer[n] = x[n] * w;
            }
            for n in 0..1024 {
                let w = match v.info.sequence {
                    LONG_START => {
                        if n < 448 {
                            1.0
                        } else if n < 576 {
                            p.short[now][127 - (n - 448)]
                        } else {
                            0.0
                        }
                    }
                    _ => p.long[now][1023 - n],
                };
                buffer[1024 + n] = x[1024 + n] * w;
            }
        }
        // Output scale: spec 16-bit integer range → ±1.
        let scale = 1.0 / 32768.0;
        let output = &mut self.output[k];
        for n in 0..1024 {
            output[n] = (buffer[n] + d.overlap[n]) * scale;
        }
        d.overlap.copy_from_slice(&buffer[1024..]);
        d.prev_shape = v.info.shape;
        let _ = ONLY_LONG;
    }
}
