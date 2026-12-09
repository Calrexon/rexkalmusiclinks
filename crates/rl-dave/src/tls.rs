//! TLS presentation language encoding (RFC 8446 §3 + RFC 9420 §2.1): every binary structure of
//! MLS is written with it.
//!
//! - Numbers are big-endian `uint8/16/32/64`.
//! - Variable lengths are the RFC 9420 §2.1.2 "varint": the top two bits of the first byte are the
//!   length prefix (`00` → 1 byte, 6 bits; `01` → 2 bytes, 14 bits; `10` → 4 bytes, 30 bits; `11`
//!   invalid). The value must be written in the **shortest** form; a longer form is rejected on read.
//! - `opaque x<V>` and `T x<V>`: varint **byte** length + content. `Vec<u8>` covers both.
//! - `optional<T>`: `uint8` (0/1) + `T` if present.

use std::fmt;

/// Encoding/decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Out of data: `needed` bytes were requested, `remaining` bytes were left.
    Eof { needed: usize, remaining: usize },
    /// Varint prefix `11`.
    InvalidVarint,
    /// Varint not written in the shortest form.
    NotMinimal,
    /// Varint limit (2^30 - 1) exceeded.
    VarintTooLarge(u64),
    /// A value we do not know or do not support in some field.
    Unsupported { field: &'static str, value: u64 },
    /// The structure ended but bytes were left over.
    TrailingBytes(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Eof { needed, remaining } => {
                write!(f, "out of data: needed {needed} bytes, {remaining} left")
            }
            Error::InvalidVarint => write!(f, "invalid varint prefix (11)"),
            Error::NotMinimal => write!(f, "varint not in shortest form"),
            Error::VarintTooLarge(d) => write!(f, "varint limit exceeded: {d}"),
            Error::Unsupported { field, value } => {
                write!(f, "{field}: unsupported value {value}")
            }
            Error::TrailingBytes(n) => write!(f, "{n} trailing bytes at the end of the structure"),
        }
    }
}

impl std::error::Error for Error {}

pub type TlsResult<T> = Result<T, Error>;

/// Reader that moves forward over a byte slice.
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data }
    }

    pub fn remaining(&self) -> usize {
        self.data.len()
    }

    pub fn bytes(&mut self, n: usize) -> TlsResult<&'a [u8]> {
        if n > self.data.len() {
            return Err(Error::Eof {
                needed: n,
                remaining: self.data.len(),
            });
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }

    pub fn u8(&mut self) -> TlsResult<u8> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> TlsResult<u16> {
        Ok(u16::from_be_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    pub fn u32(&mut self) -> TlsResult<u32> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> TlsResult<u64> {
        Ok(u64::from_be_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    /// RFC 9420 §2.1.2 varint.
    pub fn varint(&mut self) -> TlsResult<usize> {
        let first = self.u8()?;
        let (value, min) = match first >> 6 {
            0 => (u32::from(first & 0x3f), 0),
            1 => (u32::from(first & 0x3f) << 8 | u32::from(self.u8()?), 64),
            2 => {
                let rest = self.bytes(3)?;
                (
                    u32::from(first & 0x3f) << 24
                        | u32::from(rest[0]) << 16
                        | u32::from(rest[1]) << 8
                        | u32::from(rest[2]),
                    16384,
                )
            }
            _ => return Err(Error::InvalidVarint),
        };
        if value < min {
            return Err(Error::NotMinimal);
        }
        Ok(value as usize)
    }

    /// `opaque x<V>`: length + content.
    pub fn opaque(&mut self) -> TlsResult<&'a [u8]> {
        let n = self.varint()?;
        self.bytes(n)
    }

    /// Sub-reader for the body of a `T x<V>` (the length is read, the content split off).
    pub fn sub(&mut self) -> TlsResult<Reader<'a>> {
        Ok(Reader::new(self.opaque()?))
    }

    /// The reader must be exhausted.
    pub fn expect_end(&self) -> TlsResult<()> {
        match self.data.len() {
            0 => Ok(()),
            n => Err(Error::TrailingBytes(n)),
        }
    }
}

/// Writer that appends to a growing byte buffer.
#[derive(Default)]
pub struct Writer {
    pub data: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, d: u8) {
        self.data.push(d);
    }
    pub fn u16(&mut self, d: u16) {
        self.data.extend_from_slice(&d.to_be_bytes());
    }
    pub fn u32(&mut self, d: u32) {
        self.data.extend_from_slice(&d.to_be_bytes());
    }
    pub fn u64(&mut self, d: u64) {
        self.data.extend_from_slice(&d.to_be_bytes());
    }

    /// Varint in shortest form. 2^30 and above is undefined in MLS; structures we write never get
    /// that big.
    pub fn varint(&mut self, d: usize) {
        match d {
            0..=63 => self.u8(d as u8),
            64..=16383 => self.u16(0x4000 | d as u16),
            16384..=0x3fff_ffff => self.u32(0x8000_0000 | d as u32),
            _ => panic!("varint limit exceeded: {d}"),
        }
    }

    pub fn opaque(&mut self, b: &[u8]) {
        self.varint(b.len());
        self.data.extend_from_slice(b);
    }

    /// `T x<V>`: writes the body separately and puts its length in front.
    pub fn sub(&mut self, f: impl FnOnce(&mut Writer)) {
        let mut inner = Writer::default();
        f(&mut inner);
        self.opaque(&inner.data);
    }
}

