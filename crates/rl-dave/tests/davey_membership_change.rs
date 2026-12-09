//! M2 step 6: membership changes with davey, epoch by epoch:
//!
//! - epoch 0→1→2: we create the group, Discord proposes davey 1 and davey 2, we commit.
//! - epoch 2→3: Discord removes davey 2 (Remove), **we** commit → we generate a path (TreeKEM);
//!   davey 1 decrypts our path.
//! - epoch 3→4: Discord proposes davey 3, **davey 1** commits; we process its commit, davey 3
//!   joins with davey's welcome.
//! - epoch 4→5: Discord removes davey 3, **davey 1** commits (path); we decrypt davey's path with
//!   the leaf key we refreshed in epoch 3.
//!
//! In every epoch all members must have the same epoch authenticator.

use std::num::NonZeroU16;

use davey::{DaveSession, ProposalsOperationType};
use rl_dave::dave::{Proposals, create_key_package};
use rl_dave::group::{CommitOutcome, Group, external_senders_extension};
use rl_dave::mls::{
    Content, Credential, ExternalSender, FramedContent, KeyPackage, MlsMessage, Proposal,
    PublicMessage, Sender,
};
use rl_dave::tls::Tls;
use rl_dave::{crypto, protection};

const CHANNEL: u64 = 843280951017996331;
const US: u64 = 1177415916884074617;

struct Discord {
    es: Vec<u8>,
    public: Vec<u8>,
    private: [u8; 32],
}

impl Discord {
    fn new() -> Self {
        let (private, public) = crypto::generate_signature_key();
        let es = ExternalSender {
            signature_key: public.clone(),
            credential: Credential { identity: vec![0] },
        }
        .to_bytes();
        Discord {
            es,
            public,
            private,
        }
    }

    /// op 27 (append) payload.
    fn proposal(&self, epoch: u64, proposal: Proposal) -> Vec<u8> {
        let content = FramedContent {
            group_id: CHANNEL.to_be_bytes().to_vec(),
            epoch,
            sender: Sender::External(0),
            authenticated_data: vec![],
            content: Content::Proposal(proposal),
        };
        let m = protection::build_public_message(content, &self.private, None, None, None).unwrap();
        Proposals::Append(vec![MlsMessage::Public(m)]).to_bytes()
    }
}

fn public_messages(op27: &[u8]) -> Vec<PublicMessage> {
    let Proposals::Append(m) = Proposals::from_bytes(op27).unwrap() else {
        panic!("expected append")
    };
    m.into_iter()
        .map(|m| match m {
            MlsMessage::Public(a) => a,
            d => panic!("{d:?}"),
        })
        .collect()
}

fn davey(user_id: u64, d: &Discord) -> (DaveSession, KeyPackage) {
    let mut s = DaveSession::new(NonZeroU16::new(1).unwrap(), user_id, CHANNEL, None).unwrap();
    s.set_external_sender(&d.es).unwrap();
    let kp = KeyPackage::from_bytes(&s.create_key_package().unwrap()).unwrap();
    (s, kp)
}

fn assert_same(epoch: u64, us: &Group, others: &[(&str, &DaveSession)]) {
    assert_eq!(us.context.epoch, epoch, "our epoch");
    for (name, d) in others {
        assert_eq!(d.epoch().map(|e| e.as_u64()), Some(epoch), "{name} epoch");
        assert_eq!(
            d.get_epoch_authenticator().unwrap().as_slice(),
            &us.secrets.epoch_authenticator[..],
            "epoch {epoch}: {name} epoch authenticator"
        );
    }
}

fn leaf_index(g: &Group, user_id: u64) -> u32 {
    (0..g.tree.leaf_count())
        .find(|&l| g.tree.leaf(l).and_then(|y| y.credential.user_id()) == Some(user_id))
        .unwrap()
}

