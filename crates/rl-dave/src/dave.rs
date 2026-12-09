//! DAVE's binary opcode payloads (with the opcode/sequence header stripped).
//! Source: the DAVE protocol document (daveprotocol.com), the M1 live capture and davey outputs.
//!
//! Payload formats (verified 05.11.2026, `tests/`):
//! - op 25: bare `ExternalSender`.
//! - op 26: bare `KeyPackage` (**no** MLSMessage wrapper).
//! - op 27: `[operation type u8]` + `MLSMessage<V>` (append) or `ProposalRef<V>` (revoke);
//!   each MLSMessage is a PublicMessage proposal of the external sender (Discord), epoch 0.
//! - op 28: the commit as an `MLSMessage` (PublicMessage), the welcome (if any) as a bare `Welcome`.

use crate::mls::{ExternalSender, MlsMessage};
use crate::tls::{Error, Reader, Tls, TlsResult, Writer};

/// op 25: External Sender Package — a plain MLS ExternalSender.
pub type ExternalSenderPackage = ExternalSender;

/// op 27: Proposals. `[operation type u8]` + a vector depending on the operation type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposals {
    /// 0 = append: `MLSMessage proposal_messages<V>` (each a PublicMessage proposal).
    Append(Vec<MlsMessage>),
    /// 1 = revoke: `ProposalRef proposal_refs<V>` (each an `opaque<V>`).
    Revoke(Vec<Vec<u8>>),
}

impl Tls for Proposals {
    fn encode(&self, w: &mut Writer) {
        match self {
            Proposals::Append(m) => {
                w.u8(0);
                m.encode(w);
            }
            Proposals::Revoke(r) => {
                w.u8(1);
                r.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u8()? {
            0 => Ok(Proposals::Append(Tls::decode(r)?)),
            1 => Ok(Proposals::Revoke(Tls::decode(r)?)),
            t => Err(Error::Unsupported {
                field: "DAVE proposals operation_type",
                value: u64::from(t),
            }),
        }
    }
}

/// The MLS private keys of a DAVE member.
#[derive(Clone)]
pub struct MemberKeys {
    pub signature_private: [u8; 32],
    pub init_private: [u8; crate::hpke::NSK],
    pub encryption_private: [u8; crate::hpke::NSK],
}

/// Creates a key package for op 26. The fields have the same shape as Discord's real key package
/// (M1 capture): version 1, suite 2, capabilities `[1] / [2] / [] / [] / [basic]`, lifetime
/// `0..u64::MAX`, no extensions, identity = user ID (u64 BE).
pub fn create_key_package(user_id: u64) -> (crate::mls::KeyPackage, MemberKeys) {
    use crate::mls::{
        Capabilities, Credential, KeyPackage, LeafNode, LeafNodeSource, MLS10, SUITE_P256,
    };

    let (signature_private, signature_public) = crate::crypto::generate_signature_key();
    let (init_private, init_public) = crate::hpke::generate_key_pair();
    let (encryption_private, encryption_public) = crate::hpke::generate_key_pair();
    let mut leaf = LeafNode {
        encryption_key: encryption_public,
        signature_key: signature_public,
        credential: Credential {
            identity: user_id.to_be_bytes().to_vec(),
        },
        capabilities: Capabilities {
            versions: vec![MLS10],
            cipher_suites: vec![SUITE_P256],
            extensions: vec![],
            proposals: vec![],
            credentials: vec![Credential::BASIC],
        },
        source: LeafNodeSource::KeyPackage {
            not_before: 0,
            not_after: u64::MAX,
        },
        extensions: vec![],
        signature: vec![],
    };
    crate::protection::sign_leaf(&mut leaf, &signature_private, None)
        .expect("a fresh key is valid");
    let mut kp = KeyPackage {
        version: MLS10,
        cipher_suite: SUITE_P256,
        init_key: init_public,
        leaf_node: leaf,
        extensions: vec![],
        signature: vec![],
    };
    crate::protection::sign_key_package(&mut kp, &signature_private).expect("a fresh key is valid");
    (
        kp,
        MemberKeys {
            signature_private,
            init_private,
            encryption_private,
        },
    )
}
