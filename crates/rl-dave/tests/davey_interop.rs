//! M2 step 4: we join davey's group with **our** key package.
//!
//! Since only Discord can sign a real op 27, the test plays the "Discord" role: its own External
//! Sender key signs the proposal adding our key package (op 25 / op 27 formats same as the M1
//! capture). davey processes the proposal and produces commit + welcome; we join with the
//! welcome, davey applies its own commit. Both sides must have the same epoch and epoch
//! authenticator.

use std::num::NonZeroU16;

use davey::{DaveSession, ProposalsOperationType};
use rl_dave::dave::{Proposals, create_key_package};
use rl_dave::mls::{
    Content, Credential, ExternalSender, FramedContent, MlsMessage, Proposal, Sender, Welcome,
};
use rl_dave::tls::Tls;
use rl_dave::{crypto, protection, welcome};

const CHANNEL: u64 = 843280951017996331;
const DAVEY: u64 = 111; // the first member in the group (davey)
const US: u64 = 1177415916884074617; // RezaletBotTest

/// Fake "Discord": External Sender (op 25 payload) and signature key.
fn fake_discord() -> (Vec<u8>, [u8; 32]) {
    let (private, public) = crypto::generate_signature_key();
    let es = ExternalSender {
        signature_key: public,
        credential: Credential { identity: vec![0] }, // as in the real op 25
    };
    (es.to_bytes(), private)
}

/// op 27 (append) payload: from the external sender, epoch 0, group = channel ID (u64 BE).
fn add_proposal(kp: rl_dave::mls::KeyPackage, discord_private: &[u8]) -> Vec<u8> {
    add_proposal_epoch(kp, discord_private, 0)
}

fn add_proposal_epoch(kp: rl_dave::mls::KeyPackage, discord_private: &[u8], epoch: u64) -> Vec<u8> {
    let content = FramedContent {
        group_id: CHANNEL.to_be_bytes().to_vec(),
        epoch,
        sender: Sender::External(0),
        authenticated_data: vec![],
        content: Content::Proposal(Proposal::Add(kp)),
    };
    let m = protection::build_public_message(content, discord_private, None, None, None).unwrap();
    Proposals::Append(vec![MlsMessage::Public(m)]).to_bytes()
}

#[test]
fn we_join_davey_group_with_our_key_package() {
    let (es, discord_private) = fake_discord();

    let mut davey = DaveSession::new(NonZeroU16::new(1).unwrap(), DAVEY, CHANNEL, None).unwrap();
    davey.set_external_sender(&es).unwrap();
    let _ = davey.create_key_package().unwrap();

    // Our key package (op 26 payload) — must be valid from davey's point of view too.
    let (kp, keys) = create_key_package(US);
    protection::verify_key_package(&kp).unwrap();

    let op27 = add_proposal(kp.clone(), &discord_private);
    let cw = davey
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], Some(&[US]))
        .expect("davey must accept our key package")
        .expect("davey must create a commit");
    let welcome_msg = Welcome::from_bytes(&cw.welcome.expect("a welcome must be created")).unwrap();

    // Us: join with the welcome (the tree from the GroupInfo's ratchet_tree extension).
    let k = welcome::join(
        &welcome_msg,
        &kp,
        &keys.init_private,
        &keys.encryption_private,
        None,
    )
    .unwrap_or_else(|e| panic!("we could not join: {e}"));
    assert_eq!(k.group_context.group_id, CHANNEL.to_be_bytes().to_vec());
    assert_eq!(k.tree.leaf_count(), 2);
    assert_eq!(k.tree.leaf(0).unwrap().credential.user_id(), Some(DAVEY));
    assert_eq!(
        k.tree.leaf(k.own_leaf).unwrap().credential.user_id(),
        Some(US)
    );

    // davey: applies its own commit, which would arrive with Discord's op 29.
    davey
        .process_commit(&cw.commit)
        .expect("davey must apply its own commit");

    assert_eq!(
        davey.epoch().map(|e| e.as_u64()),
        Some(k.group_context.epoch)
    );
    assert_eq!(
        davey.get_epoch_authenticator().unwrap().as_slice(),
        &k.secrets.epoch_authenticator[..],
        "both sides must have the same epoch authenticator"
    );
}

