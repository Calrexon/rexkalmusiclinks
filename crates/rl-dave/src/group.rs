//! Our own state in an MLS group and the operations DAVE needs: creating the group
//! (RFC 9420 §11), committing Discord's external proposals by reference and generating a
//! Welcome for new members (§12.4.1).
//!
//! In DAVE the group ID is the channel ID (u64 BE); the GroupContext holds a single
//! ExternalSenders extension (type 5). Commits containing only Adds carry no path (davey does
//! not either); a commit containing a Remove must carry a path (§12.4).

use std::fmt;

use rand_core::{OsRng, RngCore};

use crate::crypto::{self, NH};
use crate::dave::MemberKeys;
use crate::hpke;
use crate::key_schedule::{self, EpochSecrets};
use crate::mls::{
    AuthenticatedContent, Commit, Content, EncryptedGroupSecrets, Extension, ExternalSender,
    FramedContent, GroupContext, HpkeCiphertext, KeyPackage, MlsMessage, Proposal, ProposalOrRef,
    PublicMessage, SUITE_P256, Sender, WIRE_PUBLIC_MESSAGE, Welcome,
};
use crate::protection::{self, ProtectionError};
use crate::ratchet::RatchetTree;
use crate::tls::Tls;
use crate::tree;
use crate::treekem::{self, PathSecrets, PrivateKeys, TreeKemError};
use crate::welcome::{self, EXT_RATCHET_TREE, GroupInfo, GroupSecrets, Joined};

/// GroupContext extension: ExternalSenders.
pub const EXT_EXTERNAL_SENDERS: u16 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupError {
    Protection(ProtectionError),
    /// The proposal is not for this group/epoch or not from the external sender.
    ForeignProposal,
    /// A proposal type we do not support (DAVE only uses Add/Remove).
    ProposalType,
    Hpke(hpke::HpkeError),
    TreeKem(TreeKemError),
    Format(crate::tls::Error),
    /// The commit references a proposal we did not receive in this epoch.
    ProposalNotFound,
    /// A commit containing a Remove has no UpdatePath.
    PathRequired,
    /// The commit is not for this group/epoch or the sender is not a member.
    ForeignCommit,
    ConfirmationTag,
    /// We cannot commit our own removal.
    CannotRemoveSelf,
}

impl fmt::Display for GroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for GroupError {}

impl From<ProtectionError> for GroupError {
    fn from(h: ProtectionError) -> Self {
        GroupError::Protection(h)
    }
}

impl From<hpke::HpkeError> for GroupError {
    fn from(h: hpke::HpkeError) -> Self {
        GroupError::Hpke(h)
    }
}

impl From<TreeKemError> for GroupError {
    fn from(h: TreeKemError) -> Self {
        GroupError::TreeKem(h)
    }
}

impl From<crate::tls::Error> for GroupError {
    fn from(h: crate::tls::Error) -> Self {
        GroupError::Format(h)
    }
}

/// The result of processing someone else's commit.
#[derive(Debug)]
pub enum CommitOutcome {
    /// Our state in the new epoch.
    NewEpoch(Box<Group>),
    /// The commit removed us from the group.
    Removed,
}

/// Applies the proposals to the tree in §12.3 order (first Remove, then Add).
/// Returns: (added leaf indices, added key packages, removed leaves).
fn apply_proposals(
    rtree: &mut RatchetTree,
    proposals: &[Proposal],
) -> (Vec<u32>, Vec<KeyPackage>, Vec<u32>) {
    let mut removed = Vec::new();
    for p in proposals {
        if let Proposal::Remove { leaf } = p {
            rtree.remove_leaf(*leaf);
            removed.push(*leaf);
        }
    }
    let mut added = Vec::new();
    let mut packages = Vec::new();
    for p in proposals {
        if let Proposal::Add(kp) = p {
            added.push(rtree.add_leaf(kp.leaf_node.clone()));
            packages.push(kp.clone());
        }
    }
    (added, packages, removed)
}

