//! DAVE frame encryption (daveprotocol.com, "Protocol Frame Format" and "Sender Key Derivation").
//!
//! - The sender's base secret: `MLS-Exporter("Discord Secure Frames v0", user_id u64 LE, 16)`
//!   ([`crate::group::Group::frame_base_key`]).
//! - Key ratchet (like the RFC 9420 §9.1 sender ratchet): for generation `g`
//!   `key = DeriveTreeSecret(secret, "key", g, 16)`, `secret' = DeriveTreeSecret(secret, "secret", g, 32)`.
//! - Generation = the top byte of the 32-bit truncated nonce (`nonce >> 24`).
//! - The AES-128-GCM nonce is 12 bytes: first 8 bytes zero, last 4 bytes the truncated nonce (LE).
//! - The tag is truncated to 8 bytes. AAD = the concatenation of the unencrypted ranges (none for
//!   Opus).
//! - Frame trailer: `[ciphertext][tag 8][ULEB128 nonce][ULEB128 range pairs][size 1][0xFA 0xFA]`;
//!   size is the byte count of everything except the ciphertext (tag..magic).
//! - For Opus the frame is fully encrypted; the silence frame that is exactly `F8 FF FE` passes
//!   through unencrypted.
//!
//! Nonce wrap-around after 2^32 frames (~2.7 years at 50 frames/s) is not supported.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};

use crate::crypto;

pub const MAGIC: [u8; 2] = [0xFA, 0xFA];
pub const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];
const TRUNCATED_TAG: usize = 8;
const GENERATION_SHIFT: u32 = 24;
/// Upper bound for the keys of old generations and for seen nonces.
const OLD_GENERATIONS: usize = 4;
const SEEN_NONCES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Not a DAVE frame (magic, size or ULEB128 corrupt).
    NotDaveFrame,
    /// The key of the requested generation has been deleted.
    KeyExpired,
    /// The tag did not match.
    AuthFailed,
    /// The same nonce arrived a second time.
    ReplayedNonce,
    /// The nonce overflowed (2^32 frames).
    NonceOverflow,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for FrameError {}

/// Writes ULEB128.
pub fn write_uleb128(mut d: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (d & 0x7f) as u8;
        d >>= 7;
        if d == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Reads ULEB128: (value, bytes read). Error if it exceeds 10 bytes or the data runs out.
pub fn read_uleb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut d: u64 = 0;
    for (i, &b) in data.iter().enumerate().take(10) {
        d |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((d, i + 1));
        }
    }
    None
}

/// The key ratchet of one sender.
pub struct KeyRatchet {
    next_secret: Vec<u8>,
    next_generation: u32,
    cache: BTreeMap<u32, [u8; 16]>,
}

impl KeyRatchet {
    pub fn new(base: &[u8]) -> Self {
        KeyRatchet {
            next_secret: base.to_vec(),
            next_generation: 0,
            cache: BTreeMap::new(),
        }
    }

    /// The key of a generation; advances the ratchet if needed. A generation left behind and
    /// deleted is an error.
    pub fn key(&mut self, generation: u32) -> Result<[u8; 16], FrameError> {
        if let Some(a) = self.cache.get(&generation) {
            return Ok(*a);
        }
        if generation < self.next_generation {
            return Err(FrameError::KeyExpired);
        }
        while self.next_generation <= generation {
            let g = self.next_generation;
            let key: [u8; 16] = crypto::derive_tree_secret(&self.next_secret, b"key", g, 16)
                .try_into()
                .unwrap();
            self.next_secret = crypto::derive_tree_secret(&self.next_secret, b"secret", g, 32);
            self.cache.insert(g, key);
            self.next_generation += 1;
        }
        while self.cache.len() > OLD_GENERATIONS {
            let first = *self.cache.keys().next().unwrap();
            self.cache.remove(&first);
        }
        Ok(self.cache[&generation])
    }
}

fn full_nonce(truncated: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[8..].copy_from_slice(&truncated.to_le_bytes());
    n
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |f, (x, y)| f | (x ^ y)) == 0
}

/// The side that encrypts our own frames.
pub struct FrameEncryptor {
    ratchet: KeyRatchet,
    nonce: u32,
    /// The cipher of the current generation (a generation lasts 2^24 frames, so its key schedule
    /// is not worked out again for every frame).
    cipher: Option<(u32, Aes128Gcm)>,
}

