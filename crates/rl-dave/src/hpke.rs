//! HPKE (RFC 9180), only DAVE's single cipher suite and the **base** mode MLS uses:
//! DHKEM(P-256, HKDF-SHA256) `0x0010` + HKDF-SHA256 `0x0001` + AES-128-GCM `0x0001`.
//!
//! The flow (KEM, key schedule, nonce counter, export, DeriveKeyPair) is our own code; curve
//! arithmetic, HKDF and AEAD come from RustCrypto (decision §0). Section numbers refer to RFC 9180.
//! Verification: RFC 9180 Appendix A.3.1 vectors (`tests/data/hpke_p256_base.json`).

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use rand_core::{OsRng, RngCore};
use sha2::Sha256;

/// KEM shared secret, AEAD key, nonce and hash lengths (§7.1, §7.3).
pub const NSECRET: usize = 32;
pub const NENC: usize = 65;
pub const NPK: usize = 65;
pub const NSK: usize = 32;
pub const NK: usize = 16;
pub const NN: usize = 12;
pub const NH: usize = 32;

const KEM_ID: u16 = 0x0010;
const KDF_ID: u16 = 0x0001;
const AEAD_ID: u16 = 0x0001;
const MODE_BASE: u8 = 0x00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HpkeError {
    /// The public or private key is not a valid P-256 value.
    InvalidKey,
    /// DeriveKeyPair found no valid key in 256 candidates (§7.1.3; does not happen in practice).
    DeriveKeyPairFailed,
    /// AEAD authentication failed (wrong key, corrupt data or AAD).
    AuthFailed,
    /// The message counter overflowed (§5.2).
    SequenceOverflow,
}

impl fmt::Display for HpkeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HpkeError::InvalidKey => "invalid P-256 key",
            HpkeError::DeriveKeyPairFailed => "could not derive key pair",
            HpkeError::AuthFailed => "HPKE ciphertext could not be authenticated",
            HpkeError::SequenceOverflow => "HPKE message counter overflowed",
        })
    }
}

impl std::error::Error for HpkeError {}

pub type HpkeResult<T> = Result<T, HpkeError>;

fn kem_suite_id() -> Vec<u8> {
    let mut s = b"KEM".to_vec();
    s.extend_from_slice(&KEM_ID.to_be_bytes());
    s
}

fn hpke_suite_id() -> Vec<u8> {
    let mut s = b"HPKE".to_vec();
    s.extend_from_slice(&KEM_ID.to_be_bytes());
    s.extend_from_slice(&KDF_ID.to_be_bytes());
    s.extend_from_slice(&AEAD_ID.to_be_bytes());
    s
}

/// §4 LabeledExtract(salt, label, ikm).
fn labeled_extract(suite: &[u8], salt: &[u8], label: &[u8], ikm: &[u8]) -> [u8; NH] {
    let mut input = b"HPKE-v1".to_vec();
    input.extend_from_slice(suite);
    input.extend_from_slice(label);
    input.extend_from_slice(ikm);
    let (prk, _) = Hkdf::<Sha256>::extract(Some(salt), &input);
    prk.into()
}

/// §4 LabeledExpand(prk, label, info, L).
fn labeled_expand(suite: &[u8], prk: &[u8; NH], label: &[u8], info: &[u8], n: usize) -> Vec<u8> {
    let mut input = (n as u16).to_be_bytes().to_vec();
    input.extend_from_slice(b"HPKE-v1");
    input.extend_from_slice(suite);
    input.extend_from_slice(label);
    input.extend_from_slice(info);
    let hk = Hkdf::<Sha256>::from_prk(prk).expect("PRK length is NH");
    let mut out = vec![0u8; n];
    hk.expand(&input, &mut out)
        .expect("HKDF-SHA256 output does not exceed 255*32 bytes");
    out
}

fn decode_public_key(pk: &[u8]) -> HpkeResult<PublicKey> {
    if pk.len() != NPK {
        return Err(HpkeError::InvalidKey);
    }
    PublicKey::from_sec1_bytes(pk).map_err(|_| HpkeError::InvalidKey)
}

