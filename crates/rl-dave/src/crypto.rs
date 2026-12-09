//! MLS crypto basics, cipher suite 2 (RFC 9420 §5): hash, MAC, KDF, `ExpandWithLabel`,
//! `DeriveSecret`, `DeriveTreeSecret`, `RefHash`, `SignWithLabel`/`VerifyWithLabel` (ECDSA
//! P-256 + SHA-256, DER signature) and `EncryptWithLabel`/`DecryptWithLabel` (HPKE base).
//!
//! MLS labels differ from HPKE labels: MLS uses TLS structures with the `"MLS 1.0 "` prefix.

use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, Signature, SigningKey, VerifyingKey};
use rand_core::OsRng;
use sha2::{Digest, Sha256};

use crate::hpke::{self, HpkeError};
use crate::tls::Writer;

/// Hash length (Nh).
pub const NH: usize = 32;
const PREFIX: &[u8] = b"MLS 1.0 ";

pub fn hash(data: &[u8]) -> [u8; NH] {
    Sha256::digest(data).into()
}

pub fn mac(key: &[u8], data: &[u8]) -> [u8; NH] {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key");
    m.update(data);
    m.finalize().into_bytes().into()
}

/// KDF.Extract(salt, ikm).
pub fn extract(salt: &[u8], ikm: &[u8]) -> [u8; NH] {
    Hkdf::<Sha256>::extract(Some(salt), ikm).0.into()
}

/// KDF.Expand(prk, info, L): RFC 5869 HKDF-Expand with HMAC-SHA256.
///
/// The `hkdf` crate's `from_prk` rejects a PRK shorter than 32 bytes, while DAVE's frame key
/// ratchet starts from a 16-byte exporter output. Since HMAC accepts any key size, the expansion
/// is done by hand here (the output equals `hkdf`'s for PRK ≥ 32 bytes).
pub fn expand(prk: &[u8], info: &[u8], n: usize) -> Vec<u8> {
    assert!(n <= 255 * NH, "HKDF-SHA256 output limit exceeded");
    let mut out = Vec::with_capacity(n);
    let mut prev: Vec<u8> = Vec::new();
    let mut counter: u8 = 0;
    while out.len() < n {
        counter += 1;
        let mut m = Hmac::<Sha256>::new_from_slice(prk).expect("HMAC accepts any key");
        m.update(&prev);
        m.update(info);
        m.update(&[counter]);
        prev = m.finalize().into_bytes().to_vec();
        out.extend_from_slice(&prev);
    }
    out.truncate(n);
    out
}

fn label(l: &[u8]) -> Vec<u8> {
    let mut v = PREFIX.to_vec();
    v.extend_from_slice(l);
    v
}

/// ExpandWithLabel(secret, label, context, length).
pub fn expand_with_label(secret: &[u8], l: &[u8], context: &[u8], n: usize) -> Vec<u8> {
    let mut w = Writer::default();
    w.u16(n as u16);
    w.opaque(&label(l));
    w.opaque(context);
    expand(secret, &w.data, n)
}

/// DeriveSecret(secret, label).
pub fn derive_secret(secret: &[u8], l: &[u8]) -> [u8; NH] {
    expand_with_label(secret, l, b"", NH).try_into().unwrap()
}

/// DeriveTreeSecret(secret, label, generation, length).
pub fn derive_tree_secret(secret: &[u8], l: &[u8], generation: u32, n: usize) -> Vec<u8> {
    expand_with_label(secret, l, &generation.to_be_bytes(), n)
}

/// RefHash(label, value) = Hash(RefHashInput { label<V>, value<V> }). The label is used as is
/// (e.g. "MLS 1.0 KeyPackage Reference").
pub fn ref_hash(l: &[u8], value: &[u8]) -> [u8; NH] {
    let mut w = Writer::default();
    w.opaque(l);
    w.opaque(value);
    hash(&w.data)
}

/// KeyPackageRef = RefHash("MLS 1.0 KeyPackage Reference", KeyPackage).
pub fn key_package_ref(key_package: &[u8]) -> [u8; NH] {
    ref_hash(b"MLS 1.0 KeyPackage Reference", key_package)
}

/// ProposalRef = RefHash("MLS 1.0 Proposal Reference", AuthenticatedContent).
pub fn proposal_ref(authenticated_content: &[u8]) -> [u8; NH] {
    ref_hash(b"MLS 1.0 Proposal Reference", authenticated_content)
}

fn sign_content(l: &[u8], content: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.opaque(&label(l));
    w.opaque(content);
    w.data
}