/// A structure that can be written and read in the TLS presentation language.
pub trait Tls: Sized {
    fn encode(&self, w: &mut Writer);
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self>;

    /// The whole slice must be exactly this structure.
    fn from_bytes(b: &[u8]) -> TlsResult<Self> {
        let mut r = Reader::new(b);
        let d = Self::decode(&mut r)?;
        r.expect_end()?;
        Ok(d)
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::default();
        self.encode(&mut w);
        w.data
    }
}

impl Tls for u8 {
    fn encode(&self, w: &mut Writer) {
        w.u8(*self)
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        r.u8()
    }
}

impl Tls for u16 {
    fn encode(&self, w: &mut Writer) {
        w.u16(*self)
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        r.u16()
    }
}

impl Tls for u32 {
    fn encode(&self, w: &mut Writer) {
        w.u32(*self)
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        r.u32()
    }
}

impl Tls for u64 {
    fn encode(&self, w: &mut Writer) {
        w.u64(*self)
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        r.u64()
    }
}

/// `T x<V>`. `Vec<u8>` = `opaque x<V>` (same byte layout).
impl<T: Tls> Tls for Vec<T> {
    fn encode(&self, w: &mut Writer) {
        w.sub(|inner| self.iter().for_each(|t| t.encode(inner)));
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let mut inner = r.sub()?;
        let mut v = Vec::new();
        while inner.remaining() > 0 {
            v.push(T::decode(&mut inner)?);
        }
        Ok(v)
    }
}

/// `optional<T>`.
impl<T: Tls> Tls for Option<T> {
    fn encode(&self, w: &mut Writer) {
        match self {
            None => w.u8(0),
            Some(t) => {
                w.u8(1);
                t.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u8()? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(r)?)),
            d => Err(Error::Unsupported {
                field: "optional",
                value: u64::from(d),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_varint(d: usize) -> Vec<u8> {
        let mut w = Writer::default();
        w.varint(d);
        w.data
    }

    #[test]
    fn varint_rfc9420_examples() {
        // The examples in RFC 9420 §2.1.2, Table 2.
        assert_eq!(write_varint(37), [0x25]);
        assert_eq!(write_varint(15_293), [0x7b, 0xbd]);
        assert_eq!(write_varint(494_878_333), [0x9d, 0x7f, 0x3e, 0x7d]);
        for (b, d) in [
            (&[0x25][..], 37),
            (&[0x7b, 0xbd], 15_293),
            (&[0x9d, 0x7f, 0x3e, 0x7d], 494_878_333),
        ] {
            assert_eq!(Reader::new(b).varint().unwrap(), d);
        }
    }

    #[test]
    fn varint_limits_and_errors() {
        for d in [0, 63, 64, 16383, 16384, 0x3fff_ffff] {
            assert_eq!(Reader::new(&write_varint(d)).varint().unwrap(), d);
        }
        assert_eq!(Reader::new(&[0xc0]).varint(), Err(Error::InvalidVarint));
        // The two-byte (non-minimal) form of 37.
        assert_eq!(Reader::new(&[0x40, 0x25]).varint(), Err(Error::NotMinimal));
        assert!(matches!(
            Reader::new(&[0x40]).varint(),
            Err(Error::Eof { .. })
        ));
    }

    #[test]
    fn vector_optional_round_trip() {
        let v: Vec<u16> = vec![1, 2, 0xffff];
        assert_eq!(v.to_bytes(), [6, 0, 1, 0, 2, 0xff, 0xff]);
        assert_eq!(Vec::<u16>::from_bytes(&v.to_bytes()).unwrap(), v);

        let o: Option<Vec<u8>> = Some(vec![9, 9]);
        assert_eq!(o.to_bytes(), [1, 2, 9, 9]);
        assert_eq!(Option::<Vec<u8>>::from_bytes(&[0]).unwrap(), None);
        assert_eq!(
            Vec::<u8>::from_bytes(&[1, 5, 6]),
            Err(Error::TrailingBytes(1))
        );
    }
}
