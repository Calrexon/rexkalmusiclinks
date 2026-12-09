//! Joining a group with a Welcome (RFC 9420 §12.4.3): GroupSecrets, GroupInfo, decrypting the
//! Welcome, the GroupInfo signature and confirmation tag, verifying the tree and deriving the
//! parent node keys from the path secret.
//!
//! DAVE does not use PSKs: a Welcome containing a PSK is rejected (`psk_secret` = Nh zero bytes).

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};

use crate::crypto::{self, NH};
use crate::hpke;
use crate::key_schedule::{self, EpochSecrets};
use crate::mls::{Extension, GroupContext, KeyPackage, PskId, Welcome};
use crate::ratchet::{Node, RatchetTree, TreeError};
use crate::tls::{self, Reader, Tls, TlsResult, Writer};
use crate::tree;
use crate::treekem::{self, PrivateKeys};

/// GroupInfo extension types.
pub const EXT_RATCHET_TREE: u16 = 2;
pub const EXT_EXTERNAL_PUB: u16 = 4;

/// §12.4.3.1 GroupSecrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSecrets {
    pub joiner: Vec<u8>,
    /// `optional<PathSecret>`; PathSecret = `opaque path_secret<V>`.
    pub path_secret: Option<Vec<u8>>,
    pub psks: Vec<PskId>,
}

impl Tls for GroupSecrets {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.joiner);
        self.path_secret.encode(w);
        self.psks.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(GroupSecrets {
            joiner: r.opaque()?.to_vec(),
            path_secret: Tls::decode(r)?,
            psks: Tls::decode(r)?,
        })
    }
}

/// §12.4.3 GroupInfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupInfo {
    pub group_context: GroupContext,
    pub extensions: Vec<Extension>,
    pub confirmation_tag: Vec<u8>,
    pub signer: u32,
    pub signature: Vec<u8>,
}

impl GroupInfo {
    /// GroupInfoTBS: without the signature.
    pub fn encode_tbs(&self, w: &mut Writer) {
        self.group_context.encode(w);
        self.extensions.encode(w);
        w.opaque(&self.confirmation_tag);
        w.u32(self.signer);
    }

    pub fn extension(&self, kind: u16) -> Option<&[u8]> {
        self.extensions
            .iter()
            .find(|u| u.kind == kind)
            .map(|u| u.data.as_slice())
    }

    pub fn sign(&mut self, signature_private: &[u8]) -> Result<(), hpke::HpkeError> {
        let mut w = Writer::default();
        self.encode_tbs(&mut w);
        self.signature = crypto::sign_with_label(signature_private, b"GroupInfoTBS", &w.data)?;
        Ok(())
    }

    pub fn verify_signature(&self, signer_public: &[u8]) -> bool {
        let mut w = Writer::default();
        self.encode_tbs(&mut w);
        crypto::verify_with_label(signer_public, b"GroupInfoTBS", &w.data, &self.signature)
    }
}