/// Is `x` in the subtree of node `upper`?
fn in_subtree(upper: u32, x: u32) -> bool {
    let half = (1u32 << tree::level(upper)) - 1;
    (upper - half..=upper + half).contains(&x)
}

/// Our group state in an epoch.
#[derive(Debug, Clone)]
pub struct Group {
    pub tree: RatchetTree,
    pub context: GroupContext,
    pub own_leaf: u32,
    pub secrets: EpochSecrets,
    pub interim_transcript_hash: [u8; NH],
    pub private_keys: PrivateKeys,
    pub signature_private: [u8; 32],
}

/// The new state we committed but Discord has not announced yet (op 29).
pub struct PendingCommit {
    /// The commit part of op 28: MLSMessage (PublicMessage).
    pub commit: Vec<u8>,
    /// The welcome part of op 28, if any: a bare Welcome.
    pub welcome: Option<Vec<u8>>,
    /// The state to move to once the commit is accepted.
    pub next: Group,
}

/// The data of the ExternalSenders extension: `ExternalSender external_senders<V>`.
pub fn external_senders_extension(es: &ExternalSender) -> Extension {
    Extension {
        kind: EXT_EXTERNAL_SENDERS,
        data: vec![es.clone()].to_bytes(),
    }
}

impl Group {
    /// §11: single-member group, epoch 0, random epoch secret, empty confirmed transcript.
    pub fn create(
        group_id: Vec<u8>,
        own_package: &KeyPackage,
        keys: &MemberKeys,
        extensions: Vec<Extension>,
    ) -> Group {
        let mut rtree = RatchetTree { nodes: vec![None] };
        let own_leaf = rtree.add_leaf(own_package.leaf_node.clone());
        let context = GroupContext {
            cipher_suite: SUITE_P256,
            group_id,
            epoch: 0,
            tree_hash: rtree.tree_hash().to_vec(),
            confirmed_transcript_hash: vec![],
            extensions,
        };
        let mut epoch = [0u8; NH];
        OsRng.fill_bytes(&mut epoch);
        let secrets = key_schedule::from_epoch_secret(epoch);
        let confirmation = key_schedule::confirmation_tag(&secrets.confirmation_key, b"");
        let mut private = PrivateKeys::new();
        private.insert(
            tree::leaf_to_node(own_leaf),
            keys.encryption_private.to_vec(),
        );
        Group {
            tree: rtree,
            context,
            own_leaf,
            secrets,
            interim_transcript_hash: key_schedule::interim_transcript_hash(b"", &confirmation),
            private_keys: private,
            signature_private: keys.signature_private,
        }
    }

    pub fn from_join(k: Joined, signature_private: [u8; 32]) -> Group {
        Group {
            tree: k.tree,
            context: k.group_context,
            own_leaf: k.own_leaf,
            secrets: k.secrets,
            interim_transcript_hash: k.interim_transcript_hash,
            private_keys: k.private_keys,
            signature_private,
        }
    }

    /// The base secret of the DAVE frame key: `MLS-Exporter("Discord Secure Frames v0",
    /// user_id u64 LE, 16)`.
    pub fn frame_base_key(&self, user_id: u64) -> [u8; 16] {
        key_schedule::export(
            &self.secrets.exporter,
            b"Discord Secure Frames v0",
            &user_id.to_le_bytes(),
            16,
        )
        .try_into()
        .unwrap()
    }

