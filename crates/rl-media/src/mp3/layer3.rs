//! MPEG-1 Layer III spectral decoding (ISO/IEC 11172-3 §2.4.1.7, §2.4.2.7, §2.4.3.4): side
//! information, scalefactors (with scfsi reuse), Huffman decoding of the big-value and count1
//! regions, requantization, joint stereo (M/S and intensity) and the short-block reorder.

use std::sync::OnceLock;

use super::header::{Header, Mode};
use super::tables as t;
use crate::aac_decoder::bit::BitReader;
use crate::aac_decoder::huffman::Codebook;

/// Spectral lines per granule and channel.
pub const LINES: usize = 576;

/// Bit lengths (slen1, slen2) by `scalefac_compress`.
const SLEN: [(u32, u32); 16] = [
    (0, 0),
    (0, 1),
    (0, 2),
    (0, 3),
    (3, 0),
    (1, 1),
    (1, 2),
    (1, 3),
    (2, 1),
    (2, 2),
    (2, 3),
    (3, 1),
    (3, 2),
    (3, 3),
    (4, 2),
    (4, 3),
];

/// Pre-emphasis added to the long-block scalefactors when `preflag` is set (Table B.6).
const PRETAB: [u8; 22] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0,
];

#[derive(Debug, Clone, Copy, Default)]
pub struct GranuleChannel {
    pub part2_3_length: usize,
    pub big_values: usize,
    pub global_gain: i32,
    pub scalefac_compress: usize,
    pub window_switching: bool,
    pub block_type: u8,
    pub mixed: bool,
    pub table_select: [usize; 3],
    pub subblock_gain: [i32; 3],
    pub region0_count: usize,
    pub region1_count: usize,
    pub preflag: bool,
    pub scalefac_scale: bool,
    pub count1_table_b: bool,
}

impl GranuleChannel {
    /// Short blocks (all or, if mixed, above the two lowest subbands).
    pub fn short(&self) -> bool {
        self.window_switching && self.block_type == 2
    }
}

#[derive(Debug, Clone, Default)]
pub struct SideInfo {
    pub main_data_begin: usize,
    pub scfsi: [[bool; 4]; 2],
    pub granules: [[GranuleChannel; 2]; 2],
}

pub fn read_side_info(b: &[u8], channels: usize) -> Result<SideInfo, String> {
    let mut r = BitReader::new(b);
    let mut s = SideInfo {
        main_data_begin: r.read(9)? as usize,
        ..Default::default()
    };
    r.skip(if channels == 1 { 5 } else { 3 })?;
    for row in s.scfsi.iter_mut().take(channels) {
        for cell in row.iter_mut() {
            *cell = r.bit()?;
        }
    }
    for granule in s.granules.iter_mut() {
        for g in granule.iter_mut().take(channels) {
            g.part2_3_length = r.read(12)? as usize;
            g.big_values = r.read(9)? as usize;
            if g.big_values > LINES / 2 {
                return Err("MP3: big_values > 288".into());
            }
            g.global_gain = r.read(8)? as i32;
            g.scalefac_compress = r.read(4)? as usize;
            g.window_switching = r.bit()?;
            if g.window_switching {
                g.block_type = r.read(2)? as u8;
                if g.block_type == 0 {
                    return Err("MP3: window switching with block type 0".into());
                }
                g.mixed = r.bit()?;
                for slot in g.table_select.iter_mut().take(2) {
                    *slot = r.read(5)? as usize;
                }
                for slot in g.subblock_gain.iter_mut() {
                    *slot = r.read(3)? as i32;
                }
                g.region0_count = if g.block_type == 2 && !g.mixed { 8 } else { 7 };
                g.region1_count = 36;
            } else {
                for slot in g.table_select.iter_mut() {
                    *slot = r.read(5)? as usize;
                }
                g.region0_count = r.read(4)? as usize;
                g.region1_count = r.read(3)? as usize;
            }
            g.preflag = r.bit()?;
            g.scalefac_scale = r.bit()?;
            g.count1_table_b = r.bit()?;
        }
    }
    Ok(s)
}

/// Scalefactors of one granule and channel.
#[derive(Debug, Clone, Copy, Default)]
pub struct Scalefactors {
    /// Long bands 0..21 (band 21 has none).
    pub long: [u8; 22],
    /// Short bands 0..12 × 3 windows (band 12 has none).
    pub short: [[u8; 3]; 13],
}

