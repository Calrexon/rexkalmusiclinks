//! RTP packetization ([C]) and transport encryption ([D]), `aead_aes256_gcm_rtpsize` mode.
//!
//! Packet (same as discord.js, Discord docs "Voice Packet Structure"):
//! `[RTP header 12 bytes][AES-256-GCM(payload) + tag 16][nonce counter 4 bytes BE]`.
//! - Header: `0x80`, PT `0x78` (120, Opus), sequence u16, timestamp u32 (+960 / 20 ms), ssrc u32.
//! - AAD = RTP header (only 12 bytes when there is no extension).
//! - GCM nonce is 12 bytes: first 4 bytes an increasing counter (BE), rest zero; the counter is
//!   appended to the end of the packet.
//! - The counter must never repeat (nonce reuse with the same key breaks GCM): it starts from
//!   zero per session, and overflow at 2^32 is an error.

use aes_gcm::aead::{Aead, AeadInPlace, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};

pub const HEADER_LEN: usize = 12;
/// AES-GCM tag length.
const TAG_LEN: usize = 16;
pub const OPUS_PT: u8 = 0x78;
/// Number of samples of a 20 ms Opus frame at 48 kHz.
pub const FRAME_SAMPLES: u32 = 960;

/// RTP state of a sender.
#[derive(Debug, Clone)]
pub struct RtpState {
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

impl RtpState {
    pub fn new(ssrc: u32, seq: u16, timestamp: u32) -> Self {
        RtpState {
            seq,
            timestamp,
            ssrc,
        }
    }

    /// Current header; afterwards sequence +1, timestamp +`samples`.
    pub fn next_header(&mut self, samples: u32) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0] = 0x80;
        b[1] = OPUS_PT;
        b[2..4].copy_from_slice(&self.seq.to_be_bytes());
        b[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        b[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(samples);
        b
    }

    /// Takes back the last `packets` headers of `samples` each (packets dropped before sending):
    /// the next header continues right after the last one sent.
    pub fn rewind(&mut self, packets: u16, samples: u32) {
        self.seq = self.seq.wrapping_sub(packets);
        self.timestamp = self
            .timestamp
            .wrapping_sub(samples.wrapping_mul(u32::from(packets)));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    NonceOverflow,
    Encryption,
    PacketTooShort,
    AuthFailed,
}

/// `aead_aes256_gcm_rtpsize` cipher.
pub struct TransportCipher {
    aes: Aes256Gcm,
    counter: u32,
}

impl TransportCipher {
    /// `secret_key` (Session Description, 32 bytes).
    pub fn new(key: &[u8; 32]) -> Self {
        TransportCipher {
            aes: Aes256Gcm::new_from_slice(key).expect("32 bytes"),
            counter: 0,
        }
    }

    /// Builds the packet to send over UDP from the RTP header + payload: one buffer, the payload
    /// encrypted in place (no second copy).
    pub fn seal(
        &mut self,
        header: &[u8; HEADER_LEN],
        payload: &[u8],
    ) -> Result<Vec<u8>, TransportError> {
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or(TransportError::NonceOverflow)?;
        let counter = self.counter;
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&counter.to_be_bytes());
        let mut p = Vec::with_capacity(HEADER_LEN + payload.len() + TAG_LEN + 4);
        p.extend_from_slice(header);
        p.extend_from_slice(payload);
        let tag = self
            .aes
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), header, &mut p[HEADER_LEN..])
            .map_err(|_| TransportError::Encryption)?;
        p.extend_from_slice(&tag);
        p.extend_from_slice(&counter.to_be_bytes());
        Ok(p)
    }
}

/// Opens the payload of a packet without extension (incoming audio, M5+; used in tests for now).
pub fn open(key: &[u8; 32], packet: &[u8]) -> Result<Vec<u8>, TransportError> {
    if packet.len() < HEADER_LEN + 16 + 4 {
        return Err(TransportError::PacketTooShort);
    }
    let (header, rest) = packet.split_at(HEADER_LEN);
    let (encrypted, counter) = rest.split_at(rest.len() - 4);
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(counter);
    Aes256Gcm::new_from_slice(key)
        .unwrap()
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: encrypted,
                aad: header,
            },
        )
        .map_err(|_| TransportError::AuthFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_advances() {
        let mut r = RtpState::new(0x01020304, 0xFFFF, 100);
        let b = r.next_header(FRAME_SAMPLES);
        assert_eq!(b, [0x80, 0x78, 0xFF, 0xFF, 0, 0, 0, 100, 1, 2, 3, 4]);
        let b = r.next_header(FRAME_SAMPLES);
        assert_eq!(&b[2..8], &[0, 0, 0, 0, 0x04, 0x24]); // sequence wraps, timestamp +960
    }

    #[test]
    fn rewind_continues_after_the_last_sent() {
        let mut r = RtpState::new(1, 0xFFFE, 0);
        let sent = r.next_header(FRAME_SAMPLES);
        for _ in 0..3 {
            r.next_header(FRAME_SAMPLES); // queued, then dropped
        }
        r.rewind(3, FRAME_SAMPLES);
        let next = r.next_header(FRAME_SAMPLES);
        assert_eq!(&sent[2..4], &[0xFF, 0xFE]);
        assert_eq!(&next[2..8], &[0xFF, 0xFF, 0, 0, 0x03, 0xC0]); // seq +1, timestamp +960
        // Across the wrap: back over zero.
        let mut r = RtpState::new(1, 1, 100);
        r.rewind(2, FRAME_SAMPLES);
        assert_eq!(r.seq, 0xFFFF);
        assert_eq!(r.timestamp, 100u32.wrapping_sub(1920));
    }

    #[test]
    fn packet_round_trip_and_counter() {
        let key = [9u8; 32];
        let mut s = TransportCipher::new(&key);
        let mut r = RtpState::new(7, 0, 0);
        for i in 1..=3u32 {
            let p = s.seal(&r.next_header(FRAME_SAMPLES), b"opus").unwrap();
            assert_eq!(p.len(), 12 + 4 + 16 + 4);
            assert_eq!(
                &p[p.len() - 4..],
                &i.to_be_bytes(),
                "counter at the end, BE"
            );
            assert_eq!(open(&key, &p).unwrap(), b"opus");
            let mut corrupt = p.clone();
            corrupt[3] ^= 1; // header is in the AAD
            assert_eq!(open(&key, &corrupt), Err(TransportError::AuthFailed));
        }
    }

    /// Sealing in place gives the same bytes as encrypting into a separate buffer.
    #[test]
    fn in_place_matches_separate_buffer() {
        let key = [3u8; 32];
        let mut s = TransportCipher::new(&key);
        let header = RtpState::new(1, 2, 3).next_header(FRAME_SAMPLES);
        let payload: Vec<u8> = (0..200u8).collect();
        let p = s.seal(&header, &payload).unwrap();
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&1u32.to_be_bytes());
        let separate = Aes256Gcm::new_from_slice(&key)
            .unwrap()
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &payload,
                    aad: &header,
                },
            )
            .unwrap();
        assert_eq!(&p[..HEADER_LEN], &header);
        assert_eq!(&p[HEADER_LEN..p.len() - 4], &separate[..]);
    }
}
