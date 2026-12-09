//! Vorbis I audio decoder, our own code after the Vorbis I specification (Xiph.Org): the three
//! header packets (identification, comment, setup) and audio packets → interleaved `f32`.
//!
//! - Codebooks: Huffman trees from the codeword lengths, VQ lookup types 1 and 2.
//! - Floor 1 (what every encoder of the last twenty years writes); floor 0 is refused by name.
//! - Residue types 0, 1 and 2; channel coupling; IMDCT (the AAC decoder's FFT IMDCT) with the
//!   Vorbis power-sine windows and overlap-add between long and short blocks.
//! - Input is untrusted: every count read from the setup is bounded, every index checked; a
//!   packet that ends early is decoded as the spec says (the rest is silence), never a panic.

use crate::aac_decoder::imdct::Imdct;

/// Bytes one setup header may allocate for its codebooks, all together: codeword lengths, the
/// Huffman trees and VQ tables (with their multiplicands), each charged before it is allocated
/// (a tree's growth included). Real encoders' setups stay far below it.
const SETUP_BUDGET: usize = 24 << 20;

/// Takes `bytes` from what a setup header may still allocate ([`SETUP_BUDGET`]).
fn spend(budget: &mut usize, bytes: u64) -> Result<(), String> {
    *budget = usize::try_from(bytes)
        .ok()
        .and_then(|n| budget.checked_sub(n))
        .ok_or("Vorbis setup header too large")?;
    Ok(())
}

/// The identification header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VorbisInfo {
    pub channels: u8,
    pub rate: u32,
    pub block0: usize,
    pub block1: usize,
}

/// Bit reader, least significant bit first (Vorbis packing). Reading past the end gives
/// `None` (end of packet).
struct Bits<'a> {
    b: &'a [u8],
    p: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.p + n as usize > self.b.len() * 8 {
            self.p = self.b.len() * 8;
            return None;
        }
        let mut v = 0u64;
        for i in 0..n {
            let bit = (self.b[self.p / 8] >> (self.p % 8)) & 1;
            v |= u64::from(bit) << i;
            self.p += 1;
        }
        Some(v as u32)
    }

    fn bit(&mut self) -> Option<bool> {
        self.read(1).map(|b| b == 1)
    }
}

fn ilog(x: u32) -> u32 {
    32 - x.leading_zeros()
}

fn float32_unpack(x: u32) -> f32 {
    let mantissa = (x & 0x1F_FFFF) as f64;
    let exponent = ((x & 0x7FE0_0000) >> 21) as i32;
    let v = mantissa * 2f64.powi(exponent - 788);
    (if x & 0x8000_0000 != 0 { -v } else { v }) as f32
}

/// Largest `r` with `r^dims <= entries`.
fn lookup1_values(entries: u32, dims: u32) -> u32 {
    let mut r = (entries as f64).powf(1.0 / dims as f64).floor() as u32;
    while (u64::from(r + 1))
        .checked_pow(dims)
        .is_some_and(|p| p <= u64::from(entries))
    {
        r += 1;
    }
    while r > 0
        && u64::from(r)
            .checked_pow(dims)
            .is_none_or(|p| p > u64::from(entries))
    {
        r -= 1;
    }
    r
}

struct Codebook {
    dims: usize,
    /// Huffman tree: node → [child for 0, child for 1]; a child ≥ 0 is a node, < 0 is
    /// `-(entry + 1)`; `i32::MIN` is an unused branch.
    tree: Vec<[i32; 2]>,
    /// The single used entry of a one-entry book (its codeword is one bit long).
    single: Option<u32>,
    /// VQ vectors, `dims` per entry (empty without a lookup).
    vq: Vec<f32>,
}

const EMPTY: i32 = i32::MIN;

