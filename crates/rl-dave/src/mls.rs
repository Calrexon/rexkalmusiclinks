//! The MLS (RFC 9420) structures DAVE uses: binary format only, no cryptography.
//!
//! Field orders and selectors match the definitions in RFC 9420 exactly (section numbers above
//! each structure). Selector values we do not support yield `Error::Unsupported`; structures DAVE
//! does not use (x509, PSK, ReInit…) are deliberately missing.

// Parsed message structures are short-lived; boxing their variable sizes hurts readability.
#![allow(clippy::large_enum_variant)]

use crate::tls::{Error, Reader, Tls, TlsResult, Writer};

pub const MLS10: u16 = 1;
/// MLS_128_DHKEMP256_AES128GCM_SHA256_P256: DAVE's only cipher suite.
pub const SUITE_P256: u16 = 2;

pub(crate) fn unsupported<T>(field: &'static str, value: impl Into<u64>) -> TlsResult<T> {
    Err(Error::Unsupported {
        field,
        value: value.into(),
    })
}

/// §5.3 Credential. Only `basic` (1); in DAVE the identity = Discord user ID (u64 BE).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub identity: Vec<u8>,
}

impl Credential {
    pub const BASIC: u16 = 1;

    /// DAVE identity: 8-byte big-endian user ID.
    pub fn user_id(&self) -> Option<u64> {
        Some(u64::from_be_bytes(
            self.identity.as_slice().try_into().ok()?,
        ))
    }
}

impl Tls for Credential {
    fn encode(&self, w: &mut Writer) {
        w.u16(Self::BASIC);
        w.opaque(&self.identity);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u16()? {
            Self::BASIC => Ok(Credential {
                identity: r.opaque()?.to_vec(),
            }),
            t => unsupported("CredentialType", t),
        }
    }
}

/// §12.1.8.1 ExternalSender (DAVE op 25 payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSender {
    pub signature_key: Vec<u8>,
    pub credential: Credential,
}

impl Tls for ExternalSender {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.signature_key);
        self.credential.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(ExternalSender {
            signature_key: r.opaque()?.to_vec(),
            credential: Credential::decode(r)?,
        })
    }
}

/// §7.2 Capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub versions: Vec<u16>,
    pub cipher_suites: Vec<u16>,
    pub extensions: Vec<u16>,
    pub proposals: Vec<u16>,
    pub credentials: Vec<u16>,
}

impl Tls for Capabilities {
    fn encode(&self, w: &mut Writer) {
        self.versions.encode(w);
        self.cipher_suites.encode(w);
        self.extensions.encode(w);
        self.proposals.encode(w);
        self.credentials.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(Capabilities {
            versions: Tls::decode(r)?,
            cipher_suites: Tls::decode(r)?,
            extensions: Tls::decode(r)?,
            proposals: Tls::decode(r)?,
            credentials: Tls::decode(r)?,
        })
    }
}

/// §13 Extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    pub kind: u16,
    pub data: Vec<u8>,
}

impl Tls for Extension {
    fn encode(&self, w: &mut Writer) {
        w.u16(self.kind);
        w.opaque(&self.data);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(Extension {
            kind: r.u16()?,
            data: r.opaque()?.to_vec(),
        })
    }
}

/// §7.2 LeafNodeSource and its selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafNodeSource {
    /// 1: Lifetime { not_before, not_after }.
    KeyPackage { not_before: u64, not_after: u64 },
    /// 2.
    Update,
    /// 3: parent_hash.
    Commit { parent_hash: Vec<u8> },
}

/// §7.2 LeafNode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafNode {
    pub encryption_key: Vec<u8>,
    pub signature_key: Vec<u8>,
    pub credential: Credential,
    pub capabilities: Capabilities,
    pub source: LeafNodeSource,
    pub extensions: Vec<Extension>,
    pub signature: Vec<u8>,
}