/// Reads the scalefactors (part 2). `previous`: granule 0's, reused where `scfsi` says so.
pub fn read_scalefactors(
    r: &mut BitReader,
    g: &GranuleChannel,
    scfsi: &[bool; 4],
    granule: usize,
    previous: &Scalefactors,
) -> Result<Scalefactors, String> {
    let (slen1, slen2) = SLEN[g.scalefac_compress];
    let mut s = Scalefactors::default();
    if g.short() {
        let first_short = if g.mixed {
            for slot in s.long.iter_mut().take(8) {
                *slot = r.read(slen1)? as u8;
            }
            3
        } else {
            0
        };
        for (sfb, window) in s
            .short
            .iter_mut()
            .enumerate()
            .skip(first_short)
            .take(12 - first_short)
        {
            let n = if sfb < 6 { slen1 } else { slen2 };
            for slot in window.iter_mut() {
                *slot = r.read(n)? as u8;
            }
        }
    } else {
        const GROUPS: [(usize, usize); 4] = [(0, 6), (6, 11), (11, 16), (16, 21)];
        for (i, &(from, to)) in GROUPS.iter().enumerate() {
            let n = if i < 2 { slen1 } else { slen2 };
            for sfb in from..to {
                s.long[sfb] = if granule == 1 && scfsi[i] {
                    previous.long[sfb]
                } else {
                    r.read(n)? as u8
                };
            }
        }
    }
    Ok(s)
}

/// `|x|^(4/3)` for every value a Huffman pair can give (15 + 2^13 − 1).
fn pow43() -> &'static [f32] {
    static P: OnceLock<Vec<f32>> = OnceLock::new();
    P.get_or_init(|| {
        (0..8207)
            .map(|i| (i as f64).powf(4.0 / 3.0) as f32)
            .collect()
    })
}

struct BigTable {
    book: Codebook,
    /// Values per dimension (`x = symbol / wrap`, `y = symbol % wrap`).
    wrap: u16,
}

fn big_tables() -> &'static [Option<BigTable>; 17] {
    static T: OnceLock<[Option<BigTable>; 17]> = OnceLock::new();
    T.get_or_init(|| {
        let make = |bits: &[u8], codes: &[u32]| {
            let wrap = (bits.len() as f64).sqrt().round() as u16;
            Some(BigTable {
                book: Codebook::new(bits, codes),
                wrap,
            })
        };
        [
            None,
            make(&t::BITS_1, &t::CODES_1),
            make(&t::BITS_2, &t::CODES_2),
            make(&t::BITS_3, &t::CODES_3),
            None,
            make(&t::BITS_5, &t::CODES_5),
            make(&t::BITS_6, &t::CODES_6),
            make(&t::BITS_7, &t::CODES_7),
            make(&t::BITS_8, &t::CODES_8),
            make(&t::BITS_9, &t::CODES_9),
            make(&t::BITS_10, &t::CODES_10),
            make(&t::BITS_11, &t::CODES_11),
            make(&t::BITS_12, &t::CODES_12),
            make(&t::BITS_13, &t::CODES_13),
            None,
            make(&t::BITS_15, &t::CODES_15),
            // 16: tables 16..23 (and, by `big_table`, 24..31 use the next one).
            make(&t::BITS_16, &t::CODES_16),
        ]
    })
}

fn table_24() -> &'static BigTable {
    static T: OnceLock<BigTable> = OnceLock::new();
    T.get_or_init(|| BigTable {
        book: Codebook::new(&t::BITS_24, &t::CODES_24),
        wrap: 16,
    })
}

fn quad_tables() -> &'static [Codebook; 2] {
    static Q: OnceLock<[Codebook; 2]> = OnceLock::new();
    Q.get_or_init(|| {
        [
            Codebook::new(&t::QUADS_BITS_A, &t::QUADS_CODES_A),
            Codebook::new(&t::QUADS_BITS_B, &t::QUADS_CODES_B),
        ]
    })
}

fn big_table(n: usize) -> Result<Option<&'static BigTable>, String> {
    match n {
        0 => Ok(None),
        4 | 14 => Err(format!("MP3: Huffman table {n} is not used")),
        1..=16 => Ok(big_tables()[n].as_ref()),
        17..=23 => Ok(big_tables()[16].as_ref()),
        24..=31 => Ok(Some(table_24())),
        _ => Err("MP3: bad Huffman table".into()),
    }
}