/// Longest trailer of an Opus frame: tag, ULEB128 nonce (at most 5 bytes for a u32), size, magic.
const MAX_OPUS_TRAILER: usize = TRUNCATED_TAG + 5 + 1 + MAGIC.len();

impl FrameEncryptor {
    pub fn new(base: &[u8]) -> Self {
        FrameEncryptor {
            ratchet: KeyRatchet::new(base),
            nonce: 0,
            cipher: None,
        }
    }

    /// Encrypts an Opus frame (fully encrypted). The silence frame is returned as is.
    pub fn encrypt_opus(&mut self, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
        if frame == SILENCE {
            return Ok(frame.to_vec());
        }
        self.nonce = self.nonce.checked_add(1).ok_or(FrameError::NonceOverflow)?;
        let generation = self.nonce >> GENERATION_SHIFT;
        if self.cipher.as_ref().is_none_or(|(g, _)| *g != generation) {
            let key = self.ratchet.key(generation)?;
            self.cipher = Some((generation, Aes128Gcm::new_from_slice(&key).unwrap()));
        }
        let (_, cipher) = self.cipher.as_ref().expect("set above");
        // Room for the trailer up front: no second allocation when it is added.
        let mut out = Vec::with_capacity(frame.len() + MAX_OPUS_TRAILER);
        out.extend_from_slice(frame);
        let tag = cipher
            .encrypt_in_place_detached(Nonce::from_slice(&full_nonce(self.nonce)), b"", &mut out)
            .map_err(|_| FrameError::AuthFailed)?;
        let trailer_start = out.len();
        out.extend_from_slice(&tag[..TRUNCATED_TAG]);
        write_uleb128(u64::from(self.nonce), &mut out);
        // No range pairs (Opus is fully encrypted).
        let size = out.len() - trailer_start + 1 + MAGIC.len();
        out.push(size as u8);
        out.extend_from_slice(&MAGIC);
        Ok(out)
    }
}

/// The side that decrypts one sender's frames.
pub struct FrameDecryptor {
    ratchet: KeyRatchet,
    seen: VecDeque<u32>,
}

/// A parsed frame trailer.
struct Trailer {
    /// Length of the part before the tag (ciphertext + unencrypted ranges).
    body: usize,
    tag: [u8; TRUNCATED_TAG],
    nonce: u32,
    /// (start, length) unencrypted ranges.
    ranges: Vec<(usize, usize)>,
}

fn parse_trailer(frame: &[u8]) -> Option<Trailer> {
    let n = frame.len();
    if n < TRUNCATED_TAG + 1 + 1 + MAGIC.len() || frame[n - 2..] != MAGIC {
        return None;
    }
    let size = frame[n - 3] as usize;
    if size < TRUNCATED_TAG + 1 + 1 + MAGIC.len() || size > n {
        return None;
    }
    let body = n - size;
    let trailer = &frame[body..n - 3];
    let tag: [u8; TRUNCATED_TAG] = trailer[..TRUNCATED_TAG].try_into().ok()?;
    let mut pos = TRUNCATED_TAG;
    let (nonce, k) = read_uleb128(&trailer[pos..])?;
    pos += k;
    let nonce = u32::try_from(nonce).ok()?;
    let mut ranges = Vec::new();
    let mut end = 0usize;
    while pos < trailer.len() {
        let (start, k1) = read_uleb128(&trailer[pos..])?;
        pos += k1;
        let (len, k2) = read_uleb128(&trailer[pos..])?;
        pos += k2;
        let (start, len) = (start as usize, len as usize);
        // Must be ordered, non-overlapping and within the body.
        if start < end || start.checked_add(len)? > body {
            return None;
        }
        end = start + len;
        ranges.push((start, len));
    }
    if pos != trailer.len() {
        return None;
    }
    Some(Trailer {
        body,
        tag,
        nonce,
        ranges,
    })
}

impl FrameDecryptor {
    pub fn new(base: &[u8]) -> Self {
        FrameDecryptor {
            ratchet: KeyRatchet::new(base),
            seen: VecDeque::new(),
        }
    }