impl Codebook {
    /// `budget`: the bytes the setup header may still allocate ([`SETUP_BUDGET`]), shared by
    /// all its codebooks.
    fn read(r: &mut Bits, budget: &mut usize) -> Result<Self, String> {
        let bad = || "bad Vorbis codebook".to_string();
        if r.read(24).ok_or_else(bad)? != 0x564342 {
            return Err("Vorbis codebook sync missing".into());
        }
        let dims = r.read(16).ok_or_else(bad)?;
        let entries = r.read(24).ok_or_else(bad)?;
        if dims == 0 || entries == 0 || entries > 1 << 20 || dims > 1 << 12 {
            return Err(bad());
        }
        // The lengths, a byte each (the tree is charged as it grows).
        spend(budget, u64::from(entries))?;
        let mut lengths = vec![0u8; entries as usize];
        if r.bit().ok_or_else(bad)? {
            // Ordered.
            let mut at = 0u32;
            let mut len = r.read(5).ok_or_else(bad)? + 1;
            while at < entries {
                let n = r.read(ilog(entries - at)).ok_or_else(bad)?;
                if len > 32 || at + n > entries {
                    return Err(bad());
                }
                for l in &mut lengths[at as usize..(at + n) as usize] {
                    *l = len as u8;
                }
                at += n;
                len += 1;
            }
        } else {
            let sparse = r.bit().ok_or_else(bad)?;
            for l in &mut lengths {
                if !sparse || r.bit().ok_or_else(bad)? {
                    *l = (r.read(5).ok_or_else(bad)? + 1) as u8;
                }
            }
        }
        let (tree, single) = build_tree(&lengths, budget)?;
        let lookup = r.read(4).ok_or_else(bad)?;
        let mut vq = Vec::new();
        match lookup {
            0 => {}
            1 | 2 => {
                let min = float32_unpack(r.read(32).ok_or_else(bad)?);
                let delta = float32_unpack(r.read(32).ok_or_else(bad)?);
                let bits = r.read(4).ok_or_else(bad)? + 1;
                let sequence = r.bit().ok_or_else(bad)?;
                let values = if lookup == 1 {
                    lookup1_values(entries, dims)
                } else {
                    entries.checked_mul(dims).ok_or_else(bad)?
                };
                if values == 0 || values > 1 << 22 || u64::from(entries) * u64::from(dims) > 1 << 22
                {
                    return Err(bad());
                }
                // The multiplicands and the table, 4 bytes a value, before either exists.
                spend(
                    budget,
                    (u64::from(values) + u64::from(entries) * u64::from(dims)) * 4,
                )?;
                let mut mult = Vec::with_capacity(values as usize);
                for _ in 0..values {
                    mult.push(r.read(bits).ok_or_else(bad)? as f32);
                }
                vq.reserve((entries * dims) as usize);
                for e in 0..entries {
                    let mut last = 0f32;
                    let mut divisor = 1u64;
                    for i in 0..dims {
                        let offset = if lookup == 1 {
                            ((u64::from(e) / divisor) % u64::from(values)) as usize
                        } else {
                            (e * dims + i) as usize
                        };
                        let v = mult[offset] * delta + min + last;
                        if sequence {
                            last = v;
                        }
                        vq.push(v);
                        divisor = divisor.saturating_mul(u64::from(values));
                    }
                }
            }
            _ => return Err("reserved Vorbis lookup type".into()),
        }
        Ok(Codebook {
            dims: dims as usize,
            tree,
            single,
            vq,
        })
    }

    /// The next entry, `None` at the end of the packet (or on a code that is not in the book).
    fn decode(&self, r: &mut Bits) -> Option<u32> {
        if let Some(e) = self.single {
            r.read(1)?;
            return Some(e);
        }
        let mut node = 0usize;
        loop {
            let b = r.read(1)? as usize;
            let next = *self.tree.get(node)?.get(b)?;
            if next == EMPTY {
                return None;
            }
            if next < 0 {
                return Some((-(next + 1)) as u32);
            }
            node = next as usize;
        }
    }

    fn vector(&self, r: &mut Bits) -> Option<&[f32]> {
        let e = self.decode(r)? as usize;
        self.vq.get(e * self.dims..(e + 1) * self.dims)
    }
}

/// The codeword tree from the lengths (codewords assigned in entry order, each the lowest free
/// one of its length, as the spec says). Over- or under-specified books are refused (as
/// libvorbis does), except a book with a single used entry.
/// `budget`: bytes left ([`SETUP_BUDGET`]); the tree's memory is charged as it grows.
fn build_tree(lengths: &[u8], budget: &mut usize) -> Result<(Vec<[i32; 2]>, Option<u32>), String> {
    let used = || (0..lengths.len()).filter(|&i| lengths[i] > 0);
    let mut first_two = used();
    if let (Some(e), None) = (first_two.next(), first_two.next()) {
        return Ok((Vec::new(), Some(e as u32)));
    }
    let mut tree: Vec<[i32; 2]> = Vec::new();
    node_room(&mut tree, budget)?;
    tree.push([EMPTY, EMPTY]);
    // available[len]: the next free codeword of that length (MSB-first), as in libvorbis.
    let mut next = [0u64; 33];
    for e in used() {
        let len = usize::from(lengths[e]);
        let code = next[len];
        if len < 32 && code >> len != 0 {
            return Err("over-specified Vorbis codebook".into());
        }
        // Walk the tree by the codeword's bits from the top.
        let mut node = 0usize;
        for i in (0..len).rev() {
            let b = ((code >> i) & 1) as usize;
            if i == 0 {
                if tree[node][b] != EMPTY {
                    return Err("over-specified Vorbis codebook".into());
                }
                tree[node][b] = -(e as i32) - 1;
            } else {
                let child = tree[node][b];
                if child == EMPTY {
                    node_room(&mut tree, budget)?;
                    tree.push([EMPTY, EMPTY]);
                    let id = (tree.len() - 1) as i32;
                    tree[node][b] = id;
                    node = id as usize;
                } else if child < 0 {
                    return Err("over-specified Vorbis codebook".into());
                } else {
                    node = child as usize;
                }
            }
        }
        // libvorbis' _make_words: move the markers past the codeword just taken.
        for j in (1..=len).rev() {
            if next[j] & 1 == 1 {
                if j == 1 {
                    next[1] += 1;
                } else {
                    next[j] = next[j - 1] << 1;
                }
                break;
            }
            next[j] += 1;
        }
        let mut entry = code;
        for j in len + 1..33 {
            if next[j] >> 1 == entry {
                entry = next[j];
                next[j] = next[j - 1] << 1;
            } else {
                break;
            }
        }
    }
    // Codewords left free: an under-specified tree, which libvorbis' `_make_words` refuses.
    if (1..33).any(|i| next[i] & ((1u64 << i) - 1) != 0) {
        return Err("under-specified Vorbis codebook".into());
    }
    Ok((tree, None))
}