impl LeafNode {
    /// The leaf part of LeafNodeTBS: every field except the signature. If the source is
    /// `update`/`commit`, `group_id<V>` and `leaf_index u32` are also appended to the signed
    /// structure (§7.2).
    pub fn encode_tbs(&self, w: &mut Writer) {
        w.opaque(&self.encryption_key);
        w.opaque(&self.signature_key);
        self.credential.encode(w);
        self.capabilities.encode(w);
        match &self.source {
            LeafNodeSource::KeyPackage {
                not_before,
                not_after,
            } => {
                w.u8(1);
                w.u64(*not_before);
                w.u64(*not_after);
            }
            LeafNodeSource::Update => w.u8(2),
            LeafNodeSource::Commit { parent_hash } => {
                w.u8(3);
                w.opaque(parent_hash);
            }
        }
        self.extensions.encode(w);
    }
}

impl Tls for LeafNode {
    fn encode(&self, w: &mut Writer) {
        self.encode_tbs(w);
        w.opaque(&self.signature);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let encryption_key = r.opaque()?.to_vec();
        let signature_key = r.opaque()?.to_vec();
        let credential = Credential::decode(r)?;
        let capabilities = Capabilities::decode(r)?;
        let source = match r.u8()? {
            1 => LeafNodeSource::KeyPackage {
                not_before: r.u64()?,
                not_after: r.u64()?,
            },
            2 => LeafNodeSource::Update,
            3 => LeafNodeSource::Commit {
                parent_hash: r.opaque()?.to_vec(),
            },
            t => return unsupported("LeafNodeSource", t),
        };
        Ok(LeafNode {
            encryption_key,
            signature_key,
            credential,
            capabilities,
            source,
            extensions: Tls::decode(r)?,
            signature: r.opaque()?.to_vec(),
        })
    }
}

/// §10 KeyPackage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPackage {
    pub version: u16,
    pub cipher_suite: u16,
    pub init_key: Vec<u8>,
    pub leaf_node: LeafNode,
    pub extensions: Vec<Extension>,
    pub signature: Vec<u8>,
}

impl KeyPackage {
    /// KeyPackageTBS: every field except the signature (§10).
    pub fn encode_tbs(&self, w: &mut Writer) {
        w.u16(self.version);
        w.u16(self.cipher_suite);
        w.opaque(&self.init_key);
        self.leaf_node.encode(w);
        self.extensions.encode(w);
    }
}

impl Tls for KeyPackage {
    fn encode(&self, w: &mut Writer) {
        self.encode_tbs(w);
        w.opaque(&self.signature);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(KeyPackage {
            version: r.u16()?,
            cipher_suite: r.u16()?,
            init_key: r.opaque()?.to_vec(),
            leaf_node: LeafNode::decode(r)?,
            extensions: Tls::decode(r)?,
            signature: r.opaque()?.to_vec(),
        })
    }
}

/// The type selector of §8.4 PreSharedKeyID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PskType {
    /// 1: external, `psk_id<V>`.
    External(Vec<u8>),
    /// 2: resumption, `usage u8`, `psk_group_id<V>`, `psk_epoch u64`.
    Resumption {
        usage: u8,
        group_id: Vec<u8>,
        epoch: u64,
    },
}

/// §8.4 PreSharedKeyID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PskId {
    pub psk_type: PskType,
    pub nonce: Vec<u8>,
}

impl Tls for PskId {
    fn encode(&self, w: &mut Writer) {
        match &self.psk_type {
            PskType::External(id) => {
                w.u8(1);
                w.opaque(id);
            }
            PskType::Resumption {
                usage,
                group_id,
                epoch,
            } => {
                w.u8(2);
                w.u8(*usage);
                w.opaque(group_id);
                w.u64(*epoch);
            }
        }
        w.opaque(&self.nonce);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let psk_type = match r.u8()? {
            1 => PskType::External(r.opaque()?.to_vec()),
            2 => PskType::Resumption {
                usage: r.u8()?,
                group_id: r.opaque()?.to_vec(),
                epoch: r.u64()?,
            },
            t => return unsupported("PSKType", t),
        };
        Ok(PskId {
            psk_type,
            nonce: r.opaque()?.to_vec(),
        })
    }
}