/// M2 step 5: **we** create the group (the bot enters the channel first), commit Discord's
/// proposal adding davey, and davey joins with our welcome.
#[test]
fn davey_joins_our_group_with_welcome() {
    use rl_dave::group::{Group, external_senders_extension};

    let (es_b, discord_private) = fake_discord();
    let es = ExternalSender::from_bytes(&es_b).unwrap();

    let (kp_us, keys_us) = create_key_package(US);
    let group = Group::create(
        CHANNEL.to_be_bytes().to_vec(),
        &kp_us,
        &keys_us,
        vec![external_senders_extension(&es)],
    );
    assert_eq!(group.context.epoch, 0);

    let mut davey = DaveSession::new(NonZeroU16::new(1).unwrap(), DAVEY, CHANNEL, None).unwrap();
    davey.set_external_sender(&es_b).unwrap();
    let kp_davey =
        rl_dave::mls::KeyPackage::from_bytes(&davey.create_key_package().unwrap()).unwrap();

    // Discord: the proposal adding davey (op 27) — we will commit it.
    let Proposals::Append(messages) =
        Proposals::from_bytes(&add_proposal(kp_davey, &discord_private)).unwrap()
    else {
        panic!("expected append");
    };
    let proposals: Vec<_> = messages
        .into_iter()
        .map(|m| match m {
            MlsMessage::Public(a) => a,
            d => panic!("{d:?}"),
        })
        .collect();
    let pending = group
        .commit_external_proposals(&proposals, &es.signature_key)
        .unwrap_or_else(|e| panic!("could not create commit: {e}"));

    // The commit round-trips in our parser; so does the welcome.
    assert_eq!(
        MlsMessage::from_bytes(&pending.commit).unwrap().to_bytes(),
        pending.commit
    );
    let w = pending.welcome.as_ref().expect("a welcome must be created");
    assert_eq!(Welcome::from_bytes(w).unwrap().to_bytes(), *w);

    davey
        .process_welcome(w, Some(&[US, DAVEY]))
        .unwrap_or_else(|e| panic!("davey rejected our welcome: {e:?}"));

    let new = &pending.next;
    assert_eq!(new.context.epoch, 1);
    assert_eq!(davey.epoch().map(|e| e.as_u64()), Some(1));
    assert_eq!(
        davey.get_epoch_authenticator().unwrap().as_slice(),
        &new.secrets.epoch_authenticator[..],
        "both sides must have the same epoch authenticator"
    );
}

/// M2 step 5 (continued): davey processes our commit **while an existing member** of the group —
/// signature, membership tag, confirmation tag and proposal references pass davey's verification.
/// The same commit adds a third member (davey 2); it also joins with our welcome.
#[test]
fn existing_member_davey_processes_our_commit() {
    use rl_dave::group::{Group, external_senders_extension};

    let (es_b, discord_private) = fake_discord();
    let es = ExternalSender::from_bytes(&es_b).unwrap();
    let public_proposals = |op27: &[u8]| -> Vec<rl_dave::mls::PublicMessage> {
        let Proposals::Append(m) = Proposals::from_bytes(op27).unwrap() else {
            panic!()
        };
        m.into_iter()
            .map(|m| match m {
                MlsMessage::Public(a) => a,
                d => panic!("{d:?}"),
            })
            .collect()
    };

    let (kp_us, keys_us) = create_key_package(US);
    let group0 = Group::create(
        CHANNEL.to_be_bytes().to_vec(),
        &kp_us,
        &keys_us,
        vec![external_senders_extension(&es)],
    );

    // Epoch 0 -> 1: davey 1 joins.
    let mut d1 = DaveSession::new(NonZeroU16::new(1).unwrap(), DAVEY, CHANNEL, None).unwrap();
    d1.set_external_sender(&es_b).unwrap();
    let kp1 = rl_dave::mls::KeyPackage::from_bytes(&d1.create_key_package().unwrap()).unwrap();
    let h1 = group0
        .commit_external_proposals(
            &public_proposals(&add_proposal(kp1, &discord_private)),
            &es.signature_key,
        )
        .unwrap();
    d1.process_welcome(h1.welcome.as_ref().unwrap(), Some(&[US, DAVEY]))
        .unwrap();
    let group1 = h1.next;

    // Epoch 1 -> 2: Discord proposes davey 2; the proposal goes to both existing members.
    const DAVEY2: u64 = 222;
    let mut d2 = DaveSession::new(NonZeroU16::new(1).unwrap(), DAVEY2, CHANNEL, None).unwrap();
    d2.set_external_sender(&es_b).unwrap();
    let kp2 = rl_dave::mls::KeyPackage::from_bytes(&d2.create_key_package().unwrap()).unwrap();
    let op27 = add_proposal_epoch(kp2, &discord_private, 1);

    let h2 = group1
        .commit_external_proposals(&public_proposals(&op27), &es.signature_key)
        .unwrap();
    // davey 1 also processes the proposal (creates its own commit), but Discord picked ours:
    let _ = d1
        .process_proposals(
            ProposalsOperationType::APPEND,
            &op27[1..],
            Some(&[US, DAVEY, DAVEY2]),
        )
        .unwrap();
    d1.process_commit(&h2.commit)
        .unwrap_or_else(|e| panic!("davey 1 rejected our commit: {e:?}"));
    d2.process_welcome(h2.welcome.as_ref().unwrap(), Some(&[US, DAVEY, DAVEY2]))
        .unwrap_or_else(|e| panic!("davey 2 rejected our welcome: {e:?}"));

    let us = &h2.next;
    assert_eq!(us.context.epoch, 2);
    for (name, d) in [("davey 1", &d1), ("davey 2", &d2)] {
        assert_eq!(d.epoch().map(|e| e.as_u64()), Some(2), "{name} epoch");
        assert_eq!(
            d.get_epoch_authenticator().unwrap().as_slice(),
            &us.secrets.epoch_authenticator[..],
            "{name} epoch authenticator"
        );
    }
}