fn decode_secret_key(sk: &[u8]) -> HpkeResult<SecretKey> {
    SecretKey::from_slice(sk).map_err(|_| HpkeError::InvalidKey)
}

/// SerializePublicKey: uncompressed SEC1 point (65 bytes).
fn serialize_public(pk: &PublicKey) -> Vec<u8> {
    pk.to_encoded_point(false).as_bytes().to_vec()
}

/// Public key from a private key (65 bytes).
pub fn public_key(sk: &[u8]) -> HpkeResult<Vec<u8>> {
    Ok(serialize_public(&decode_secret_key(sk)?.public_key()))
}

/// §7.1.3 DeriveKeyPair(ikm) → (private key 32 bytes, public key 65 bytes).
/// MLS derives node keys from path secrets with this.
pub fn derive_key_pair(ikm: &[u8]) -> HpkeResult<([u8; NSK], Vec<u8>)> {
    let suite = kem_suite_id();
    let prk = labeled_extract(&suite, b"", b"dkp_prk", ikm);
    for counter in 0u8..=255 {
        // For P-256 the bitmask is 0xff: no masking. A candidate that is zero or larger than the
        // curve order is rejected; SecretKey::from_slice rejects both.
        let candidate = labeled_expand(&suite, &prk, b"candidate", &[counter], NSK);
        if let Ok(sk) = SecretKey::from_slice(&candidate) {
            let mut b = [0u8; NSK];
            b.copy_from_slice(&candidate);
            return Ok((b, serialize_public(&sk.public_key())));
        }
    }
    Err(HpkeError::DeriveKeyPairFailed)
}

/// GenerateKeyPair: DeriveKeyPair with 32 random input bytes.
pub fn generate_key_pair() -> ([u8; NSK], Vec<u8>) {
    let mut ikm = [0u8; NSK];
    OsRng.fill_bytes(&mut ikm);
    derive_key_pair(&ikm).expect("a key is derived from random input")
}

/// DH: the x coordinate of the shared point (32 bytes).
fn dh(sk: &SecretKey, pk: &PublicKey) -> [u8; 32] {
    let shared = p256::ecdh::diffie_hellman(sk.to_nonzero_scalar(), pk.as_affine());
    let mut b = [0u8; 32];
    b.copy_from_slice(shared.raw_secret_bytes());
    b
}

/// §4.1 ExtractAndExpand.
fn extract_and_expand(dh: &[u8], kem_context: &[u8]) -> [u8; NSECRET] {
    let suite = kem_suite_id();
    let prk = labeled_extract(&suite, b"", b"eae_prk", dh);
    labeled_expand(&suite, &prk, b"shared_secret", kem_context, NSECRET)
        .try_into()
        .unwrap()
}

/// §4.1 Encap; the ephemeral key is derived from `ikm_e` (deterministic for tests).
fn encap_with_ikm(pk_r: &[u8], ikm_e: &[u8]) -> HpkeResult<([u8; NSECRET], Vec<u8>)> {
    let recipient = decode_public_key(pk_r)?;
    let (sk_e, enc) = derive_key_pair(ikm_e)?;
    let shared = dh(&decode_secret_key(&sk_e)?, &recipient);
    let mut context = enc.clone();
    context.extend_from_slice(pk_r);
    Ok((extract_and_expand(&shared, &context), enc))
}

/// §4.1 Decap.
fn decap(enc: &[u8], sk_r: &[u8]) -> HpkeResult<[u8; NSECRET]> {
    let ephemeral = decode_public_key(enc)?;
    let sk = decode_secret_key(sk_r)?;
    let shared = dh(&sk, &ephemeral);
    let mut context = enc.to_vec();
    context.extend_from_slice(&serialize_public(&sk.public_key()));
    Ok(extract_and_expand(&shared, &context))
}