/// §12.1 Proposal. DAVE only uses Add and Remove; the others exist so that any MLS commit can be
/// read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    Add(KeyPackage),
    Update(LeafNode),
    Remove {
        leaf: u32,
    },
    /// 4: PreSharedKey { PreSharedKeyID }.
    Psk(PskId),
    /// 5: ReInit.
    ReInit {
        group_id: Vec<u8>,
        version: u16,
        cipher_suite: u16,
        extensions: Vec<Extension>,
    },
    /// 6: ExternalInit { kem_output<V> }.
    ExternalInit {
        kem_output: Vec<u8>,
    },
    /// 7: GroupContextExtensions.
    GroupContextExtensions(Vec<Extension>),
}

impl Tls for Proposal {
    fn encode(&self, w: &mut Writer) {
        match self {
            Proposal::Add(kp) => {
                w.u16(1);
                kp.encode(w);
            }
            Proposal::Update(leaf) => {
                w.u16(2);
                leaf.encode(w);
            }
            Proposal::Remove { leaf } => {
                w.u16(3);
                w.u32(*leaf);
            }
            Proposal::Psk(k) => {
                w.u16(4);
                k.encode(w);
            }
            Proposal::ReInit {
                group_id,
                version,
                cipher_suite,
                extensions,
            } => {
                w.u16(5);
                w.opaque(group_id);
                w.u16(*version);
                w.u16(*cipher_suite);
                extensions.encode(w);
            }
            Proposal::ExternalInit { kem_output } => {
                w.u16(6);
                w.opaque(kem_output);
            }
            Proposal::GroupContextExtensions(e) => {
                w.u16(7);
                e.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u16()? {
            1 => Ok(Proposal::Add(KeyPackage::decode(r)?)),
            2 => Ok(Proposal::Update(LeafNode::decode(r)?)),
            3 => Ok(Proposal::Remove { leaf: r.u32()? }),
            4 => Ok(Proposal::Psk(PskId::decode(r)?)),
            5 => Ok(Proposal::ReInit {
                group_id: r.opaque()?.to_vec(),
                version: r.u16()?,
                cipher_suite: r.u16()?,
                extensions: Tls::decode(r)?,
            }),
            6 => Ok(Proposal::ExternalInit {
                kem_output: r.opaque()?.to_vec(),
            }),
            7 => Ok(Proposal::GroupContextExtensions(Tls::decode(r)?)),
            t => unsupported("ProposalType", t),
        }
    }
}

/// §12.4 ProposalOrRef.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalOrRef {
    Proposal(Proposal),
    Ref(Vec<u8>),
}

impl Tls for ProposalOrRef {
    fn encode(&self, w: &mut Writer) {
        match self {
            ProposalOrRef::Proposal(p) => {
                w.u8(1);
                p.encode(w);
            }
            ProposalOrRef::Ref(r) => {
                w.u8(2);
                w.opaque(r);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u8()? {
            1 => Ok(ProposalOrRef::Proposal(Proposal::decode(r)?)),
            2 => Ok(ProposalOrRef::Ref(r.opaque()?.to_vec())),
            t => unsupported("ProposalOrRefType", t),
        }
    }
}

/// §7.6 HPKECiphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HpkeCiphertext {
    pub kem_output: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

impl Tls for HpkeCiphertext {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.kem_output);
        w.opaque(&self.ciphertext);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(HpkeCiphertext {
            kem_output: r.opaque()?.to_vec(),
            ciphertext: r.opaque()?.to_vec(),
        })
    }
}

/// §7.6 UpdatePathNode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePathNode {
    pub encryption_key: Vec<u8>,
    pub encrypted_path_secrets: Vec<HpkeCiphertext>,
}

impl Tls for UpdatePathNode {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.encryption_key);
        self.encrypted_path_secrets.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(UpdatePathNode {
            encryption_key: r.opaque()?.to_vec(),
            encrypted_path_secrets: Tls::decode(r)?,
        })
    }
}

/// §7.6 UpdatePath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePath {
    pub leaf_node: LeafNode,
    pub nodes: Vec<UpdatePathNode>,
}

impl Tls for UpdatePath {
    fn encode(&self, w: &mut Writer) {
        self.leaf_node.encode(w);
        self.nodes.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(UpdatePath {
            leaf_node: LeafNode::decode(r)?,
            nodes: Tls::decode(r)?,
        })
    }
}

/// §12.4 Commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub proposals: Vec<ProposalOrRef>,
    pub path: Option<UpdatePath>,
}