/// Room for one more node in `tree`, its memory charged first: the capacity doubles, so what is
/// charged covers the old buffer and the new one while it is copied.
fn node_room(tree: &mut Vec<[i32; 2]>, budget: &mut usize) -> Result<(), String> {
    if tree.len() == tree.capacity() {
        let more = tree.capacity().max(8);
        spend(budget, (more * std::mem::size_of::<[i32; 2]>()) as u64)?;
        tree.reserve_exact(more);
    }
    Ok(())
}

struct Floor1 {
    partition_class: Vec<usize>,
    class_dims: Vec<usize>,
    class_subclass_bits: Vec<u32>,
    class_masterbook: Vec<usize>,
    /// Per class: `1 << subclass bits` books, `None` for "no book".
    subclass_books: Vec<Vec<Option<usize>>>,
    multiplier: u32,
    x: Vec<u32>,
    /// Indices of `x` sorted by value.
    sorted: Vec<usize>,
    low: Vec<usize>,
    high: Vec<usize>,
}

impl Floor1 {
    fn read(r: &mut Bits, books: usize) -> Result<Self, String> {
        let bad = || "bad Vorbis floor".to_string();
        let partitions = r.read(5).ok_or_else(bad)? as usize;
        let mut partition_class = Vec::with_capacity(partitions);
        for _ in 0..partitions {
            partition_class.push(r.read(4).ok_or_else(bad)? as usize);
        }
        let classes = partition_class.iter().max().map_or(0, |m| m + 1);
        let (mut class_dims, mut class_subclass_bits, mut class_masterbook, mut subclass_books) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for _ in 0..classes {
            class_dims.push(r.read(3).ok_or_else(bad)? as usize + 1);
            let sub = r.read(2).ok_or_else(bad)?;
            class_subclass_bits.push(sub);
            let master = if sub > 0 {
                let b = r.read(8).ok_or_else(bad)? as usize;
                if b >= books {
                    return Err(bad());
                }
                b
            } else {
                0
            };
            class_masterbook.push(master);
            let mut subs = Vec::new();
            for _ in 0..(1 << sub) {
                let b = r.read(8).ok_or_else(bad)? as i32 - 1;
                if b >= books as i32 {
                    return Err(bad());
                }
                subs.push((b >= 0).then_some(b as usize));
            }
            subclass_books.push(subs);
        }
        let multiplier = r.read(2).ok_or_else(bad)? + 1;
        let range_bits = r.read(4).ok_or_else(bad)?;
        let mut x = vec![0u32, 1 << range_bits];
        for &c in &partition_class {
            for _ in 0..class_dims[c] {
                x.push(r.read(range_bits).ok_or_else(bad)?);
                if x.len() > 65 {
                    return Err(bad());
                }
            }
        }
        let mut sorted: Vec<usize> = (0..x.len()).collect();
        sorted.sort_by_key(|&i| x[i]);
        if sorted.windows(2).any(|w| x[w[0]] == x[w[1]]) {
            return Err("Vorbis floor with repeated points".into());
        }
        let mut low = vec![0; x.len()];
        let mut high = vec![1; x.len()];
        for i in 2..x.len() {
            let (mut lo, mut hi) = (0usize, 1usize);
            let (mut lx, mut hx) = (0u32, u32::MAX);
            for j in 0..i {
                if x[j] < x[i] && x[j] >= lx {
                    lx = x[j];
                    lo = j;
                }
                if x[j] > x[i] && x[j] < hx {
                    hx = x[j];
                    hi = j;
                }
            }
            low[i] = lo;
            high[i] = hi;
        }
        Ok(Floor1 {
            partition_class,
            class_dims,
            class_subclass_bits,
            class_masterbook,
            subclass_books,
            multiplier,
            x,
            sorted,
            low,
            high,
        })
    }