    /// Decrypts a DAVE frame. The silence frame is returned as is.
    pub fn decrypt(&mut self, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
        if frame == SILENCE {
            return Ok(frame.to_vec());
        }
        let t = parse_trailer(frame).ok_or(FrameError::NotDaveFrame)?;
        if self.seen.contains(&t.nonce) {
            return Err(FrameError::ReplayedNonce);
        }
        let key = self.ratchet.key(t.nonce >> GENERATION_SHIFT)?;

        // Split the body into encrypted and plain parts; AAD = concatenation of the plain ranges.
        let body = &frame[..t.body];
        let mut aad = Vec::new();
        let mut ciphertext = Vec::new();
        let mut i = 0;
        for &(start, len) in &t.ranges {
            ciphertext.extend_from_slice(&body[i..start]);
            aad.extend_from_slice(&body[start..start + len]);
            i = start + len;
        }
        ciphertext.extend_from_slice(&body[i..]);

        // CTR is symmetric: "encrypting" the ciphertext with the same key stream gives the
        // plaintext; then we re-encrypt the plaintext to compute the full tag and compare the
        // first 8 bytes.
        let aes = Aes128Gcm::new_from_slice(&key).unwrap();
        let nonce = full_nonce(t.nonce);
        let mut plain = ciphertext.clone();
        let _ = aes
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut plain)
            .map_err(|_| FrameError::AuthFailed)?;
        let mut again = plain.clone();
        let tag = aes
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut again)
            .map_err(|_| FrameError::AuthFailed)?;
        if !constant_time_eq(&tag[..TRUNCATED_TAG], &t.tag) {
            return Err(FrameError::AuthFailed);
        }

        self.seen.push_back(t.nonce);
        if self.seen.len() > SEEN_NONCES {
            self.seen.pop_front();
        }

        // Rebuild the plaintext in its original order.
        let mut out = Vec::with_capacity(t.body);
        let (mut i, mut j) = (0, 0);
        for &(start, len) in &t.ranges {
            let n = start - i;
            out.extend_from_slice(&plain[j..j + n]);
            j += n;
            out.extend_from_slice(&body[start..start + len]);
            i = start + len;
        }
        out.extend_from_slice(&plain[j..]);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uleb128() {
        for d in [0u64, 1, 127, 128, 300, 16384, u32::MAX as u64] {
            let mut v = Vec::new();
            write_uleb128(d, &mut v);
            assert_eq!(read_uleb128(&v), Some((d, v.len())));
        }
        let mut v = Vec::new();
        write_uleb128(300, &mut v);
        assert_eq!(v, [0xac, 0x02]);
        assert_eq!(read_uleb128(&[0x80]), None);
    }

    #[test]
    fn our_own_frames_round_trip() {
        let base = [7u8; 16];
        let mut s = FrameEncryptor::new(&base);
        let mut c = FrameDecryptor::new(&base);
        for i in 0..20u8 {
            let frame: Vec<u8> = (0..40).map(|k| k ^ i).collect();
            let enc = s.encrypt_opus(&frame).unwrap();
            assert_eq!(enc[enc.len() - 2..], MAGIC);
            assert_eq!(c.decrypt(&enc).unwrap(), frame);
            // The same frame a second time: replay.
            assert_eq!(c.decrypt(&enc), Err(FrameError::ReplayedNonce));
        }
        let mut enc = s.encrypt_opus(b"hello").unwrap();
        enc[0] ^= 1;
        assert_eq!(c.decrypt(&enc), Err(FrameError::AuthFailed));
        assert_eq!(s.encrypt_opus(&SILENCE).unwrap(), SILENCE);
        assert_eq!(c.decrypt(&SILENCE).unwrap(), SILENCE);
        assert_eq!(c.decrypt(b"plain opus"), Err(FrameError::NotDaveFrame));
    }

    /// The cached cipher is replaced when the generation changes, and the trailer fits the room
    /// set aside for it.
    #[test]
    fn frames_across_a_generation_change() {
        let base = [5u8; 16];
        let mut s = FrameEncryptor::new(&base);
        let mut c = FrameDecryptor::new(&base);
        s.nonce = (1 << GENERATION_SHIFT) - 2;
        for i in 0..4u8 {
            let frame = vec![i; 60];
            let enc = s.encrypt_opus(&frame).unwrap();
            assert!(enc.len() <= frame.len() + MAX_OPUS_TRAILER);
            assert_eq!(c.decrypt(&enc).unwrap(), frame);
        }
        assert_eq!(s.cipher.as_ref().map(|(g, _)| *g), Some(1));
    }
}