fn sign(r: &mut BitReader, v: i32) -> Result<i32, String> {
    Ok(if v != 0 && r.bit()? { -v } else { v })
}

/// Huffman decoding of part 3 into `out` (quantized values). `end`: the bit position where
/// part 3 ends. Returns the number of lines that may be non-zero.
pub fn read_spectrum(
    r: &mut BitReader,
    g: &GranuleChannel,
    rate_index: usize,
    end: usize,
    out: &mut [i32; LINES],
) -> Result<usize, String> {
    out.fill(0);
    let big = (g.big_values * 2).min(LINES);
    let long = &t::SFB_LONG_BANDS[rate_index];
    let (region1, region2) = if g.window_switching {
        (36, LINES)
    } else {
        let a = (g.region0_count + 1).min(22);
        let b = (g.region0_count + g.region1_count + 2).min(22);
        (long[a], long[b])
    };
    let mut i = 0;
    for (region, limit) in [region1, region2, LINES].into_iter().enumerate() {
        let limit = limit.min(big);
        let n = g.table_select[region];
        let table = big_table(n)?;
        let linbits = t::LINBITS[n];
        while i < limit {
            let Some(tb) = table else {
                i += 2;
                continue;
            };
            let s = tb.book.decode(r)?;
            let (mut x, mut y) = (i32::from(s / tb.wrap), i32::from(s % tb.wrap));
            if linbits > 0 && x == 15 {
                x += r.read(linbits)? as i32;
            }
            x = sign(r, x)?;
            if linbits > 0 && y == 15 {
                y += r.read(linbits)? as i32;
            }
            y = sign(r, y)?;
            out[i] = x;
            out[i + 1] = y;
            i += 2;
        }
    }
    i = i.max(big);
    // count1: quadruples of -1/0/1 until part 3 ends. The reader stops at `end`: a quadruple
    // that would run past it is not part of the data.
    let quads = &quad_tables()[usize::from(g.count1_table_b)];
    'quads: while i + 4 <= LINES && r.pos() < end {
        let Ok(s) = quads.decode(r) else {
            break;
        };
        let mut q = [
            i32::from((s >> 3) & 1),
            i32::from((s >> 2) & 1),
            i32::from((s >> 1) & 1),
            i32::from(s & 1),
        ];
        for v in &mut q {
            match sign(r, *v) {
                Ok(x) => *v = x,
                Err(_) => break 'quads,
            }
        }
        out[i..i + 4].copy_from_slice(&q);
        i += 4;
    }
    Ok(i)
}

/// Requantizes `q` into `xr` (§2.4.3.4.7).
pub fn requantize(
    q: &[i32; LINES],
    nonzero: usize,
    g: &GranuleChannel,
    sf: &Scalefactors,
    rate_index: usize,
    xr: &mut [f32; LINES],
) {
    xr.fill(0.0);
    let p = pow43();
    let shift = if g.scalefac_scale { 1.0 } else { 0.5 };
    let base = g.global_gain - 210;
    let value = |v: i32, exponent: f32| -> f32 {
        let m = p[(v.unsigned_abs() as usize).min(p.len() - 1)] * exponent.exp2();
        if v < 0 { -m } else { m }
    };
    let long = &t::SFB_LONG_BANDS[rate_index];
    let short = &t::SFB_SHORT_BANDS[rate_index];
    // Long bands: all of them, or the first 8 of a mixed block (lines 0..36).
    let long_bands = if !g.short() {
        22
    } else if g.mixed {
        8
    } else {
        0
    };
    for sfb in 0..long_bands {
        let pre = if g.preflag { PRETAB[sfb] } else { 0 };
        let e = 0.25 * base as f32 - shift * f32::from(sf.long[sfb] + pre);
        for k in long[sfb]..long[sfb + 1].min(nonzero) {
            xr[k] = value(q[k], e);
        }
    }
    if g.short() {
        let first = if g.mixed { 3 } else { 0 };
        for band in first..13 {
            for w in 0..3 {
                let e = 0.25 * (base - 8 * g.subblock_gain[w]) as f32
                    - shift * f32::from(sf.short[band][w]);
                let (from, to) = (short[band * 3 + w], short[band * 3 + w + 1]);
                for k in from..to.min(nonzero) {
                    xr[k] = value(q[k], e);
                }
            }
        }
    }
}