    /// The floor's Y values from the packet; `None`: the channel is unused (or the packet ended).
    fn decode(&self, r: &mut Bits, books: &[Codebook]) -> Option<Vec<i32>> {
        if !r.bit()? {
            return None;
        }
        let range = [256u32, 128, 86, 64][self.multiplier as usize - 1];
        let bits = ilog(range - 1);
        let mut y = Vec::with_capacity(self.x.len());
        y.push(r.read(bits)? as i32);
        y.push(r.read(bits)? as i32);
        for &c in &self.partition_class {
            let cbits = self.class_subclass_bits[c];
            let csub = (1u32 << cbits) - 1;
            let mut cval = if cbits > 0 {
                books.get(self.class_masterbook[c])?.decode(r)?
            } else {
                0
            };
            for _ in 0..self.class_dims[c] {
                let book = self.subclass_books[c][(cval & csub) as usize];
                cval >>= cbits;
                y.push(match book {
                    Some(b) => books.get(b)?.decode(r)? as i32,
                    None => 0,
                });
            }
        }
        Some(y)
    }

    /// The floor curve (`n/2` values) from decoded Y values.
    fn curve(&self, y: &[i32], half: usize, out: &mut [f32]) {
        let range = [256i32, 128, 86, 64][self.multiplier as usize - 1];
        let n = self.x.len();
        let mut fy = vec![0i32; n];
        let mut used = vec![false; n];
        fy[0] = y[0];
        fy[1] = y[1];
        used[0] = true;
        used[1] = true;
        for i in 2..n {
            let (lo, hi) = (self.low[i], self.high[i]);
            let predicted = render_point(self.x[lo], fy[lo], self.x[hi], fy[hi], self.x[i]);
            let val = y[i];
            let highroom = range - predicted;
            let lowroom = predicted;
            let room = if highroom < lowroom {
                highroom * 2
            } else {
                lowroom * 2
            };
            if val != 0 {
                used[lo] = true;
                used[hi] = true;
                used[i] = true;
                fy[i] = if val >= room {
                    if highroom > lowroom {
                        val - lowroom + predicted
                    } else {
                        predicted - val + highroom - 1
                    }
                } else if val % 2 == 1 {
                    predicted - (val + 1) / 2
                } else {
                    predicted + val / 2
                };
            } else {
                fy[i] = predicted;
            }
        }
        let m = self.multiplier as i32;
        let mut lx = 0usize;
        let mut ly = fy[self.sorted[0]] * m;
        for &i in &self.sorted[1..] {
            if used[i] {
                let hx = self.x[i] as usize;
                let hy = fy[i] * m;
                render_line(lx, ly, hx, hy, half, out);
                lx = hx;
                ly = hy;
            }
        }
        if lx < half {
            let v = db(ly.clamp(0, 255) as usize);
            for o in &mut out[lx..half] {
                *o = v;
            }
        }
    }
}

fn render_point(x0: u32, y0: i32, x1: u32, y1: i32, x: u32) -> i32 {
    let dy = y1 - y0;
    let adx = (x1 as i32 - x0 as i32).max(1);
    let err = dy.abs() * (x as i32 - x0 as i32);
    let off = err / adx;
    if dy < 0 { y0 - off } else { y0 + off }
}

/// Bresenham-style line of floor values into `out[x0..x1]` (cut at `limit`).
fn render_line(x0: usize, y0: i32, x1: usize, y1: i32, limit: usize, out: &mut [f32]) {
    if x1 <= x0 {
        return;
    }
    let dy = y1 - y0;
    let adx = (x1 - x0) as i32;
    let base = dy / adx;
    let sy = if dy < 0 { base - 1 } else { base + 1 };
    let ady = dy.abs() - base.abs() * adx;
    let mut y = y0;
    let mut err = 0;
    if x0 < limit {
        out[x0] = db(y.clamp(0, 255) as usize);
    }
    let end = x1.min(limit);
    if x0 + 1 < end {
        for o in &mut out[x0 + 1..end] {
            err += ady;
            if err >= adx {
                err -= adx;
                y += sy;
            } else {
                y += base;
            }
            *o = db(y.clamp(0, 255) as usize);
        }
    }
}

struct Residue {
    kind: u16,
    begin: usize,
    end: usize,
    partition_size: usize,
    classifications: usize,
    classbook: usize,
    /// Per classification, 8 passes: a book or none.
    books: Vec<[Option<usize>; 8]>,
}