/// Signature key pair: (private 32 bytes, public 65 bytes SEC1).
pub fn generate_signature_key() -> ([u8; 32], Vec<u8>) {
    let sk = SigningKey::random(&mut OsRng);
    let pk = sk
        .verifying_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    (sk.to_bytes().into(), pk)
}

/// SignWithLabel → DER-encoded ECDSA signature.
pub fn sign_with_label(private: &[u8], l: &[u8], content: &[u8]) -> Result<Vec<u8>, HpkeError> {
    let sk = SigningKey::from_slice(private).map_err(|_| HpkeError::InvalidKey)?;
    let signature: Signature = sk.sign(&sign_content(l, content));
    Ok(signature.to_der().as_bytes().to_vec())
}

/// VerifyWithLabel. Public key SEC1, signature DER.
pub fn verify_with_label(public: &[u8], l: &[u8], content: &[u8], signature: &[u8]) -> bool {
    let Ok(vk) = VerifyingKey::from_sec1_bytes(public) else {
        return false;
    };
    let Ok(der) = DerSignature::try_from(signature) else {
        return false;
    };
    let Ok(signature) = Signature::from_der(der.as_bytes()) else {
        return false;
    };
    vk.verify(&sign_content(l, content), &signature).is_ok()
}

fn encrypt_context(l: &[u8], context: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.opaque(&label(l));
    w.opaque(context);
    w.data
}

/// EncryptWithLabel → (kem_output, ciphertext).
pub fn encrypt_with_label(
    public: &[u8],
    l: &[u8],
    context: &[u8],
    plaintext: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), HpkeError> {
    hpke::seal_base(public, &encrypt_context(l, context), b"", plaintext)
}

/// DecryptWithLabel.
pub fn decrypt_with_label(
    private: &[u8],
    l: &[u8],
    context: &[u8],
    kem_output: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, HpkeError> {
    hpke::open_base(
        kem_output,
        private,
        &encrypt_context(l, context),
        b"",
        ciphertext,
    )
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
        let v: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/crypto-basics.json")).unwrap();
        v.into_iter().next().unwrap()
    }

    #[test]
    fn mls_crypto_basics_vectors() {
        let v = vector();

        let r = &v["ref_hash"];
        assert_eq!(
            ref_hash(r["label"].as_str().unwrap().as_bytes(), &h(&r["value"])).to_vec(),
            h(&r["out"])
        );

        let e = &v["expand_with_label"];
        assert_eq!(
            expand_with_label(
                &h(&e["secret"]),
                e["label"].as_str().unwrap().as_bytes(),
                &h(&e["context"]),
                e["length"].as_u64().unwrap() as usize
            ),
            h(&e["out"])
        );

        let d = &v["derive_secret"];
        assert_eq!(
            derive_secret(&h(&d["secret"]), d["label"].as_str().unwrap().as_bytes()).to_vec(),
            h(&d["out"])
        );

        let t = &v["derive_tree_secret"];
        assert_eq!(
            derive_tree_secret(
                &h(&t["secret"]),
                t["label"].as_str().unwrap().as_bytes(),
                t["generation"].as_u64().unwrap() as u32,
                t["length"].as_u64().unwrap() as usize
            ),
            h(&t["out"])
        );

        // ECDSA may be randomized, so the vector is only verified; our own signature round-trips.
        let s = &v["sign_with_label"];
        let l = s["label"].as_str().unwrap().as_bytes();
        assert!(verify_with_label(
            &h(&s["pub"]),
            l,
            &h(&s["content"]),
            &h(&s["signature"])
        ));
        let signature = sign_with_label(&h(&s["priv"]), l, &h(&s["content"])).unwrap();
        assert!(verify_with_label(
            &h(&s["pub"]),
            l,
            &h(&s["content"]),
            &signature
        ));
        assert!(!verify_with_label(
            &h(&s["pub"]),
            b"other",
            &h(&s["content"]),
            &signature
        ));

        let c = &v["encrypt_with_label"];
        let l = c["label"].as_str().unwrap().as_bytes();
        assert_eq!(
            decrypt_with_label(
                &h(&c["priv"]),
                l,
                &h(&c["context"]),
                &h(&c["kem_output"]),
                &h(&c["ciphertext"])
            )
            .unwrap(),
            h(&c["plaintext"])
        );
        let (kem, ct) = encrypt_with_label(&h(&c["pub"]), l, &h(&c["context"]), b"x").unwrap();
        assert_eq!(
            decrypt_with_label(&h(&c["priv"]), l, &h(&c["context"]), &kem, &ct).unwrap(),
            b"x"
        );
    }
}