#[test]
fn add_remove_commits_both_ways() {
    const D1: u64 = 101;
    const D2: u64 = 102;
    const D3: u64 = 103;
    let discord = Discord::new();
    let es = ExternalSender::from_bytes(&discord.es).unwrap();

    let (kp_us, keys_us) = create_key_package(US);
    let mut us = Group::create(
        CHANNEL.to_be_bytes().to_vec(),
        &kp_us,
        &keys_us,
        vec![external_senders_extension(&es)],
    );

    // 0→1→2: davey 1 and 2 join with our commits.
    let (mut d1, kp1) = davey(D1, &discord);
    let h = us
        .commit_external_proposals(
            &public_messages(&discord.proposal(0, Proposal::Add(kp1))),
            &discord.public,
        )
        .unwrap();
    d1.process_welcome(h.welcome.as_ref().unwrap(), None)
        .unwrap();
    us = h.next;
    assert_same(1, &us, &[("davey 1", &d1)]);

    let (mut d2, kp2) = davey(D2, &discord);
    let op27 = discord.proposal(1, Proposal::Add(kp2));
    let h = us
        .commit_external_proposals(&public_messages(&op27), &discord.public)
        .unwrap();
    let _ = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap();
    d1.process_commit(&h.commit).unwrap();
    d2.process_welcome(h.welcome.as_ref().unwrap(), None)
        .unwrap();
    us = h.next;
    assert_same(2, &us, &[("davey 1", &d1), ("davey 2", &d2)]);

    // 2→3: davey 2 leaves; we commit (path). davey 1 decrypts our path.
    let op27 = discord.proposal(
        2,
        Proposal::Remove {
            leaf: leaf_index(&us, D2),
        },
    );
    let h = us
        .commit_external_proposals(&public_messages(&op27), &discord.public)
        .unwrap_or_else(|e| panic!("Remove commit: {e}"));
    assert!(h.welcome.is_none());
    let MlsMessage::Public(m) = MlsMessage::from_bytes(&h.commit).unwrap() else {
        panic!()
    };
    let Content::Commit(c) = &m.content.content else {
        panic!()
    };
    assert!(
        c.path.is_some(),
        "a commit containing a Remove must carry a path"
    );
    let _ = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap();
    d1.process_commit(&h.commit)
        .unwrap_or_else(|e| panic!("davey 1 rejected our Remove commit: {e:?}"));
    us = h.next;
    assert_same(3, &us, &[("davey 1", &d1)]);
    assert_eq!(us.tree.leaf_count(), 2, "the tree was truncated");

    // 3→4: davey 3 is added; this time davey 1 commits, we process it.
    let (mut d3, kp3) = davey(D3, &discord);
    let op27 = discord.proposal(3, Proposal::Add(kp3));
    let cw = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap()
        .expect("davey 1 must create a commit");
    let outcome = us
        .process_commit(&cw.commit, &public_messages(&op27), &discord.public)
        .unwrap_or_else(|e| panic!("could not process davey 1's Add commit: {e}"));
    let CommitOutcome::NewEpoch(g) = outcome else {
        panic!("we were not removed")
    };
    us = *g;
    d1.process_commit(&cw.commit).unwrap();
    d3.process_welcome(&cw.welcome.unwrap(), None).unwrap();
    assert_same(4, &us, &[("davey 1", &d1), ("davey 3", &d3)]);

    // 4→5: davey 3 leaves; davey 1 commits (path), we decrypt its path.
    let op27 = discord.proposal(
        4,
        Proposal::Remove {
            leaf: leaf_index(&us, D3),
        },
    );
    let cw = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap()
        .expect("davey 1 must create a commit");
    let CommitOutcome::NewEpoch(g) = us
        .process_commit(&cw.commit, &public_messages(&op27), &discord.public)
        .unwrap_or_else(|e| panic!("could not process davey 1's Remove commit: {e}"))
    else {
        panic!("we were not removed")
    };
    us = *g;
    d1.process_commit(&cw.commit).unwrap();
    assert_same(5, &us, &[("davey 1", &d1)]);
    us.tree.verify(&us.context.group_id).unwrap();
}

#[test]
fn commit_removing_us_and_corrupt_commit() {
    const D1: u64 = 201;
    let discord = Discord::new();
    let es = ExternalSender::from_bytes(&discord.es).unwrap();

    // davey 1 creates the group (epoch 0), we are added and join (epoch 1).
    let (mut d1, _) = davey(D1, &discord);
    let (kp_us, keys_us) = create_key_package(US);
    let op27 = discord.proposal(0, Proposal::Add(kp_us.clone()));
    let cw = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap()
        .unwrap();
    let k = rl_dave::welcome::join(
        &rl_dave::mls::Welcome::from_bytes(&cw.welcome.unwrap()).unwrap(),
        &kp_us,
        &keys_us.init_private,
        &keys_us.encryption_private,
        None,
    )
    .unwrap();
    d1.process_commit(&cw.commit).unwrap();
    let us = Group::from_join(k, keys_us.signature_private);
    assert_same(1, &us, &[("davey 1", &d1)]);
    let _ = es;

    // Discord removes us, davey commits.
    let op27 = discord.proposal(1, Proposal::Remove { leaf: us.own_leaf });
    let cw = d1
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap()
        .unwrap();
    let proposals = public_messages(&op27);

    // A corrupted commit (signature) must be rejected.
    let mut corrupt = cw.commit.clone();
    let last = corrupt.len() - 40;
    corrupt[last] ^= 1;
    assert!(
        us.process_commit(&corrupt, &proposals, &discord.public)
            .is_err()
    );

    // A commit cannot be processed without the proposals (the reference cannot be resolved).
    assert!(us.process_commit(&cw.commit, &[], &discord.public).is_err());

    assert!(matches!(
        us.process_commit(&cw.commit, &proposals, &discord.public)
            .unwrap(),
        CommitOutcome::Removed
    ));
}