impl Residue {
    fn read(r: &mut Bits, kind: u16, books: &[Codebook]) -> Result<Self, String> {
        let bad = || "bad Vorbis residue".to_string();
        let begin = r.read(24).ok_or_else(bad)? as usize;
        let end = r.read(24).ok_or_else(bad)? as usize;
        let partition_size = r.read(24).ok_or_else(bad)? as usize + 1;
        let classifications = r.read(6).ok_or_else(bad)? as usize + 1;
        let classbook = r.read(8).ok_or_else(bad)? as usize;
        if classbook >= books.len() {
            return Err(bad());
        }
        let mut cascade = Vec::with_capacity(classifications);
        for _ in 0..classifications {
            let low = r.read(3).ok_or_else(bad)?;
            let high = if r.bit().ok_or_else(bad)? {
                r.read(5).ok_or_else(bad)?
            } else {
                0
            };
            cascade.push(high * 8 + low);
        }
        let mut table = Vec::with_capacity(classifications);
        for c in cascade {
            let mut row = [None; 8];
            for (j, slot) in row.iter_mut().enumerate() {
                if c & (1 << j) != 0 {
                    let b = r.read(8).ok_or_else(bad)? as usize;
                    if b >= books.len() || books[b].vq.is_empty() {
                        return Err(bad());
                    }
                    *slot = Some(b);
                }
            }
            table.push(row);
        }
        Ok(Residue {
            kind,
            begin,
            end,
            partition_size,
            classifications,
            classbook,
            books: table,
        })
    }

    /// Decodes into `vectors` (one per channel of the submap, each `half` long, zeroed).
    fn decode(
        &self,
        r: &mut Bits,
        books: &[Codebook],
        vectors: &mut [Vec<f32>],
        skip: &[bool],
        half: usize,
    ) {
        if self.kind == 2 {
            if skip.iter().all(|&s| s) {
                return;
            }
            let ch = vectors.len();
            let mut big = vec![vec![0f32; half * ch]];
            self.decode_inner(r, books, &mut big, &[false], half * ch, 1);
            for (i, v) in big[0].iter().enumerate() {
                vectors[i % ch][i / ch] = *v;
            }
        } else {
            self.decode_inner(r, books, vectors, skip, half, self.kind);
        }
    }

    fn decode_inner(
        &self,
        r: &mut Bits,
        books: &[Codebook],
        vectors: &mut [Vec<f32>],
        skip: &[bool],
        size: usize,
        format: u16,
    ) {
        let begin = self.begin.min(size);
        let end = self.end.min(size);
        if end <= begin {
            return;
        }
        let classbook = &books[self.classbook];
        let per_word = classbook.dims.max(1);
        let partitions = (end - begin) / self.partition_size;
        let ch = vectors.len();
        let mut classes = vec![vec![0usize; partitions + per_word]; ch];
        for pass in 0..8 {
            let mut p = 0usize;
            while p < partitions {
                if pass == 0 {
                    for j in 0..ch {
                        if skip[j] {
                            continue;
                        }
                        let Some(mut temp) = classbook.decode(r) else {
                            return;
                        };
                        for i in (0..per_word).rev() {
                            classes[j][i + p] = temp as usize % self.classifications;
                            temp /= self.classifications as u32;
                        }
                    }
                }
                for _ in 0..per_word {
                    if p >= partitions {
                        break;
                    }
                    for j in 0..ch {
                        if skip[j] {
                            continue;
                        }
                        let Some(book) = self.books[classes[j][p]][pass] else {
                            continue;
                        };
                        let book = &books[book];
                        let offset = begin + p * self.partition_size;
                        let v = &mut vectors[j];
                        if format == 0 {
                            let step = self.partition_size / book.dims;
                            for k in 0..step {
                                let Some(t) = book.vector(r) else {
                                    return;
                                };
                                for (d, x) in t.iter().enumerate() {
                                    if let Some(o) = v.get_mut(offset + k + d * step) {
                                        *o += x;
                                    }
                                }
                            }
                        } else {
                            let mut i = 0;
                            while i < self.partition_size {
                                let Some(t) = book.vector(r) else {
                                    return;
                                };
                                for x in t {
                                    if i < self.partition_size
                                        && let Some(o) = v.get_mut(offset + i)
                                    {
                                        *o += x;
                                    }
                                    i += 1;
                                }
                            }
                        }
                    }
                    p += 1;
                }
            }
        }
    }
}

struct Mapping {
    coupling: Vec<(usize, usize)>,
    /// Submap of each channel.
    mux: Vec<usize>,
    /// Per submap: (floor, residue).
    submaps: Vec<(usize, usize)>,
}

struct Mode {
    long: bool,
    mapping: usize,
}

/// A Vorbis stream's decoder: give it the three header packets, then audio packets.
pub struct VorbisDecoder {
    info: VorbisInfo,
    books: Vec<Codebook>,
    floors: Vec<Floor1>,
    residues: Vec<Residue>,
    mappings: Vec<Mapping>,
    modes: Vec<Mode>,
    imdct: [Imdct; 2],
    /// The previous block, windowed (per channel), and its size; `None` before the first.
    previous: Option<(usize, Vec<Vec<f32>>)>,
}

/// Header packet `kind` (1, 3, 5) with the "vorbis" signature?
fn header(p: &[u8], kind: u8) -> bool {
    p.len() >= 7 && p[0] == kind && &p[1..7] == b"vorbis"
}

