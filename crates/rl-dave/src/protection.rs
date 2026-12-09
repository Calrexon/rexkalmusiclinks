//! MLS message protection and signatures (RFC 9420 §6.1, §6.2, §7.2, §10):
//! PublicMessage signature (`FramedContentTBS`), membership tag (`AuthenticatedContentTBM`),
//! LeafNode and KeyPackage signatures.

use std::fmt;

use crate::crypto;
use crate::mls::{
    FramedContent, GroupContext, KeyPackage, LeafNode, LeafNodeSource, MLS10, PublicMessage,
    Sender, WIRE_PUBLIC_MESSAGE,
};
use crate::tls::{Tls, Writer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionError {
    InvalidSignature,
    InvalidMembershipTag,
    MissingMembershipTag,
    /// A member sender requires the GroupContext.
    GroupContextRequired,
    /// The leaf has an `update`/`commit` source; the signature needs the group ID and leaf index.
    LeafPositionRequired,
    InvalidKey,
}

impl fmt::Display for ProtectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ProtectionError {}

/// §6.1 FramedContentTBS. GroupContext only for `member` and `new_member_commit` senders.
pub fn framed_content_tbs(
    wire_format: u16,
    content: &FramedContent,
    group: Option<&GroupContext>,
) -> Result<Vec<u8>, ProtectionError> {
    let mut w = Writer::default();
    w.u16(MLS10);
    w.u16(wire_format);
    content.encode(&mut w);
    if matches!(content.sender, Sender::Member(_) | Sender::NewMemberCommit) {
        group
            .ok_or(ProtectionError::GroupContextRequired)?
            .encode(&mut w);
    }
    Ok(w.data)
}

/// §6.2 AuthenticatedContentTBM = FramedContentTBS + FramedContentAuthData.
fn membership_input(tbs: &[u8], signature: &[u8], confirmation_tag: Option<&[u8]>) -> Vec<u8> {
    let mut w = Writer::default();
    w.data.extend_from_slice(tbs);
    w.opaque(signature);
    if let Some(e) = confirmation_tag {
        w.opaque(e);
    }
    w.data
}

/// Builds a PublicMessage: signs the content; adds the membership tag if the sender is a member.
/// For a commit, `confirmation_tag` must be given.
pub fn build_public_message(
    content: FramedContent,
    signature_private: &[u8],
    group: Option<&GroupContext>,
    membership_key: Option<&[u8]>,
    confirmation_tag: Option<Vec<u8>>,
) -> Result<PublicMessage, ProtectionError> {
    let tbs = framed_content_tbs(WIRE_PUBLIC_MESSAGE, &content, group)?;
    let signature = crypto::sign_with_label(signature_private, b"FramedContentTBS", &tbs)
        .map_err(|_| ProtectionError::InvalidKey)?;
    let membership_tag = match content.sender {
        Sender::Member(_) => {
            let key = membership_key.ok_or(ProtectionError::MissingMembershipTag)?;
            Some(
                crypto::mac(
                    key,
                    &membership_input(&tbs, &signature, confirmation_tag.as_deref()),
                )
                .to_vec(),
            )
        }
        _ => None,
    };
    Ok(PublicMessage {
        content,
        signature,
        confirmation_tag,
        membership_tag,
    })
}

/// Verifies the signature and (for a member) the membership tag of a PublicMessage.
pub fn verify_public_message(
    m: &PublicMessage,
    signature_public: &[u8],
    group: Option<&GroupContext>,
    membership_key: Option<&[u8]>,
) -> Result<(), ProtectionError> {
    let tbs = framed_content_tbs(WIRE_PUBLIC_MESSAGE, &m.content, group)?;
    if !crypto::verify_with_label(signature_public, b"FramedContentTBS", &tbs, &m.signature) {
        return Err(ProtectionError::InvalidSignature);
    }
    if let Sender::Member(_) = m.content.sender {
        let key = membership_key.ok_or(ProtectionError::MissingMembershipTag)?;
        let expected = crypto::mac(
            key,
            &membership_input(&tbs, &m.signature, m.confirmation_tag.as_deref()),
        );
        if m.membership_tag.as_deref() != Some(&expected[..]) {
            return Err(ProtectionError::InvalidMembershipTag);
        }
    }
    Ok(())
}

/// §7.2 LeafNodeTBS. `position` = (group ID, leaf index): only for an update/commit source.
fn leaf_tbs(leaf: &LeafNode, position: Option<(&[u8], u32)>) -> Result<Vec<u8>, ProtectionError> {
    let mut w = Writer::default();
    leaf.encode_tbs(&mut w);
    match leaf.source {
        LeafNodeSource::KeyPackage { .. } => {}
        _ => {
            let (group, index) = position.ok_or(ProtectionError::LeafPositionRequired)?;
            w.opaque(group);
            w.u32(index);
        }
    }
    Ok(w.data)
}

pub fn sign_leaf(
    leaf: &mut LeafNode,
    signature_private: &[u8],
    position: Option<(&[u8], u32)>,
) -> Result<(), ProtectionError> {
    let tbs = leaf_tbs(leaf, position)?;
    leaf.signature = crypto::sign_with_label(signature_private, b"LeafNodeTBS", &tbs)
        .map_err(|_| ProtectionError::InvalidKey)?;
    Ok(())
}

/// The leaf must be signed with its own `signature_key`.
pub fn verify_leaf(leaf: &LeafNode, position: Option<(&[u8], u32)>) -> Result<(), ProtectionError> {
    let tbs = leaf_tbs(leaf, position)?;
    if crypto::verify_with_label(&leaf.signature_key, b"LeafNodeTBS", &tbs, &leaf.signature) {
        Ok(())
    } else {
        Err(ProtectionError::InvalidSignature)
    }
}

pub fn sign_key_package(
    kp: &mut KeyPackage,
    signature_private: &[u8],
) -> Result<(), ProtectionError> {
    let mut w = Writer::default();
    kp.encode_tbs(&mut w);
    kp.signature = crypto::sign_with_label(signature_private, b"KeyPackageTBS", &w.data)
        .map_err(|_| ProtectionError::InvalidKey)?;
    Ok(())
}

/// The KeyPackage signature (with the leaf's signature key) and the signature of its leaf.
pub fn verify_key_package(kp: &KeyPackage) -> Result<(), ProtectionError> {
    verify_leaf(&kp.leaf_node, None)?;
    let mut w = Writer::default();
    kp.encode_tbs(&mut w);
    if crypto::verify_with_label(
        &kp.leaf_node.signature_key,
        b"KeyPackageTBS",
        &w.data,
        &kp.signature,
    ) {
        Ok(())
    } else {
        Err(ProtectionError::InvalidSignature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mls::{Content, MlsMessage, Proposal, SUITE_P256};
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
            serde_json::from_str(include_str!("../tests/data/mls/message-protection.json"))
                .unwrap();
        v.into_iter().next().unwrap()
    }

    fn group(v: &Value) -> GroupContext {
        GroupContext {
            cipher_suite: SUITE_P256,
            group_id: h(&v["group_id"]),
            epoch: v["epoch"].as_u64().unwrap(),
            tree_hash: h(&v["tree_hash"]),
            confirmed_transcript_hash: h(&v["confirmed_transcript_hash"]),
            extensions: vec![],
        }
    }

    fn public(v: &Value, field: &str) -> PublicMessage {
        let raw = h(&v[field]);
        let m = MlsMessage::from_bytes(&raw).unwrap();
        assert_eq!(m.to_bytes(), raw, "{field} round trip");
        match m {
            MlsMessage::Public(a) => a,
            d => panic!("{field}: expected a PublicMessage: {d:?}"),
        }
    }

    #[test]
    fn mls_message_protection_vectors() {
        let v = vector();
        let g = group(&v);
        let pk = h(&v["signature_pub"]);
        let membership = h(&v["membership_key"]);

        let proposal = public(&v, "proposal_pub");
        verify_public_message(&proposal, &pk, Some(&g), Some(&membership)).unwrap();
        let Content::Proposal(p) = &proposal.content.content else {
            panic!("expected a proposal")
        };
        assert_eq!(p.to_bytes(), h(&v["proposal"]));

        let commit = public(&v, "commit_pub");
        verify_public_message(&commit, &pk, Some(&g), Some(&membership)).unwrap();
        let Content::Commit(c) = &commit.content.content else {
            panic!("expected a commit")
        };
        assert_eq!(c.to_bytes(), h(&v["commit"]));

        // A corrupted membership key and a wrong group context must be rejected.
        assert_eq!(
            verify_public_message(&proposal, &pk, Some(&g), Some(&[0u8; 32])),
            Err(ProtectionError::InvalidMembershipTag)
        );
        let mut other = g.clone();
        other.epoch += 1;
        assert_eq!(
            verify_public_message(&proposal, &pk, Some(&other), Some(&membership)),
            Err(ProtectionError::InvalidSignature)
        );
    }

    #[test]
    fn our_own_signature_round_trip() {
        let v = vector();
        let g = group(&v);
        let membership = h(&v["membership_key"]);
        let content = FramedContent {
            group_id: g.group_id.clone(),
            epoch: g.epoch,
            sender: Sender::Member(1),
            authenticated_data: vec![],
            content: Content::Proposal(Proposal::Remove { leaf: 2 }),
        };
        let m = build_public_message(
            content,
            &h(&v["signature_priv"]),
            Some(&g),
            Some(&membership),
            None,
        )
        .unwrap();
        verify_public_message(&m, &h(&v["signature_pub"]), Some(&g), Some(&membership)).unwrap();
    }
}
