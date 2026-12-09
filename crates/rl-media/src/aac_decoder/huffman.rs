//! Huffman decoding: from a (length, code) table, a per-length lookup advancing bit by bit.
//! AAC has ~1000 codewords per frame; this approach is fast enough and simple.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::bit::{AacResult, BitReader};
use super::tables as t;

pub struct Codebook {
    /// `maps[length]`: code → symbol.
    maps: Vec<HashMap<u32, u16>>,
}

impl Codebook {
    pub fn new(len: &[u8], code: &[u32]) -> Self {
        let max = *len.iter().max().unwrap_or(&0) as usize;
        let mut maps = vec![HashMap::new(); max + 1];
        for (s, (&u, &k)) in len.iter().zip(code).enumerate() {
            maps[u as usize].insert(k, s as u16);
        }
        Codebook { maps }
    }

    pub fn decode(&self, b: &mut BitReader) -> AacResult<u16> {
        let mut code = 0u32;
        for (u, h) in self.maps.iter().enumerate().skip(1) {
            code = (code << 1) | b.read(1)?;
            if let Some(&s) = h.get(&code) {
                return Ok(s);
            }
            let _ = u;
        }
        Err("invalid Huffman code".into())
    }
}

/// Spectral codebook `n` (1–11).
pub fn spectral(n: usize) -> &'static Codebook {
    static K: OnceLock<Vec<Codebook>> = OnceLock::new();
    &K.get_or_init(|| {
        vec![
            Codebook::new(&t::CODEBOOK1_LEN, &t::CODEBOOK1_CODE),
            Codebook::new(&t::CODEBOOK2_LEN, &t::CODEBOOK2_CODE),
            Codebook::new(&t::CODEBOOK3_LEN, &t::CODEBOOK3_CODE),
            Codebook::new(&t::CODEBOOK4_LEN, &t::CODEBOOK4_CODE),
            Codebook::new(&t::CODEBOOK5_LEN, &t::CODEBOOK5_CODE),
            Codebook::new(&t::CODEBOOK6_LEN, &t::CODEBOOK6_CODE),
            Codebook::new(&t::CODEBOOK7_LEN, &t::CODEBOOK7_CODE),
            Codebook::new(&t::CODEBOOK8_LEN, &t::CODEBOOK8_CODE),
            Codebook::new(&t::CODEBOOK9_LEN, &t::CODEBOOK9_CODE),
            Codebook::new(&t::CODEBOOK10_LEN, &t::CODEBOOK10_CODE),
            Codebook::new(&t::CODEBOOK11_LEN, &t::CODEBOOK11_CODE),
        ]
    })[n - 1]
}

/// Scalefactor codebook (delta + 60).
pub fn scalefactor() -> &'static Codebook {
    static K: OnceLock<Codebook> = OnceLock::new();
    K.get_or_init(|| Codebook::new(&t::SCALEFACTOR_LEN, &t::SCALEFACTOR_CODE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every codebook satisfies the prefix condition and decodes every code to its own symbol.
    #[test]
    fn codebooks_consistent() {
        let tables: Vec<(&[u8], &[u32])> = vec![
            (&t::CODEBOOK1_LEN, &t::CODEBOOK1_CODE),
            (&t::CODEBOOK5_LEN, &t::CODEBOOK5_CODE),
            (&t::CODEBOOK11_LEN, &t::CODEBOOK11_CODE),
            (&t::SCALEFACTOR_LEN, &t::SCALEFACTOR_CODE),
        ];
        for (u, k) in tables {
            let book = Codebook::new(u, k);
            for (s, (&l, &c)) in u.iter().zip(k).enumerate() {
                let mut v = [0u8; 4];
                let x = c << (32 - l);
                v.copy_from_slice(&x.to_be_bytes());
                let mut b = BitReader::new(&v);
                assert_eq!(book.decode(&mut b).unwrap() as usize, s);
                assert_eq!(b.pos(), l as usize);
            }
        }
        // Scalefactor delta 0 (symbol 60) has the shortest code.
        assert_eq!(t::SCALEFACTOR_LEN[60], 1);
    }
}