/// Vorbis channel order → WAV/FLAC order (front left, front right, centre, LFE, back, side):
/// `wav[k] = vorbis[map[k]]`. Vorbis puts the centre second (`L C R …`) and the LFE last.
pub fn wav_order(channels: usize) -> &'static [usize] {
    match channels {
        3 => &[0, 2, 1],
        5 => &[0, 2, 1, 3, 4],
        6 => &[0, 2, 1, 5, 3, 4],
        7 => &[0, 2, 1, 6, 5, 3, 4],
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],
        1 => &[0],
        2 => &[0, 1],
        _ => &[0, 1, 2, 3],
    }
}

/// Whether a packet is a Vorbis header packet (any of the three).
pub fn is_header(p: &[u8]) -> bool {
    p.first().is_some_and(|b| b & 1 == 1) && p.get(1..7) == Some(b"vorbis")
}

/// The identification header.
pub fn read_info(p: &[u8]) -> Result<VorbisInfo, String> {
    if !header(p, 1) || p.len() < 30 {
        return Err("not a Vorbis identification header".into());
    }
    let version = u32::from_le_bytes([p[7], p[8], p[9], p[10]]);
    let channels = p[11];
    let rate = u32::from_le_bytes([p[12], p[13], p[14], p[15]]);
    let b0 = 1usize << (p[28] & 0x0F);
    let b1 = 1usize << (p[28] >> 4);
    if version != 0
        || channels == 0
        || rate == 0
        || !(64..=8192).contains(&b0)
        || !(64..=8192).contains(&b1)
        || b0 > b1
        || p[29] & 1 == 0
    {
        return Err("bad Vorbis identification header".into());
    }
    Ok(VorbisInfo {
        channels,
        rate,
        block0: b0,
        block1: b1,
    })
}

impl VorbisDecoder {
    /// From the identification and setup headers (the comment header is not needed).
    pub fn new(ident: &[u8], setup: &[u8]) -> Result<Self, String> {
        Self::with_budget(ident, setup, SETUP_BUDGET)
    }