/// Result of the §5.1 key schedule: the encryption context.
pub struct Context {
    key: [u8; NK],
    base_nonce: [u8; NN],
    exporter_secret: [u8; NH],
    seq: u64,
}

impl Context {
    /// §5.1 KeySchedule, base mode (no PSK).
    fn key_schedule(shared: &[u8; NSECRET], info: &[u8]) -> Self {
        let suite = hpke_suite_id();
        let psk_id_hash = labeled_extract(&suite, b"", b"psk_id_hash", b"");
        let info_hash = labeled_extract(&suite, b"", b"info_hash", info);
        let mut ksc = vec![MODE_BASE];
        ksc.extend_from_slice(&psk_id_hash);
        ksc.extend_from_slice(&info_hash);
        let secret = labeled_extract(&suite, shared, b"secret", b"");
        Context {
            key: labeled_expand(&suite, &secret, b"key", &ksc, NK)
                .try_into()
                .unwrap(),
            base_nonce: labeled_expand(&suite, &secret, b"base_nonce", &ksc, NN)
                .try_into()
                .unwrap(),
            exporter_secret: labeled_expand(&suite, &secret, b"exp", &ksc, NH)
                .try_into()
                .unwrap(),
            seq: 0,
        }
    }

    /// §5.2 ComputeNonce: base nonce XOR counter (big-endian, right-aligned).
    fn nonce(&self) -> [u8; NN] {
        let mut n = self.base_nonce;
        for (i, b) in self.seq.to_be_bytes().iter().enumerate() {
            n[NN - 8 + i] ^= b;
        }
        n
    }

    fn increment_seq(&mut self) -> HpkeResult<()> {
        self.seq = self.seq.checked_add(1).ok_or(HpkeError::SequenceOverflow)?;
        Ok(())
    }

    fn aead(&self) -> Aes128Gcm {
        Aes128Gcm::new_from_slice(&self.key).expect("NK = 16")
    }

    /// §5.2 Seal.
    pub fn seal(&mut self, aad: &[u8], plaintext: &[u8]) -> HpkeResult<Vec<u8>> {
        let s = self
            .aead()
            .encrypt(
                Nonce::from_slice(&self.nonce()),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| HpkeError::AuthFailed)?;
        self.increment_seq()?;
        Ok(s)
    }

    /// §5.2 Open.
    pub fn open(&mut self, aad: &[u8], ciphertext: &[u8]) -> HpkeResult<Vec<u8>> {
        let a = self
            .aead()
            .decrypt(
                Nonce::from_slice(&self.nonce()),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| HpkeError::AuthFailed)?;
        self.increment_seq()?;
        Ok(a)
    }

    /// §5.3 Export(exporter_context, L).
    pub fn export(&self, context: &[u8], n: usize) -> Vec<u8> {
        labeled_expand(&hpke_suite_id(), &self.exporter_secret, b"sec", context, n)
    }
}

/// §5.1.1 SetupBaseS → (enc, context).
pub fn setup_base_s(pk_r: &[u8], info: &[u8]) -> HpkeResult<(Vec<u8>, Context)> {
    let mut ikm = [0u8; NSK];
    OsRng.fill_bytes(&mut ikm);
    setup_base_s_with_ikm(pk_r, info, &ikm)
}

fn setup_base_s_with_ikm(pk_r: &[u8], info: &[u8], ikm_e: &[u8]) -> HpkeResult<(Vec<u8>, Context)> {
    let (shared, enc) = encap_with_ikm(pk_r, ikm_e)?;
    Ok((enc, Context::key_schedule(&shared, info)))
}

/// §5.1.1 SetupBaseR.
pub fn setup_base_r(enc: &[u8], sk_r: &[u8], info: &[u8]) -> HpkeResult<Context> {
    Ok(Context::key_schedule(&decap(enc, sk_r)?, info))
}

