//! DAVE session: the state machine handling opcodes 21–31 of the voice gateway.
//!
//! Flow (daveprotocol.com + discord.js's use of davey, 06.11.2026):
//! - Session Description `dave_protocol_version > 0` → the session is created and op 26 (bare
//!   KeyPackage) is sent **immediately**.
//! - op 25 External Sender → a single-member pending group (epoch 0) is created.
//! - op 27 Proposals → proposals are accumulated (deleted by revoke); all pending ones are
//!   committed, op 28 = commit (MLSMessage) ‖ Welcome if any, **directly back to back**.
//! - op 29 Announce Commit (`transition_id u16` + commit): if it is our own commit we adopt the
//!   pending state, otherwise we process it. op 30 Welcome (`transition_id u16` + Welcome): we join.
//!   On success, if `transition_id != 0` op 23 (ready); if 0 it is applied immediately.
//! - op 21 Prepare Transition: stored; if the ID is 0 it is applied immediately, otherwise op 23.
//! - op 22 Execute Transition: the frame keys of the new epoch take effect.
//! - op 24 Prepare Epoch `epoch == 1` → start over: new key package (op 26), group reset.
//! - If a Commit/Welcome cannot be processed, op 31 (`transition_id`) + start over.

use std::collections::HashMap;

use crate::crypto;
use crate::dave::{MemberKeys, Proposals, create_key_package};
use crate::frame::{FrameDecryptor, FrameEncryptor};
use crate::group::{CommitOutcome, Group, PendingCommit, external_senders_extension};
use crate::mls::{
    Content, ExternalSender, KeyPackage, MlsMessage, Proposal, PublicMessage, Welcome,
};
use crate::tls::Tls;
use crate::welcome;

pub const OP_READY: u8 = 23;
pub const OP_KEY_PACKAGE: u8 = 26;
pub const OP_COMMIT_WELCOME: u8 = 28;
pub const OP_INVALID: u8 = 31;

/// A message the session sends to the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// Binary: opcode + payload.
    Binary { op: u8, payload: Vec<u8> },
    /// JSON `{"op": op, "d": {"transition_id": ..}}`.
    TransitionId { op: u8, transition: u16 },
}

/// Events for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    KeyPackageSent,
    PendingGroupCreated,
    ProposalsReceived {
        added: usize,
        removed: usize,
        revoked: usize,
    },
    CommitSent {
        epoch: u64,
    },
    /// Moved to a new epoch (by a commit or a welcome).
    Epoch {
        epoch: u64,
        members: Vec<u64>,
        transition: u16,
        our_commit: bool,
    },
    TransitionExecuted {
        transition: u16,
        epoch: u64,
    },
    Removed,
    Reset {
        reason: String,
    },
    Error {
        reason: String,
    },
}

pub struct DaveSession {
    pub user_id: u64,
    pub channel: u64,
    pub version: u16,
    kp: KeyPackage,
    keys: MemberKeys,
    external_sender: Option<ExternalSender>,
    pending_group: Option<Group>,
    group: Option<Group>,
    proposals: Vec<PublicMessage>,
    pending_commit: Option<PendingCommit>,
    pending_transitions: HashMap<u16, u16>,
    pub encryptor: Option<FrameEncryptor>,
    pub decryptors: HashMap<u64, FrameDecryptor>,
}

impl DaveSession {
    /// Called after the Session Description; also creates the first key package.
    pub fn new(version: u16, user_id: u64, channel: u64) -> (Self, Vec<Output>) {
        let (kp, keys) = create_key_package(user_id);
        let s = DaveSession {
            user_id,
            channel,
            version,
            kp,
            keys,
            external_sender: None,
            pending_group: None,
            group: None,
            proposals: vec![],
            pending_commit: None,
            pending_transitions: HashMap::new(),
            encryptor: None,
            decryptors: HashMap::new(),
        };
        let c = vec![s.key_package_output()];
        (s, c)
    }

    fn key_package_output(&self) -> Output {
        Output::Binary {
            op: OP_KEY_PACKAGE,
            payload: self.kp.to_bytes(),
        }
    }

    pub fn group(&self) -> Option<&Group> {
        self.group.as_ref()
    }

    /// The user IDs of the members in the channel (established group).
    pub fn members(&self) -> Vec<u64> {
        self.group.as_ref().map_or_else(Vec::new, members)
    }

    fn create_pending_group(&mut self) {
        if let Some(es) = &self.external_sender {
            self.pending_group = Some(Group::create(
                self.channel.to_be_bytes().to_vec(),
                &self.kp,
                &self.keys,
                vec![external_senders_extension(es)],
            ));
        }
    }