    fn with_budget(ident: &[u8], setup: &[u8], budget: usize) -> Result<Self, String> {
        let info = read_info(ident)?;
        if !header(setup, 5) {
            return Err("not a Vorbis setup header".into());
        }
        let mut r = Bits {
            b: &setup[7..],
            p: 0,
        };
        let bad = || "bad Vorbis setup header".to_string();
        let count = r.read(8).ok_or_else(bad)? as usize + 1;
        // Real encoders' setups stay far below the budget; a crafted one could ask for gigabytes.
        let mut budget = budget;
        let mut books = Vec::with_capacity(count);
        for _ in 0..count {
            books.push(Codebook::read(&mut r, &mut budget)?);
        }
        let times = r.read(6).ok_or_else(bad)? + 1;
        for _ in 0..times {
            if r.read(16).ok_or_else(bad)? != 0 {
                return Err(bad());
            }
        }
        let count = r.read(6).ok_or_else(bad)? as usize + 1;
        let mut floors = Vec::with_capacity(count);
        for _ in 0..count {
            match r.read(16).ok_or_else(bad)? {
                1 => floors.push(Floor1::read(&mut r, books.len())?),
                0 => return Err("Vorbis floor type 0 is not supported".into()),
                _ => return Err(bad()),
            }
        }
        let count = r.read(6).ok_or_else(bad)? as usize + 1;
        let mut residues = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = r.read(16).ok_or_else(bad)? as u16;
            if kind > 2 {
                return Err(bad());
            }
            residues.push(Residue::read(&mut r, kind, &books)?);
        }
        let channels = usize::from(info.channels);
        let count = r.read(6).ok_or_else(bad)? as usize + 1;
        let mut mappings = Vec::with_capacity(count);
        for _ in 0..count {
            if r.read(16).ok_or_else(bad)? != 0 {
                return Err(bad());
            }
            let submaps = if r.bit().ok_or_else(bad)? {
                r.read(4).ok_or_else(bad)? as usize + 1
            } else {
                1
            };
            let mut coupling = Vec::new();
            if r.bit().ok_or_else(bad)? {
                let steps = r.read(8).ok_or_else(bad)? as usize + 1;
                let bits = ilog(channels as u32 - 1);
                for _ in 0..steps {
                    let m = r.read(bits).ok_or_else(bad)? as usize;
                    let a = r.read(bits).ok_or_else(bad)? as usize;
                    if m == a || m >= channels || a >= channels {
                        return Err(bad());
                    }
                    coupling.push((m, a));
                }
            }
            if r.read(2).ok_or_else(bad)? != 0 {
                return Err(bad());
            }
            let mut mux = vec![0usize; channels];
            if submaps > 1 {
                for m in &mut mux {
                    *m = r.read(4).ok_or_else(bad)? as usize;
                    if *m >= submaps {
                        return Err(bad());
                    }
                }
            }
            let mut maps = Vec::with_capacity(submaps);
            for _ in 0..submaps {
                r.read(8).ok_or_else(bad)?;
                let floor = r.read(8).ok_or_else(bad)? as usize;
                let residue = r.read(8).ok_or_else(bad)? as usize;
                if floor >= floors.len() || residue >= residues.len() {
                    return Err(bad());
                }
                maps.push((floor, residue));
            }
            mappings.push(Mapping {
                coupling,
                mux,
                submaps: maps,
            });
        }
        let count = r.read(6).ok_or_else(bad)? as usize + 1;
        let mut modes = Vec::with_capacity(count);
        for _ in 0..count {
            let long = r.bit().ok_or_else(bad)?;
            let window = r.read(16).ok_or_else(bad)?;
            let transform = r.read(16).ok_or_else(bad)?;
            let mapping = r.read(8).ok_or_else(bad)? as usize;
            if window != 0 || transform != 0 || mapping >= mappings.len() {
                return Err(bad());
            }
            modes.push(Mode { long, mapping });
        }
        if !r.bit().ok_or_else(bad)? {
            return Err("Vorbis setup header framing bit missing".into());
        }
        Ok(VorbisDecoder {
            imdct: [Imdct::new(info.block0), Imdct::new(info.block1)],
            info,
            books,
            floors,
            residues,
            mappings,
            modes,
            previous: None,
        })
    }

    pub fn info(&self) -> VorbisInfo {
        self.info
    }

    /// What the setup header uses (for diagnostics).
    pub fn summary(&self) -> String {
        let books: Vec<String> = self
            .books
            .iter()
            .map(|b| {
                format!(
                    "d{}{}{}",
                    b.dims,
                    if b.vq.is_empty() { "" } else { "v" },
                    if b.single.is_some() { "s" } else { "" }
                )
            })
            .collect();
        let residues: Vec<String> = self
            .residues
            .iter()
            .map(|r| {
                format!(
                    "type{} {}..{} part{} cls{} book{}",
                    r.kind, r.begin, r.end, r.partition_size, r.classifications, r.classbook
                )
            })
            .collect();
        let floors: Vec<String> = self
            .floors
            .iter()
            .map(|f| {
                format!(
                    "parts{} classes{} mult{} points{}",
                    f.partition_class.len(),
                    f.class_dims.len(),
                    f.multiplier,
                    f.x.len()
                )
            })
            .collect();
        let maps: Vec<String> = self
            .mappings
            .iter()
            .map(|m| format!("submaps{} coupling{:?}", m.submaps.len(), m.coupling))
            .collect();
        format!(
            "books {books:?}
floors {floors:?}
residues {residues:?}
mappings {maps:?}
modes {:?}",
            self.modes
                .iter()
                .map(|m| (m.long, m.mapping))
                .collect::<Vec<_>>()
        )
    }

    /// The size of the last block decoded (0 before the first).
    pub fn last_block(&self) -> usize {
        self.previous.as_ref().map_or(0, |(n, _)| *n)
    }

    /// Forgets the previous block (after a seek: the next packet gives no audio).
    pub fn reset(&mut self) {
        self.previous = None;
    }

    /// Decodes an audio packet; the finished samples (interleaved) are appended to `out`. The
    /// first packet after the start or a reset gives none (it only fills the overlap).
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<(), String> {
        let mut r = Bits { b: packet, p: 0 };
        if r.bit() != Some(false) {
            return Err("not a Vorbis audio packet".into());
        }
        let mode_bits = ilog(self.modes.len() as u32 - 1);
        let mode = r.read(mode_bits).ok_or("empty Vorbis packet")? as usize;
        let mode = self.modes.get(mode).ok_or("bad Vorbis mode")?;
        let n = if mode.long {
            self.info.block1
        } else {
            self.info.block0
        };
        let (prev_long, next_long) = if mode.long {
            (r.bit().unwrap_or(false), r.bit().unwrap_or(false))
        } else {
            (false, false)
        };
        let half = n / 2;
        let channels = usize::from(self.info.channels);
        let mapping = &self.mappings[mode.mapping];
        // Floors.
        let mut floor_y: Vec<Option<Vec<i32>>> = Vec::with_capacity(channels);
        for c in 0..channels {
            let (floor, _) = mapping.submaps[mapping.mux[c]];
            floor_y.push(self.floors[floor].decode(&mut r, &self.books));
        }
        let mut unused: Vec<bool> = floor_y.iter().map(Option::is_none).collect();
        let mut zero = unused.clone();
        for &(m, a) in &mapping.coupling {
            if !zero[m] || !zero[a] {
                zero[m] = false;
                zero[a] = false;
            }
        }
        // Residues, per submap.
        let mut spectra = vec![vec![0f32; half]; channels];
        for (s, &(_, residue)) in mapping.submaps.iter().enumerate() {
            let members: Vec<usize> = (0..channels).filter(|&c| mapping.mux[c] == s).collect();
            let mut vectors: Vec<Vec<f32>> = members.iter().map(|_| vec![0f32; half]).collect();
            let skip: Vec<bool> = members.iter().map(|&c| zero[c]).collect();
            self.residues[residue].decode(&mut r, &self.books, &mut vectors, &skip, half);
            for (v, &c) in vectors.into_iter().zip(&members) {
                spectra[c] = v;
            }
        }
        // Inverse coupling.
        for &(m, a) in mapping.coupling.iter().rev() {
            // Two different rows (checked when the setup was read).
            let (mag_row, ang_row) = if m < a {
                let (lo, hi) = spectra.split_at_mut(a);
                (&mut lo[m], &mut hi[0])
            } else {
                let (lo, hi) = spectra.split_at_mut(m);
                (&mut hi[0], &mut lo[a])
            };
            for (mag, ang) in mag_row.iter_mut().zip(ang_row.iter_mut()) {
                let (nm, na) = if *mag > 0.0 {
                    if *ang > 0.0 {
                        (*mag, *mag - *ang)
                    } else {
                        (*mag + *ang, *mag)
                    }
                } else if *ang > 0.0 {
                    (*mag, *mag + *ang)
                } else {
                    (*mag - *ang, *mag)
                };
                *mag = nm;
                *ang = na;
            }
        }
        // Floor curves × residue; unused channels are silent.
        let mut curve = vec![0f32; half];
        for c in 0..channels {
            match &floor_y[c] {
                Some(y) => {
                    let (floor, _) = mapping.submaps[mapping.mux[c]];
                    self.floors[floor].curve(y, half, &mut curve);
                    for (s, f) in spectra[c].iter_mut().zip(&curve) {
                        *s *= f;
                    }
                }
                None => {
                    unused[c] = true;
                    spectra[c].fill(0.0);
                }
            }
        }
        // IMDCT and window.
        let imdct = &mut self.imdct[usize::from(mode.long)];
        let window = window_for(n, self.info.block0, mode.long, prev_long, next_long);
        let mut blocks = Vec::with_capacity(channels);
        for spectrum in &spectra {
            let mut t = vec![0f32; n];
            imdct.apply(spectrum, &mut t);
            for (x, w) in t.iter_mut().zip(&window) {
                *x *= w * (n as f32 / 2.0);
            }
            blocks.push(t);
        }
        // Overlap-add with the previous block: from its centre to this block's centre.
        if let Some((pn, prev)) = &self.previous {
            let pn = *pn;
            let count = pn / 4 + n / 4;
            let start = out.len();
            out.resize(start + count * channels, 0.0);
            for (c, (p, cur)) in prev.iter().zip(&blocks).enumerate() {
                for j in 0..count {
                    let pi = pn / 2 + j;
                    let ci = (n / 4 + j) as isize - (pn / 4) as isize;
                    let mut v = if pi < pn { p[pi] } else { 0.0 };
                    if ci >= 0 && (ci as usize) < n {
                        v += cur[ci as usize];
                    }
                    out[start + j * channels + c] = v;
                }
            }
        }
        self.previous = Some((n, blocks));
        Ok(())
    }
}