/// Joint stereo processing (§2.4.3.4.9) on a granule's two channels (`g`: the right channel's
/// side info; intensity stereo starts above its last non-zero band).
pub fn stereo(
    header: &Header,
    g: &GranuleChannel,
    sf_right: &Scalefactors,
    xr: &mut [[f32; LINES]; 2],
) {
    if header.mode != Mode::JointStereo {
        return;
    }
    let ms = header.mode_extension & 2 != 0;
    let intensity = header.mode_extension & 1 != 0;
    let mut is_line = [false; LINES];
    if intensity {
        let long = &t::SFB_LONG_BANDS[header.rate_index];
        let short = &t::SFB_SHORT_BANDS[header.rate_index];
        let mut apply = |from: usize, to: usize, pos: u8, xr: &mut [[f32; LINES]; 2]| {
            if pos >= 7 {
                return;
            }
            let a = f32::from(pos) * std::f32::consts::PI / 12.0;
            let (s, c) = a.sin_cos();
            let (kl, kr) = (s / (s + c), c / (s + c));
            for k in from..to {
                let v = xr[0][k];
                xr[0][k] = v * kl;
                xr[1][k] = v * kr;
                is_line[k] = true;
            }
        };
        if g.short() {
            // Per window: above the last non-zero line of the right channel in that window.
            let first = if g.mixed { 3 } else { 0 };
            for w in 0..3 {
                let mut start_band = 13;
                for band in (first..13).rev() {
                    let (from, to) = (short[band * 3 + w], short[band * 3 + w + 1]);
                    if xr[1][from..to].iter().any(|&v| v != 0.0) {
                        break;
                    }
                    start_band = band;
                }
                for band in start_band..13 {
                    let pos = sf_right.short[band.min(11)][w];
                    apply(short[band * 3 + w], short[band * 3 + w + 1], pos, xr);
                }
            }
        } else {
            // Bands above the last one with a non-zero right value.
            let mut start = 22;
            while start > 0
                && xr[1][long[start - 1]..long[start]]
                    .iter()
                    .all(|&v| v == 0.0)
            {
                start -= 1;
            }
            for sfb in start..22 {
                let pos = sf_right.long[sfb.min(20)];
                apply(long[sfb], long[sfb + 1], pos, xr);
            }
        }
    }
    if ms {
        let k = std::f32::consts::FRAC_1_SQRT_2;
        for i in 0..LINES {
            if is_line[i] {
                continue;
            }
            let (m, s) = (xr[0][i], xr[1][i]);
            xr[0][i] = (m + s) * k;
            xr[1][i] = (m - s) * k;
        }
    }
}

/// Short blocks: band-major/window-major order → windows interleaved per frequency, so each
/// subband's 18 values are 6 frequencies × 3 windows (§2.4.3.4.10.1).
pub fn reorder(g: &GranuleChannel, rate_index: usize, xr: &mut [f32; LINES]) {
    if !g.short() {
        return;
    }
    let short = &t::SFB_SHORT_BANDS[rate_index];
    let first = if g.mixed { 3 } else { 0 };
    let mut tmp = [0f32; LINES];
    for band in first..13 {
        let start = short[band * 3];
        let width = short[band * 3 + 1] - start;
        for w in 0..3 {
            for f in 0..width {
                tmp[start + 3 * f + w] = xr[start + w * width + f];
            }
        }
    }
    let from = short[first * 3];
    xr[from..].copy_from_slice(&tmp[from..]);
}

/// Alias reduction between subbands (§2.4.3.4.10.2); not for short blocks (only between
/// subbands 0 and 1 of a mixed block).
pub fn antialias(g: &GranuleChannel, xr: &mut [f32; LINES]) {
    const C: [f32; 8] = [
        -0.6, -0.535, -0.33, -0.185, -0.095, -0.041, -0.0142, -0.0037,
    ];
    let bands = if !g.short() {
        32
    } else if g.mixed {
        2
    } else {
        return;
    };
    for sb in 1..bands {
        for (i, &c) in C.iter().enumerate() {
            let n = (1.0 + c * c).sqrt();
            let (cs, ca) = (1.0 / n, c / n);
            let (a, b) = (xr[18 * sb - 1 - i], xr[18 * sb + i]);
            xr[18 * sb - 1 - i] = a * cs - b * ca;
            xr[18 * sb + i] = b * cs + a * ca;
        }
    }
}
