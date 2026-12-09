//! M2 step 1: the real DAVE payloads captured from Discord in M1 are parsed by our TLS/MLS
//! parser and written back **byte for byte identical**. Data: `tests/data/op25.hex`, `op27.hex`.

use rl_dave::dave::{ExternalSenderPackage, Proposals};
use rl_dave::mls::{Content, LeafNodeSource, MlsMessage, Proposal, SUITE_P256, Sender};
use rl_dave::tls::Tls;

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
fn op25_external_sender() {
    let data = hex("op25.hex");
    let es = ExternalSenderPackage::from_bytes(&data).unwrap();
    // P-256 signature key, uncompressed point: 0x04 + 32 + 32.
    assert_eq!(es.signature_key.len(), 65);
    assert_eq!(es.signature_key[0], 0x04);
    assert_eq!(
        es.to_bytes(),
        data,
        "the written-back bytes must be identical"
    );
}

#[test]
fn op27_proposals() {
    let data = hex("op27.hex");
    let proposals = Proposals::from_bytes(&data).unwrap();
    assert_eq!(
        proposals.to_bytes(),
        data,
        "the written-back bytes must be identical"
    );

    let Proposals::Append(messages) = &proposals else {
        panic!("expected append: {proposals:?}");
    };
    assert_eq!(messages.len(), 1, "there was one person in the channel");
    let MlsMessage::Public(m) = &messages[0] else {
        panic!("expected a PublicMessage");
    };
    // The proposal is made by Discord's external sender; epoch 0 (no group yet).
    assert_eq!(m.content.sender, Sender::External(0));
    assert_eq!(m.content.epoch, 0);
    assert!(m.membership_tag.is_none() && m.confirmation_tag.is_none());

    let Content::Proposal(Proposal::Add(kp)) = &m.content.content else {
        panic!("expected an Add proposal");
    };
    assert_eq!(kp.cipher_suite, SUITE_P256);
    assert_eq!(kp.leaf_node.credential.user_id(), Some(USER_IN_CHANNEL));
    assert!(matches!(
        kp.leaf_node.source,
        LeafNodeSource::KeyPackage { .. }
    ));
    // The HPKE init and encryption keys are P-256 points too.
    assert_eq!(kp.init_key.len(), 65);
    assert_eq!(kp.leaf_node.encryption_key.len(), 65);
}

/// M2 step 3d: the signatures of Discord's real messages are verified with our code.
#[test]
fn op27_signatures_valid_and_group_id_is_channel() {
    use rl_dave::protection;

    let es = ExternalSenderPackage::from_bytes(&hex("op25.hex")).unwrap();
    let Proposals::Append(messages) = Proposals::from_bytes(&hex("op27.hex")).unwrap() else {
        panic!("expected append");
    };
    let MlsMessage::Public(m) = &messages[0] else {
        panic!("expected a PublicMessage");
    };

    // External sender's proposal: no GroupContext in FramedContentTBS, no membership tag.
    protection::verify_public_message(m, &es.signature_key, None, None)
        .expect("the op 27 proposal must be signed with the Discord key from op 25");

    // A corrupted signature must be rejected.
    let mut corrupt = m.clone();
    corrupt.content.epoch += 1;
    assert!(protection::verify_public_message(&corrupt, &es.signature_key, None, None).is_err());

    // The key package in the proposal: signed with its own leaf key (KeyPackageTBS + LeafNodeTBS).
    let Content::Proposal(Proposal::Add(kp)) = &m.content.content else {
        panic!("expected Add");
    };
    protection::verify_key_package(kp)
        .expect("the key package of the member in the channel must be valid");

    // DAVE group ID = channel ID (u64, big-endian). We create the same in step 5.
    assert_eq!(
        m.content.group_id,
        843280951017996331u64.to_be_bytes().to_vec(),
        "group ID: {:02x?}",
        m.content.group_id
    );
}