impl Tls for Commit {
    fn encode(&self, w: &mut Writer) {
        self.proposals.encode(w);
        self.path.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(Commit {
            proposals: Tls::decode(r)?,
            path: Tls::decode(r)?,
        })
    }
}

/// §6 Sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    Member(u32),
    External(u32),
    NewMemberProposal,
    NewMemberCommit,
}

impl Tls for Sender {
    fn encode(&self, w: &mut Writer) {
        match *self {
            Sender::Member(i) => {
                w.u8(1);
                w.u32(i);
            }
            Sender::External(i) => {
                w.u8(2);
                w.u32(i);
            }
            Sender::NewMemberProposal => w.u8(3),
            Sender::NewMemberCommit => w.u8(4),
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u8()? {
            1 => Ok(Sender::Member(r.u32()?)),
            2 => Ok(Sender::External(r.u32()?)),
            3 => Ok(Sender::NewMemberProposal),
            4 => Ok(Sender::NewMemberCommit),
            t => unsupported("SenderType", t),
        }
    }
}

/// The content selector of §6 FramedContent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Application(Vec<u8>),
    Proposal(Proposal),
    Commit(Commit),
}

/// §6 FramedContent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramedContent {
    pub group_id: Vec<u8>,
    pub epoch: u64,
    pub sender: Sender,
    pub authenticated_data: Vec<u8>,
    pub content: Content,
}

impl Tls for FramedContent {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.group_id);
        w.u64(self.epoch);
        self.sender.encode(w);
        w.opaque(&self.authenticated_data);
        match &self.content {
            Content::Application(v) => {
                w.u8(1);
                w.opaque(v);
            }
            Content::Proposal(p) => {
                w.u8(2);
                p.encode(w);
            }
            Content::Commit(c) => {
                w.u8(3);
                c.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let group_id = r.opaque()?.to_vec();
        let epoch = r.u64()?;
        let sender = Sender::decode(r)?;
        let authenticated_data = r.opaque()?.to_vec();
        let content = match r.u8()? {
            1 => Content::Application(r.opaque()?.to_vec()),
            2 => Content::Proposal(Proposal::decode(r)?),
            3 => Content::Commit(Commit::decode(r)?),
            t => return unsupported("ContentType", t),
        };
        Ok(FramedContent {
            group_id,
            epoch,
            sender,
            authenticated_data,
            content,
        })
    }
}

/// §6.2 PublicMessage (FramedContent + FramedContentAuthData + membership_tag for members).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicMessage {
    pub content: FramedContent,
    pub signature: Vec<u8>,
    /// Only if the content is a commit.
    pub confirmation_tag: Option<Vec<u8>>,
    /// Only if the sender is a member.
    pub membership_tag: Option<Vec<u8>>,
}

impl Tls for PublicMessage {
    fn encode(&self, w: &mut Writer) {
        self.content.encode(w);
        w.opaque(&self.signature);
        if let Some(e) = &self.confirmation_tag {
            w.opaque(e);
        }
        if let Some(e) = &self.membership_tag {
            w.opaque(e);
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let content = FramedContent::decode(r)?;
        let signature = r.opaque()?.to_vec();
        let confirmation_tag = match content.content {
            Content::Commit(_) => Some(r.opaque()?.to_vec()),
            _ => None,
        };
        let membership_tag = match content.sender {
            Sender::Member(_) => Some(r.opaque()?.to_vec()),
            _ => None,
        };
        Ok(PublicMessage {
            content,
            signature,
            confirmation_tag,
            membership_tag,
        })
    }
}

/// §12.4.3.1 EncryptedGroupSecrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedGroupSecrets {
    pub new_member: Vec<u8>,
    pub ciphertext: HpkeCiphertext,
}

impl Tls for EncryptedGroupSecrets {
    fn encode(&self, w: &mut Writer) {
        w.opaque(&self.new_member);
        self.ciphertext.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(EncryptedGroupSecrets {
            new_member: r.opaque()?.to_vec(),
            ciphertext: HpkeCiphertext::decode(r)?,
        })
    }
}