    /// Start over: new key package, group and proposals are reset (op 24 epoch=1, after op 31).
    fn reset(&mut self, reason: &str, n: &mut Vec<Notification>) -> Output {
        let (kp, keys) = create_key_package(self.user_id);
        self.kp = kp;
        self.keys = keys;
        self.group = None;
        self.proposals.clear();
        self.pending_commit = None;
        self.pending_transitions.clear();
        // The old epoch's frame keys are no longer valid: no encryption until a new group exists.
        self.encryptor = None;
        self.decryptors.clear();
        self.create_pending_group();
        n.push(Notification::Reset {
            reason: reason.to_owned(),
        });
        n.push(Notification::KeyPackageSent);
        self.key_package_output()
    }

    /// Binary DAVE message (payload with sequence and opcode stripped).
    pub fn binary(&mut self, op: u8, payload: &[u8]) -> (Vec<Output>, Vec<Notification>) {
        let mut c = Vec::new();
        let mut n = Vec::new();
        match op {
            25 => match ExternalSender::from_bytes(payload) {
                Ok(es) => {
                    self.external_sender = Some(es);
                    if self.group.is_none() {
                        self.create_pending_group();
                        n.push(Notification::PendingGroupCreated);
                    }
                }
                Err(e) => n.push(Notification::Error {
                    reason: format!("op 25 could not be parsed: {e}"),
                }),
            },
            27 => self.handle_proposals(payload, &mut c, &mut n),
            29 => self.handle_announce_commit(payload, &mut c, &mut n),
            30 => self.handle_welcome(payload, &mut c, &mut n),
            _ => {}
        }
        (c, n)
    }

    /// JSON DAVE message (the `d` object).
    pub fn json(&mut self, op: u8, d: &serde_json::Value) -> (Vec<Output>, Vec<Notification>) {
        let mut c = Vec::new();
        let mut n = Vec::new();
        let transition = d["transition_id"].as_u64().unwrap_or(0) as u16;
        match op {
            21 => {
                let version = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                self.pending_transitions.insert(transition, version);
                if transition == 0 {
                    self.execute_transition(0, &mut n);
                } else {
                    c.push(Output::TransitionId {
                        op: OP_READY,
                        transition,
                    });
                }
            }
            22 => self.execute_transition(transition, &mut n),
            24 if d["epoch"].as_u64() == Some(1) => {
                c.push(self.reset("op 24 epoch=1", &mut n));
            }
            _ => {}
        }
        (c, n)
    }

    fn base_group(&self) -> Option<&Group> {
        self.group.as_ref().or(self.pending_group.as_ref())
    }

    fn handle_proposals(&mut self, payload: &[u8], c: &mut Vec<Output>, n: &mut Vec<Notification>) {
        let Some(es) = self.external_sender.clone() else {
            n.push(Notification::Error {
                reason: "op 27: no External Sender".into(),
            });
            return;
        };
        let proposals = match Proposals::from_bytes(payload) {
            Ok(o) => o,
            Err(e) => {
                n.push(Notification::Error {
                    reason: format!("op 27 could not be parsed: {e}"),
                });
                return;
            }
        };
        let (mut added, mut removed, mut revoked) = (0, 0, 0);
        match proposals {
            Proposals::Append(messages) => {
                for m in messages {
                    let MlsMessage::Public(a) = m else { continue };
                    match &a.content.content {
                        // We do not commit a proposal that adds our own key package.
                        Content::Proposal(Proposal::Add(kp)) if *kp == self.kp => continue,
                        Content::Proposal(Proposal::Add(_)) => added += 1,
                        Content::Proposal(Proposal::Remove { .. }) => removed += 1,
                        _ => {}
                    }
                    self.proposals.push(a);
                }
            }
            Proposals::Revoke(refs) => {
                let before = self.proposals.len();
                self.proposals.retain(|m| {
                    let ac = crate::mls::AuthenticatedContent {
                        wire_format: crate::mls::WIRE_PUBLIC_MESSAGE,
                        content: m.content.clone(),
                        signature: m.signature.clone(),
                        confirmation_tag: None,
                    };
                    let r = crypto::proposal_ref(&ac.to_bytes());
                    !refs.iter().any(|x| x[..] == r[..])
                });
                revoked = before - self.proposals.len();
            }
        }
        n.push(Notification::ProposalsReceived {
            added,
            removed,
            revoked,
        });

        if self.proposals.is_empty() {
            self.pending_commit = None;
            return;
        }
        let Some(base) = self.base_group() else {
            return;
        };
        match base.commit_external_proposals(&self.proposals, &es.signature_key) {
            Ok(h) => {
                let mut payload = h.commit.clone();
                if let Some(w) = &h.welcome {
                    payload.extend_from_slice(w);
                }
                n.push(Notification::CommitSent {
                    epoch: h.next.context.epoch,
                });
                c.push(Output::Binary {
                    op: OP_COMMIT_WELCOME,
                    payload,
                });
                self.pending_commit = Some(h);
            }
            Err(e) => n.push(Notification::Error {
                reason: format!("could not create commit: {e}"),
            }),
        }
    }