/// The window of a block of `n` (long or short) given its neighbours' sizes.
fn window_for(n: usize, short: usize, long: bool, prev_long: bool, next_long: bool) -> Vec<f32> {
    let mut w = vec![0f32; n];
    let (ls, ln) = if long && !prev_long {
        (n / 4 - short / 4, short / 2)
    } else {
        (0, n / 2)
    };
    let (rs, rn) = if long && !next_long {
        (n * 3 / 4 - short / 4, short / 2)
    } else {
        (n / 2, n / 2)
    };
    let slope = |i: usize, len: usize| {
        let x = (i as f64 + 0.5) / len as f64 * std::f64::consts::FRAC_PI_2;
        (std::f64::consts::FRAC_PI_2 * x.sin().powi(2)).sin() as f32
    };
    for i in 0..ln {
        w[ls + i] = slope(i, ln);
    }
    for v in &mut w[ls + ln..rs] {
        *v = 1.0;
    }
    for i in 0..rn {
        w[rs + i] = slope(rn - 1 - i, rn);
    }
    w
}

/// `floor1_inverse_dB_table`: 256 steps of ~0.55 dB from 1.0649863e-07 up to 1.0 (each entry
/// is the previous × 1.0649863…; computed rather than typed in).
fn db(i: usize) -> f32 {
    static T: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let first = 1.0649863e-07f64;
        let step = (1.0 / first).ln() / 255.0;
        let mut t = [0f32; 256];
        for (k, v) in t.iter_mut().enumerate() {
            *v = (first * (step * k as f64).exp()) as f32;
        }
        t
    })[i]
}

#[cfg(test)]
mod tests;
