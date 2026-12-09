//! Interop tests with davey (test-only dependency, decision 05.11.2026).
//!
//! The first test here does not prove our code but that the real DAVE bytes we captured from
//! Discord in M1 (op 25 External Sender, op 27 Proposals) are correct and that davey can be used
//! as the counterpart. As `rl-dave` is written, the same data is fed first to our parser, then to
//! mutual commit/welcome and frame encryption with davey.
//!
//! Data: `tests/data/op25.hex`, `op27.hex` — RezaletTEST, 05.11.2026, with one person in the
//! channel (`docs/ses-agi-dave-notlari.md` §8). Their contents are public MLS material.

use std::num::NonZeroU16;

use davey::{DaveSession, ProposalsOperationType};
use rl_dave::mls::{Content, KeyPackage, MlsMessage, Sender, Welcome};
use rl_dave::tls::Tls;

const BOT: u64 = 1177415916884074617; // RezaletBotTest
const CHANNEL: u64 = 843280951017996331; // RezaletTEST voice channel
const USER_IN_CHANNEL: u64 = 313032342459645952;

fn hex(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let text = text.trim();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn captured_external_sender_and_proposals_are_valid() {
    let mut session = DaveSession::new(NonZeroU16::new(1).unwrap(), BOT, CHANNEL, None).unwrap();

    // op 25: the frame header (sequence + opcode) is already stripped; the payload is directly
    // an ExternalSender.
    session
        .set_external_sender(&hex("op25.hex"))
        .expect("op 25 must be a valid ExternalSender");
    // A key package must exist to be able to create the group (the one sent to Discord with op 26).
    let key_package = session.create_key_package().unwrap();
    assert!(!key_package.is_empty());

    // op 27: [operation type u8][VLBytes proposals]. 0 = APPEND.
    let op27 = hex("op27.hex");
    assert_eq!(op27[0], ProposalsOperationType::APPEND as u8);
    let result = session
        .process_proposals(
            ProposalsOperationType::APPEND,
            &op27[1..],
            Some(&[USER_IN_CHANNEL]),
        )
        .expect("op 27 proposals must be processable");
    let commit = result.expect("a commit adding the member in the channel must be created");
    assert!(!commit.commit.is_empty());
    assert!(
        commit.welcome.is_some(),
        "a welcome must be created for the new member"
    );
}

/// The key package, commit and welcome produced by davey are parsed by our parser and written
/// back to the same bytes (structures not in the Discord capture: UpdatePath, Welcome…).
#[test]
fn davey_outputs_round_trip_in_our_parser() {
    let mut session = DaveSession::new(NonZeroU16::new(1).unwrap(), BOT, CHANNEL, None).unwrap();
    session.set_external_sender(&hex("op25.hex")).unwrap();

    let kp = session.create_key_package().unwrap();
    // The op 26 payload is NOT wrapped in an MLSMessage, it is a bare KeyPackage.
    let kp_m = KeyPackage::from_bytes(&kp).expect("the key package (op 26 payload) must parse");
    assert_eq!(kp_m.leaf_node.credential.user_id(), Some(BOT));
    assert_eq!(kp_m.to_bytes(), kp);

    let op27 = hex("op27.hex");
    let cw = session
        .process_proposals(
            ProposalsOperationType::APPEND,
            &op27[1..],
            Some(&[USER_IN_CHANNEL]),
        )
        .unwrap()
        .unwrap();

    let commit = MlsMessage::from_bytes(&cw.commit).expect("the commit must parse");
    assert_eq!(commit.to_bytes(), cw.commit);
    let MlsMessage::Public(m) = &commit else {
        panic!("the commit must be a PublicMessage");
    };
    assert_eq!(
        m.content.sender,
        Sender::Member(0),
        "the group creator is leaf 0"
    );
    let Content::Commit(c) = &m.content.content else {
        panic!("expected commit content");
    };
    // RFC 9420 §12.4: a commit with only Adds does not require a path; davey does not send one.
    // (Commits with Update/Remove require a path — that is tested in step 6.)
    assert!(c.path.is_none(), "a commit with only Adds carries no path");
    assert!(m.confirmation_tag.is_some() && m.membership_tag.is_some());

    let welcome = cw.welcome.unwrap();
    // The commit comes inside an MLSMessage, the Welcome bare (unwrapped).
    let w = Welcome::from_bytes(&welcome).expect("the welcome must parse");
    assert_eq!(w.secrets.len(), 1, "a single new member");
    assert_eq!(w.to_bytes(), welcome);
}