    /// Verifies the external (Discord) proposals received in this epoch; a list of
    /// (ProposalRef, proposal).
    fn proposal_table(
        &self,
        proposals: &[PublicMessage],
        external_public: &[u8],
    ) -> Result<Vec<([u8; NH], Proposal)>, GroupError> {
        let mut table = Vec::new();
        for m in proposals {
            if m.content.group_id != self.context.group_id
                || m.content.epoch != self.context.epoch
                || !matches!(m.content.sender, Sender::External(_))
            {
                return Err(GroupError::ForeignProposal);
            }
            protection::verify_public_message(m, external_public, None, None)?;
            let Content::Proposal(p) = &m.content.content else {
                return Err(GroupError::ProposalType);
            };
            match p {
                Proposal::Add(kp) => protection::verify_key_package(kp)?,
                Proposal::Remove { leaf } if self.tree.leaf(*leaf).is_some() => {}
                Proposal::Remove { .. } => return Err(GroupError::ForeignProposal),
                _ => return Err(GroupError::ProposalType),
            }
            let ac = AuthenticatedContent {
                wire_format: WIRE_PUBLIC_MESSAGE,
                content: m.content.clone(),
                signature: m.signature.clone(),
                confirmation_tag: None,
            };
            table.push((crypto::proposal_ref(&ac.to_bytes()), p.clone()));
        }
        Ok(table)
    }

    /// The GroupContext of the new epoch (without `confirmed`, the old confirmed transcript:
    /// provisional).
    fn next_context(&self, rtree: &RatchetTree, confirmed: Option<&[u8]>) -> GroupContext {
        let mut g = self.context.clone();
        g.epoch += 1;
        g.tree_hash = rtree.tree_hash().to_vec();
        if let Some(o) = confirmed {
            g.confirmed_transcript_hash = o.to_vec();
        }
        g
    }

    /// Drops the old keys on the sender's direct path and those of blanked nodes, and adds the
    /// new ones from the path secrets.
    fn refresh_private_keys(&mut self, sender: u32, new: &[(u32, [u8; NH])]) {
        let path = tree::direct_path(tree::leaf_to_node(sender), self.tree.leaf_count());
        let rtree = &self.tree;
        self.private_keys
            .retain(|d, _| rtree.node(*d).is_some() && !path.contains(d));
        for (d, secret) in new {
            self.private_keys
                .insert(*d, treekem::node_key_pair(secret).0.to_vec());
        }
    }

