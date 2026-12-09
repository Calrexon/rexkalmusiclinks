//! Bit reader that reads from the left (most significant bit first).

pub type AacResult<T> = Result<T, String>;

#[derive(Clone)]
pub struct BitReader<'a> {
    b: &'a [u8],
    /// Number of bits read.
    k: usize,
    /// Total bits (to leave out the trailing padding bits).
    end: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        BitReader {
            b,
            k: 0,
            end: b.len() * 8,
        }
    }

    /// Only the first `bits` bits can be read.
    pub fn limited(b: &'a [u8], bits: usize) -> Self {
        BitReader {
            b,
            k: 0,
            end: bits.min(b.len() * 8),
        }
    }

    pub fn remaining(&self) -> usize {
        self.end - self.k
    }

    pub fn pos(&self) -> usize {
        self.k
    }

    /// At most 32 bits.
    pub fn read(&mut self, n: u32) -> AacResult<u32> {
        if n == 0 {
            return Ok(0);
        }
        if self.remaining() < n as usize {
            return Err("bit stream ended".into());
        }
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.b[self.k >> 3];
            let bit = (byte >> (7 - (self.k & 7))) & 1;
            v = (v << 1) | u32::from(bit);
            self.k += 1;
        }
        Ok(v)
    }

    pub fn bit(&mut self) -> AacResult<bool> {
        Ok(self.read(1)? == 1)
    }

    pub fn skip(&mut self, n: usize) -> AacResult<()> {
        if self.remaining() < n {
            return Err("bit stream ended".into());
        }
        self.k += n;
        Ok(())
    }

    /// Align to a byte boundary.
    pub fn align(&mut self) {
        self.k = (self.k + 7) & !7;
        self.k = self.k.min(self.end);
    }

    /// Copies the next `n` bits into a separate byte array (for unaligned pieces like the SBR
    /// payload).
    pub fn copy_bits(&mut self, n: usize) -> AacResult<Vec<u8>> {
        let mut v = vec![0u8; n.div_ceil(8)];
        for i in 0..n {
            if self.bit()? {
                v[i >> 3] |= 0x80 >> (i & 7);
            }
        }
        Ok(v)
    }
}

/// Signed `n`-bit value (two's complement).
pub fn signed(v: u32, n: u32) -> i32 {
    let shift = 32 - n;
    ((v << shift) as i32) >> shift
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading() {
        let mut b = BitReader::new(&[0b1011_0011, 0xFF]);
        assert_eq!(b.read(3).unwrap(), 0b101);
        assert_eq!(b.read(5).unwrap(), 0b10011);
        assert_eq!(b.read(4).unwrap(), 0xF);
        assert_eq!(b.remaining(), 4);
        assert!(b.read(5).is_err());
        let mut b = BitReader::new(&[0b1100_0000, 0b1010_0000]);
        b.skip(1).unwrap();
        assert_eq!(b.copy_bits(9).unwrap(), vec![0b1000_0001, 0b0000_0000]);
        assert_eq!(signed(0b111, 3), -1);
        assert_eq!(signed(0b011, 3), 3);
        let s = BitReader::limited(&[0xFF, 0xFF], 4);
        assert_eq!(s.remaining(), 4);
    }
}