impl Tls for GroupInfo {
    fn encode(&self, w: &mut Writer) {
        self.encode_tbs(w);
        w.opaque(&self.signature);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(GroupInfo {
            group_context: GroupContext::decode(r)?,
            extensions: Tls::decode(r)?,
            confirmation_tag: r.opaque()?.to_vec(),
            signer: r.u32()?,
            signature: r.opaque()?.to_vec(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinError {
    /// The Welcome has no encrypted secret for our key package.
    NotForUs,
    Hpke(hpke::HpkeError),
    Format(tls::Error),
    PskUnsupported,
    GroupInfoDecrypt,
    GroupInfoSignature,
    ConfirmationTag,
    NoTree,
    TreeHash,
    Tree(TreeError),
    /// The tree does not contain the leaf of our key package.
    OurLeafMissing,
    /// The key derived from the path secret differs from the one in the tree.
    PathSecretMismatch,
    CipherSuiteMismatch,
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for JoinError {}

impl From<tls::Error> for JoinError {
    fn from(h: tls::Error) -> Self {
        JoinError::Format(h)
    }
}

impl From<hpke::HpkeError> for JoinError {
    fn from(h: hpke::HpkeError) -> Self {
        JoinError::Hpke(h)
    }
}

/// The GroupInfo encryption key and nonce from the welcome_secret.
fn welcome_key_nonce(welcome_secret: &[u8]) -> ([u8; 16], [u8; 12]) {
    (
        crypto::expand_with_label(welcome_secret, b"key", b"", 16)
            .try_into()
            .unwrap(),
        crypto::expand_with_label(welcome_secret, b"nonce", b"", 12)
            .try_into()
            .unwrap(),
    )
}

/// Encrypts the GroupInfo with the welcome_secret (sender side).
pub fn encrypt_group_info(welcome_secret: &[u8], gi: &GroupInfo) -> Vec<u8> {
    let (k, n) = welcome_key_nonce(welcome_secret);
    Aes128Gcm::new_from_slice(&k)
        .unwrap()
        .encrypt(
            Nonce::from_slice(&n),
            Payload {
                msg: &gi.to_bytes(),
                aad: b"",
            },
        )
        .expect("AES-GCM encryption does not fail")
}

/// Decrypts a Welcome: GroupSecrets and the GroupInfo (signature not yet verified).
pub fn decrypt_welcome(
    w: &Welcome,
    key_package: &KeyPackage,
    init_private: &[u8],
) -> Result<(GroupSecrets, GroupInfo), JoinError> {
    if w.cipher_suite != key_package.cipher_suite {
        return Err(JoinError::CipherSuiteMismatch);
    }
    let ref_ = crypto::key_package_ref(&key_package.to_bytes());
    let ours = w
        .secrets
        .iter()
        .find(|s| s.new_member == ref_)
        .ok_or(JoinError::NotForUs)?;
    let gs_raw = crypto::decrypt_with_label(
        init_private,
        b"Welcome",
        &w.encrypted_group_info,
        &ours.ciphertext.kem_output,
        &ours.ciphertext.ciphertext,
    )?;
    let gs = GroupSecrets::from_bytes(&gs_raw)?;
    if !gs.psks.is_empty() {
        return Err(JoinError::PskUnsupported);
    }
    let welcome_secret =
        crypto::derive_secret(&crypto::extract(&gs.joiner, &[0u8; NH]), b"welcome");
    let (k, n) = welcome_key_nonce(&welcome_secret);
    let gi_raw = Aes128Gcm::new_from_slice(&k)
        .unwrap()
        .decrypt(
            Nonce::from_slice(&n),
            Payload {
                msg: &w.encrypted_group_info,
                aad: b"",
            },
        )
        .map_err(|_| JoinError::GroupInfoDecrypt)?;
    Ok((gs, GroupInfo::from_bytes(&gi_raw)?))
}

/// The result of joining: the state we hold as the group's new member.
#[derive(Debug, Clone)]
pub struct Joined {
    pub tree: RatchetTree,
    pub group_context: GroupContext,
    pub own_leaf: u32,
    pub secrets: EpochSecrets,
    pub interim_transcript_hash: [u8; NH],
    /// Node → HPKE private key (our own leaf + those derived from the path secret).
    pub private_keys: PrivateKeys,
}

/// §12.4.3.1: joins the group with a Welcome. If the tree does not come from outside the Welcome,
/// it is taken from the GroupInfo's `ratchet_tree` extension.
pub fn join(
    w: &Welcome,
    key_package: &KeyPackage,
    init_private: &[u8],
    encryption_private: &[u8],
    external_tree: Option<RatchetTree>,
) -> Result<Joined, JoinError> {
    let (gs, gi) = decrypt_welcome(w, key_package, init_private)?;

    let rtree = match external_tree {
        Some(a) => a,
        None => RatchetTree::from_bytes(gi.extension(EXT_RATCHET_TREE).ok_or(JoinError::NoTree)?)?,
    };
    if rtree.tree_hash()[..] != gi.group_context.tree_hash[..] {
        return Err(JoinError::TreeHash);
    }
    rtree
        .verify(&gi.group_context.group_id)
        .map_err(JoinError::Tree)?;

    let signer = rtree.leaf(gi.signer).ok_or(JoinError::GroupInfoSignature)?;
    if !gi.verify_signature(&signer.signature_key) {
        return Err(JoinError::GroupInfoSignature);
    }

    let own = (0..rtree.leaf_count())
        .find(|&l| rtree.leaf(l) == Some(&key_package.leaf_node))
        .ok_or(JoinError::OurLeafMissing)?;

    let context_b = gi.group_context.to_bytes();
    let secrets = key_schedule::derive_from_joiner(
        &gs.joiner
            .as_slice()
            .try_into()
            .map_err(|_| JoinError::ConfirmationTag)?,
        &[0u8; NH],
        &context_b,
    );
    let expected = key_schedule::confirmation_tag(
        &secrets.confirmation_key,
        &gi.group_context.confirmed_transcript_hash,
    );
    if expected[..] != gi.confirmation_tag[..] {
        return Err(JoinError::ConfirmationTag);
    }

    let mut private = PrivateKeys::new();
    private.insert(tree::leaf_to_node(own), encryption_private.to_vec());
    if let Some(ps) = &gs.path_secret {
        keys_from_path_secret(&rtree, own, gi.signer, ps, &mut private)?;
    }

    Ok(Joined {
        interim_transcript_hash: key_schedule::interim_transcript_hash(
            &gi.group_context.confirmed_transcript_hash,
            &gi.confirmation_tag,
        ),
        tree: rtree,
        group_context: gi.group_context,
        own_leaf: own,
        secrets,
        private_keys: private,
    })
}

/// The path secret belongs to the lowest common ancestor (on the filtered path) of us and the
/// committer; from there up to the root it derives the keys of the non-blank parent nodes and
/// compares them with those in the tree.
fn keys_from_path_secret(
    rtree: &RatchetTree,
    own: u32,
    committer: u32,
    path_secret: &[u8],
    private: &mut PrivateKeys,
) -> Result<(), JoinError> {
    let n = rtree.leaf_count();
    let us = tree::leaf_to_node(own);
    let them = tree::leaf_to_node(committer);
    // Common ancestors dropped from the filtered path (blank) are skipped: the path secret belongs
    // to the first non-blank node on the committer's path that covers us.
    let common = tree::direct_path(them, n)
        .into_iter()
        .find(|&p| {
            let k = tree::level(p);
            let half = (1u32 << k) - 1;
            (p - half..=p + half).contains(&us) && rtree.node(p).is_some()
        })
        .ok_or(JoinError::PathSecretMismatch)?;

    let mut secret = path_secret.to_vec();
    let mut first = true;
    for p in std::iter::once(common).chain(tree::direct_path(common, n)) {
        let Some(Node::Parent(u)) = rtree.node(p) else {
            if first {
                return Err(JoinError::PathSecretMismatch);
            }
            continue;
        };
        if !first {
            secret = crypto::derive_secret(&secret, b"path").to_vec();
        }
        first = false;
        let (sk, pk) = treekem::node_key_pair(&secret);
        if pk != u.encryption_key {
            return Err(JoinError::PathSecretMismatch);
        }
        private.insert(p, sk.to_vec());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mls::MlsMessage;
    use serde_json::Value;

    fn h(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn kp(v: &Value) -> KeyPackage {
        match MlsMessage::from_bytes(&h(&v["key_package"])).unwrap() {
            MlsMessage::KeyPackage(k) => k,
            d => panic!("expected a key package: {d:?}"),
        }
    }

    fn wl(v: &Value) -> Welcome {
        let raw = h(&v["welcome"]);
        let m = MlsMessage::from_bytes(&raw).unwrap();
        assert_eq!(m.to_bytes(), raw);
        match m {
            MlsMessage::Welcome(w) => w,
            d => panic!("expected a welcome: {d:?}"),
        }
    }

    #[test]
    fn mls_welcome_vector() {
        let v: Vec<Value> =
            serde_json::from_str(include_str!("../tests/data/mls/welcome.json")).unwrap();
        let v = &v[0];
        let (gs, gi) = decrypt_welcome(&wl(v), &kp(v), &h(&v["init_priv"])).unwrap();
        assert!(
            gi.verify_signature(&h(&v["signer_pub"])),
            "GroupInfo signature"
        );
        assert_eq!(GroupInfo::from_bytes(&gi.to_bytes()).unwrap(), gi);

        let secrets = key_schedule::derive_from_joiner(
            &gs.joiner.as_slice().try_into().unwrap(),
            &[0u8; NH],
            &gi.group_context.to_bytes(),
        );
        assert_eq!(
            key_schedule::confirmation_tag(
                &secrets.confirmation_key,
                &gi.group_context.confirmed_transcript_hash
            )
            .to_vec(),
            gi.confirmation_tag,
            "confirmation tag"
        );
        // Must not decrypt with a wrong init key.
        assert!(decrypt_welcome(&wl(v), &kp(v), &[7u8; 32]).is_err());
    }

    #[test]
    fn mls_passive_client_welcome_vectors() {
        let vectors: Vec<Value> = serde_json::from_str(include_str!(
            "../tests/data/mls/passive-client-welcome.json"
        ))
        .unwrap();
        let mut joined = 0;
        let mut path_keys = 0;
        for (i, v) in vectors.iter().enumerate() {
            if !v["external_psks"].as_array().unwrap().is_empty() {
                continue; // DAVE does not use PSKs.
            }
            let rtree = v["ratchet_tree"]
                .as_str()
                .map(|_| RatchetTree::from_bytes(&h(&v["ratchet_tree"])).unwrap());
            let k = join(
                &wl(v),
                &kp(v),
                &h(&v["init_priv"]),
                &h(&v["encryption_priv"]),
                rtree,
            )
            .unwrap_or_else(|e| panic!("vector {i}: {e}"));
            assert_eq!(
                k.secrets.epoch_authenticator.to_vec(),
                h(&v["initial_epoch_authenticator"]),
                "vector {i} epoch_authenticator"
            );
            joined += 1;
            // Parent node keys derived from the path secret, besides the leaf.
            path_keys += k.private_keys.len() - 1;
        }
        assert_eq!(joined, 4, "4 PSK-free vectors");
        assert!(path_keys > 0, "the path secret code never ran");
    }
}