/// §6.1 SealBase (single shot) → (enc, ciphertext).
pub fn seal_base(
    pk_r: &[u8],
    info: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> HpkeResult<(Vec<u8>, Vec<u8>)> {
    let (enc, mut c) = setup_base_s(pk_r, info)?;
    Ok((enc, c.seal(aad, plaintext)?))
}

/// §6.1 OpenBase (single shot).
pub fn open_base(
    enc: &[u8],
    sk_r: &[u8],
    info: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> HpkeResult<Vec<u8>> {
    setup_base_r(enc, sk_r, info)?.open(aad, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn h(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn vector() -> Value {
        serde_json::from_str(include_str!("../tests/data/hpke_p256_base.json")).unwrap()
    }

    #[test]
    fn rfc9180_derive_key_pair_and_kem() {
        let v = vector();
        let (sk_r, pk_r) = derive_key_pair(&h(&v["ikmR"])).unwrap();
        assert_eq!(sk_r.to_vec(), h(&v["skRm"]));
        assert_eq!(pk_r, h(&v["pkRm"]));
        let (sk_e, pk_e) = derive_key_pair(&h(&v["ikmE"])).unwrap();
        assert_eq!(sk_e.to_vec(), h(&v["skEm"]));
        assert_eq!(pk_e, h(&v["pkEm"]));

        let (shared, enc) = encap_with_ikm(&pk_r, &h(&v["ikmE"])).unwrap();
        assert_eq!(enc, h(&v["enc"]));
        assert_eq!(shared.to_vec(), h(&v["shared_secret"]));
        assert_eq!(decap(&enc, &sk_r).unwrap(), shared);
    }

    #[test]
    fn rfc9180_key_schedule_encryption_and_export() {
        let v = vector();
        let info = h(&v["info"]);
        let (_, pk_r) = derive_key_pair(&h(&v["ikmR"])).unwrap();
        let (sk_r, _) = derive_key_pair(&h(&v["ikmR"])).unwrap();
        let (enc, mut sender) = setup_base_s_with_ikm(&pk_r, &info, &h(&v["ikmE"])).unwrap();
        let mut receiver = setup_base_r(&enc, &sk_r, &info).unwrap();

        assert_eq!(sender.key.to_vec(), h(&v["key"]));
        assert_eq!(sender.base_nonce.to_vec(), h(&v["base_nonce"]));
        assert_eq!(sender.exporter_secret.to_vec(), h(&v["exporter_secret"]));

        for e in v["encryptions"].as_array().unwrap() {
            // The fixture stores the sequence number under the key "sira".
            let seq = e["sira"].as_u64().unwrap();
            // The vector skips 4..256: move the counter there.
            sender.seq = seq;
            receiver.seq = seq;
            assert_eq!(sender.nonce().to_vec(), h(&e["nonce"]), "seq {seq}");
            let s = sender.seal(&h(&e["aad"]), &h(&e["pt"])).unwrap();
            assert_eq!(s, h(&e["ct"]), "seq {seq}");
            assert_eq!(receiver.open(&h(&e["aad"]), &s).unwrap(), h(&e["pt"]));
        }

        for x in v["exports"].as_array().unwrap() {
            let n = x["L"].as_u64().unwrap() as usize;
            assert_eq!(
                sender.export(&h(&x["exporter_context"]), n),
                h(&x["exported_value"])
            );
        }
    }

    #[test]
    fn single_shot_and_errors() {
        let (sk, pk) = generate_key_pair();
        assert_eq!(public_key(&sk).unwrap(), pk);
        let (enc, s) = seal_base(&pk, b"info", b"aad", b"hello").unwrap();
        assert_eq!(open_base(&enc, &sk, b"info", b"aad", &s).unwrap(), b"hello");
        assert_eq!(
            open_base(&enc, &sk, b"info", b"other", &s),
            Err(HpkeError::AuthFailed)
        );
        assert_eq!(
            open_base(&enc, &sk, b"other", b"aad", &s),
            Err(HpkeError::AuthFailed)
        );
        assert_eq!(
            seal_base(&[4; 65], b"", b"", b"").err(),
            Some(HpkeError::InvalidKey)
        );
    }
}