    /// Verifies Discord's (external sender) proposals and commits them by reference; generates a
    /// Welcome for each added member. If there is a Remove, an UpdatePath is generated (TreeKEM).
    pub fn commit_external_proposals(
        &self,
        proposals: &[PublicMessage],
        external_public: &[u8],
    ) -> Result<PendingCommit, GroupError> {
        let table = self.proposal_table(proposals, external_public)?;
        if table
            .iter()
            .any(|(_, p)| matches!(p, Proposal::Remove { leaf } if *leaf == self.own_leaf))
        {
            return Err(GroupError::CannotRemoveSelf);
        }
        let refs = table
            .iter()
            .map(|(r, _)| ProposalOrRef::Ref(r.to_vec()))
            .collect();
        let plain: Vec<Proposal> = table.into_iter().map(|(_, p)| p).collect();

        let mut new = self.clone();
        let (added, packages, removed) = apply_proposals(&mut new.tree, &plain);

        // A Remove requires a path; encryption context: new tree hash, OLD confirmed transcript.
        let mut path_secrets: Option<PathSecrets> = None;
        let path = if removed.is_empty() {
            None
        } else {
            let template = new
                .tree
                .leaf(self.own_leaf)
                .expect("our own leaf is in the tree")
                .clone();
            let provisional = self.next_context(&new.tree, None);
            let u = treekem::generate_path(
                &mut new.tree,
                self.own_leaf,
                template,
                &self.signature_private,
                &self.context.group_id,
                &added,
                |hash| {
                    let mut g = provisional.clone();
                    g.tree_hash = hash.to_vec();
                    g.to_bytes()
                },
            )?;
            new.refresh_private_keys(self.own_leaf, &u.secrets.nodes);
            new.private_keys
                .insert(tree::leaf_to_node(self.own_leaf), u.leaf_private.to_vec());
            path_secrets = Some(u.secrets);
            Some(u.path)
        };
        let commit_secret = path_secrets.as_ref().map_or([0u8; NH], |y| y.commit_secret);

        // The commit content; signed with the OLD GroupContext.
        let content = FramedContent {
            group_id: self.context.group_id.clone(),
            epoch: self.context.epoch,
            sender: Sender::Member(self.own_leaf),
            authenticated_data: vec![],
            content: Content::Commit(Commit {
                proposals: refs,
                path,
            }),
        };
        let tbs =
            protection::framed_content_tbs(WIRE_PUBLIC_MESSAGE, &content, Some(&self.context))?;
        let signature =
            crypto::sign_with_label(&self.signature_private, b"FramedContentTBS", &tbs)?;

        // Transcript, new GroupContext and key schedule.
        let ac = AuthenticatedContent {
            wire_format: WIRE_PUBLIC_MESSAGE,
            content: content.clone(),
            signature: signature.clone(),
            confirmation_tag: None,
        };
        let confirmed = key_schedule::confirmed_transcript_hash(
            &self.interim_transcript_hash,
            &ac.confirmed_transcript_input(),
        );
        new.context = self.next_context(&new.tree, Some(&confirmed));
        new.secrets = key_schedule::derive_epoch(
            &self.secrets.next_init,
            &commit_secret,
            &[0u8; NH],
            &new.context.to_bytes(),
        );
        let confirmation =
            key_schedule::confirmation_tag(&new.secrets.confirmation_key, &confirmed).to_vec();
        new.interim_transcript_hash =
            key_schedule::interim_transcript_hash(&confirmed, &confirmation);

        // Membership tag with the OLD epoch's key.
        let mut w = crate::tls::Writer::default();
        w.data.extend_from_slice(&tbs);
        w.opaque(&signature);
        w.opaque(&confirmation);
        let membership = crypto::mac(&self.secrets.membership_key, &w.data).to_vec();
        let commit = MlsMessage::Public(PublicMessage {
            content,
            signature,
            confirmation_tag: Some(confirmation.clone()),
            membership_tag: Some(membership),
        })
        .to_bytes();

        let welcome = if packages.is_empty() {
            None
        } else {
            Some(
                new.create_welcome(&packages, &added, path_secrets.as_ref(), confirmation)?
                    .to_bytes(),
            )
        };
        Ok(PendingCommit {
            commit,
            welcome,
            next: new,
        })
    }