/// §12.4.3.1 Welcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub cipher_suite: u16,
    pub secrets: Vec<EncryptedGroupSecrets>,
    pub encrypted_group_info: Vec<u8>,
}

impl Tls for Welcome {
    fn encode(&self, w: &mut Writer) {
        w.u16(self.cipher_suite);
        self.secrets.encode(w);
        w.opaque(&self.encrypted_group_info);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        Ok(Welcome {
            cipher_suite: r.u16()?,
            secrets: Tls::decode(r)?,
            encrypted_group_info: r.opaque()?.to_vec(),
        })
    }
}

/// §6 MLSMessage. PrivateMessage and GroupInfo are not used in the DAVE flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MlsMessage {
    Public(PublicMessage),
    Welcome(Welcome),
    KeyPackage(KeyPackage),
}

impl Tls for MlsMessage {
    fn encode(&self, w: &mut Writer) {
        w.u16(MLS10);
        match self {
            MlsMessage::Public(m) => {
                w.u16(1);
                m.encode(w);
            }
            MlsMessage::Welcome(m) => {
                w.u16(3);
                m.encode(w);
            }
            MlsMessage::KeyPackage(m) => {
                w.u16(5);
                m.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u16()? {
            MLS10 => {}
            v => return unsupported("ProtocolVersion", v),
        }
        match r.u16()? {
            1 => Ok(MlsMessage::Public(PublicMessage::decode(r)?)),
            3 => Ok(MlsMessage::Welcome(Welcome::decode(r)?)),
            5 => Ok(MlsMessage::KeyPackage(KeyPackage::decode(r)?)),
            w => unsupported("WireFormat", w),
        }
    }
}

/// §8.1 GroupContext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupContext {
    pub cipher_suite: u16,
    pub group_id: Vec<u8>,
    pub epoch: u64,
    pub tree_hash: Vec<u8>,
    pub confirmed_transcript_hash: Vec<u8>,
    pub extensions: Vec<Extension>,
}

impl Tls for GroupContext {
    fn encode(&self, w: &mut Writer) {
        w.u16(MLS10);
        w.u16(self.cipher_suite);
        w.opaque(&self.group_id);
        w.u64(self.epoch);
        w.opaque(&self.tree_hash);
        w.opaque(&self.confirmed_transcript_hash);
        self.extensions.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        match r.u16()? {
            MLS10 => {}
            v => return unsupported("ProtocolVersion", v),
        }
        Ok(GroupContext {
            cipher_suite: r.u16()?,
            group_id: r.opaque()?.to_vec(),
            epoch: r.u64()?,
            tree_hash: r.opaque()?.to_vec(),
            confirmed_transcript_hash: r.opaque()?.to_vec(),
            extensions: Tls::decode(r)?,
        })
    }
}

/// WireFormat values.
pub const WIRE_PUBLIC_MESSAGE: u16 = 1;

/// §6.1 AuthenticatedContent: wire_format + FramedContent + FramedContentAuthData.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedContent {
    pub wire_format: u16,
    pub content: FramedContent,
    pub signature: Vec<u8>,
    /// Only if the content is a commit.
    pub confirmation_tag: Option<Vec<u8>>,
}

impl AuthenticatedContent {
    /// §8.2 ConfirmedTranscriptHashInput: wire_format + content + signature (without the
    /// confirmation tag).
    pub fn confirmed_transcript_input(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u16(self.wire_format);
        self.content.encode(&mut w);
        w.opaque(&self.signature);
        w.data
    }
}

impl Tls for AuthenticatedContent {
    fn encode(&self, w: &mut Writer) {
        w.u16(self.wire_format);
        self.content.encode(w);
        w.opaque(&self.signature);
        if let Some(e) = &self.confirmation_tag {
            w.opaque(e);
        }
    }
    fn decode(r: &mut Reader<'_>) -> TlsResult<Self> {
        let wire_format = r.u16()?;
        let content = FramedContent::decode(r)?;
        let signature = r.opaque()?.to_vec();
        let confirmation_tag = match content.content {
            Content::Commit(_) => Some(r.opaque()?.to_vec()),
            _ => None,
        };
        Ok(AuthenticatedContent {
            wire_format,
            content,
            signature,
            confirmation_tag,
        })
    }
}