    fn split_transition(payload: &[u8]) -> Option<(u16, &[u8])> {
        (payload.len() >= 2).then(|| (u16::from_be_bytes([payload[0], payload[1]]), &payload[2..]))
    }

    fn enter_epoch(
        &mut self,
        g: Group,
        transition: u16,
        ours: bool,
        c: &mut Vec<Output>,
        n: &mut Vec<Notification>,
    ) {
        n.push(Notification::Epoch {
            epoch: g.context.epoch,
            members: members(&g),
            transition,
            our_commit: ours,
        });
        self.group = Some(g);
        self.pending_group = None;
        self.proposals.clear();
        self.pending_commit = None;
        self.pending_transitions.insert(transition, self.version);
        if transition == 0 {
            self.execute_transition(0, n);
        } else {
            c.push(Output::TransitionId {
                op: OP_READY,
                transition,
            });
        }
    }

    fn invalid(
        &mut self,
        transition: u16,
        reason: String,
        c: &mut Vec<Output>,
        n: &mut Vec<Notification>,
    ) {
        n.push(Notification::Error {
            reason: reason.clone(),
        });
        c.push(Output::TransitionId {
            op: OP_INVALID,
            transition,
        });
        c.push(self.reset(&reason, n));
    }

    fn handle_announce_commit(
        &mut self,
        payload: &[u8],
        c: &mut Vec<Output>,
        n: &mut Vec<Notification>,
    ) {
        let Some((transition, commit)) = Self::split_transition(payload) else {
            return;
        };
        if let Some(h) = self.pending_commit.take()
            && h.commit == commit
        {
            self.enter_epoch(h.next, transition, true, c, n);
            return;
        }
        let Some(group) = &self.group else {
            // Not in the group yet: the welcome (op 30) of the commit adding us arrives separately.
            return;
        };
        let es = self
            .external_sender
            .clone()
            .expect("if there is a group there is an External Sender");
        match group.process_commit(commit, &self.proposals, &es.signature_key) {
            Ok(CommitOutcome::NewEpoch(g)) => self.enter_epoch(*g, transition, false, c, n),
            Ok(CommitOutcome::Removed) => {
                n.push(Notification::Removed);
                c.push(self.reset("removed from the group", n));
            }
            Err(e) => self.invalid(
                transition,
                format!("op 29 commit could not be processed: {e}"),
                c,
                n,
            ),
        }
    }

    fn handle_welcome(&mut self, payload: &[u8], c: &mut Vec<Output>, n: &mut Vec<Notification>) {
        let Some((transition, w)) = Self::split_transition(payload) else {
            return;
        };
        let result = Welcome::from_bytes(w)
            .map_err(|e| e.to_string())
            .and_then(|w| {
                welcome::join(
                    &w,
                    &self.kp,
                    &self.keys.init_private,
                    &self.keys.encryption_private,
                    None,
                )
                .map_err(|e| e.to_string())
            });
        match result {
            Ok(k) => {
                let g = Group::from_join(k, self.keys.signature_private);
                self.enter_epoch(g, transition, false, c, n);
            }
            Err(e) => self.invalid(
                transition,
                format!("op 30 welcome could not be processed: {e}"),
                c,
                n,
            ),
        }
    }

    fn execute_transition(&mut self, transition: u16, n: &mut Vec<Notification>) {
        let Some(version) = self.pending_transitions.remove(&transition) else {
            return;
        };
        if version == 0 {
            self.encryptor = None;
            self.decryptors.clear();
            return;
        }
        let Some(g) = &self.group else { return };
        self.encryptor = Some(FrameEncryptor::new(&g.frame_base_key(self.user_id)));
        self.decryptors = members(g)
            .into_iter()
            .filter(|&u| u != self.user_id)
            .map(|u| (u, FrameDecryptor::new(&g.frame_base_key(u))))
            .collect();
        n.push(Notification::TransitionExecuted {
            transition,
            epoch: g.context.epoch,
        });
    }
}

fn members(g: &Group) -> Vec<u64> {
    (0..g.tree.leaf_count())
        .filter_map(|l| g.tree.leaf(l).and_then(|y| y.credential.user_id()))
        .collect()
}