    /// Processes another member's commit (Discord's op 29). `proposals`: the proposals received
    /// from Discord in this epoch (the commit references them).
    pub fn process_commit(
        &self,
        commit: &[u8],
        proposals: &[PublicMessage],
        external_public: &[u8],
    ) -> Result<CommitOutcome, GroupError> {
        let MlsMessage::Public(m) = MlsMessage::from_bytes(commit)? else {
            return Err(GroupError::ForeignCommit);
        };
        let Sender::Member(sender) = m.content.sender else {
            return Err(GroupError::ForeignCommit);
        };
        if m.content.group_id != self.context.group_id
            || m.content.epoch != self.context.epoch
            || sender == self.own_leaf
        {
            return Err(GroupError::ForeignCommit);
        }
        let Content::Commit(c) = &m.content.content else {
            return Err(GroupError::ForeignCommit);
        };
        let sender_leaf = self.tree.leaf(sender).ok_or(GroupError::ForeignCommit)?;
        protection::verify_public_message(
            &m,
            &sender_leaf.signature_key,
            Some(&self.context),
            Some(&self.secrets.membership_key),
        )?;

        let table = self.proposal_table(proposals, external_public)?;
        let mut plain = Vec::new();
        for o in &c.proposals {
            match o {
                ProposalOrRef::Ref(r) => plain.push(
                    table
                        .iter()
                        .find(|(t, _)| t[..] == r[..])
                        .map(|(_, p)| p.clone())
                        .ok_or(GroupError::ProposalNotFound)?,
                ),
                ProposalOrRef::Proposal(p @ (Proposal::Add(_) | Proposal::Remove { .. })) => {
                    plain.push(p.clone())
                }
                ProposalOrRef::Proposal(_) => return Err(GroupError::ProposalType),
            }
        }

        let mut new = self.clone();
        let (added, _, removed) = apply_proposals(&mut new.tree, &plain);
        if removed.contains(&self.own_leaf) {
            return Ok(CommitOutcome::Removed);
        }
        if !removed.is_empty() && c.path.is_none() {
            return Err(GroupError::PathRequired);
        }

        let mut commit_secret = [0u8; NH];
        if let Some(path) = &c.path {
            let fp =
                treekem::apply_path(&mut new.tree, sender, path, &self.context.group_id, &added)?;
            let provisional = self.next_context(&new.tree, None);
            let s = treekem::decrypt_path(
                &new.tree,
                sender,
                &fp,
                path,
                self.own_leaf,
                &self.private_keys,
                &provisional.to_bytes(),
                &added,
            )?;
            new.refresh_private_keys(sender, &s.nodes);
            commit_secret = s.commit_secret;
        } else {
            let rtree = &new.tree;
            new.private_keys.retain(|d, _| rtree.node(*d).is_some());
        }

        let ac = AuthenticatedContent {
            wire_format: WIRE_PUBLIC_MESSAGE,
            content: m.content.clone(),
            signature: m.signature.clone(),
            confirmation_tag: m.confirmation_tag.clone(),
        };
        let confirmed = key_schedule::confirmed_transcript_hash(
            &self.interim_transcript_hash,
            &ac.confirmed_transcript_input(),
        );
        new.context = self.next_context(&new.tree, Some(&confirmed));
        new.secrets = key_schedule::derive_epoch(
            &self.secrets.next_init,
            &commit_secret,
            &[0u8; NH],
            &new.context.to_bytes(),
        );
        let expected = key_schedule::confirmation_tag(&new.secrets.confirmation_key, &confirmed);
        let received = m
            .confirmation_tag
            .as_deref()
            .ok_or(GroupError::ConfirmationTag)?;
        if expected[..] != received[..] {
            return Err(GroupError::ConfirmationTag);
        }
        new.interim_transcript_hash = key_schedule::interim_transcript_hash(&confirmed, received);
        Ok(CommitOutcome::NewEpoch(Box::new(new)))
    }

    /// A Welcome from the new epoch state. If there is a path, each new member also gets the path
    /// secret of the first node on our filtered path whose subtree contains it.
    fn create_welcome(
        &self,
        new_members: &[KeyPackage],
        indices: &[u32],
        path_secrets: Option<&PathSecrets>,
        confirmation_tag: Vec<u8>,
    ) -> Result<Welcome, GroupError> {
        let mut gi = GroupInfo {
            group_context: self.context.clone(),
            extensions: vec![Extension {
                kind: EXT_RATCHET_TREE,
                data: self.tree.to_bytes(),
            }],
            confirmation_tag,
            signer: self.own_leaf,
            signature: vec![],
        };
        gi.sign(&self.signature_private)?;
        let encrypted_gi = welcome::encrypt_group_info(&self.secrets.welcome, &gi);
        let mut secrets = Vec::new();
        for (kp, &index) in new_members.iter().zip(indices) {
            let path_secret = path_secrets.and_then(|y| {
                y.nodes
                    .iter()
                    .find(|(d, _)| in_subtree(*d, tree::leaf_to_node(index)))
                    .map(|(_, s)| s.to_vec())
            });
            let gs = GroupSecrets {
                joiner: self.secrets.joiner.to_vec(),
                path_secret,
                psks: vec![],
            }
            .to_bytes();
            let (kem, ct) =
                crypto::encrypt_with_label(&kp.init_key, b"Welcome", &encrypted_gi, &gs)?;
            secrets.push(EncryptedGroupSecrets {
                new_member: crypto::key_package_ref(&kp.to_bytes()).to_vec(),
                ciphertext: HpkeCiphertext {
                    kem_output: kem,
                    ciphertext: ct,
                },
            });
        }
        Ok(Welcome {
            cipher_suite: SUITE_P256,
            secrets,
            encrypted_group_info: encrypted_gi,
        })
    }
}
