//! M2 step 7: DAVE frame keys and frame format, mutually with davey.
//!
//! We join davey's group (step 4 setup); then our decryptor decrypts the Opus frames davey
//! encrypted, and davey decrypts the frames we encrypted. This proves that the exporter base
//! (user_id LE), the key ratchet, the nonce, the truncated tag and the frame trailer are the
//! same as davey's (and therefore Discord clients').

use std::num::NonZeroU16;

use davey::{DaveSession, MediaType, ProposalsOperationType};
use rl_dave::dave::{Proposals, create_key_package};
use rl_dave::frame::{FrameDecryptor, FrameEncryptor, SILENCE};
use rl_dave::group::Group;
use rl_dave::mls::{
    Content, Credential, ExternalSender, FramedContent, MlsMessage, Proposal, Sender, Welcome,
};
use rl_dave::tls::Tls;
use rl_dave::{crypto, protection, welcome};

const CHANNEL: u64 = 843280951017996331;
const DAVEY: u64 = 313032342459645952;
const US: u64 = 1177415916884074617;

fn shared_group() -> (DaveSession, Group) {
    let (dc_private, dc_public) = crypto::generate_signature_key();
    let es = ExternalSender {
        signature_key: dc_public,
        credential: Credential { identity: vec![0] },
    }
    .to_bytes();

    let mut d = DaveSession::new(NonZeroU16::new(1).unwrap(), DAVEY, CHANNEL, None).unwrap();
    d.set_external_sender(&es).unwrap();
    let _ = d.create_key_package().unwrap();

    let (kp, keys) = create_key_package(US);
    let content = FramedContent {
        group_id: CHANNEL.to_be_bytes().to_vec(),
        epoch: 0,
        sender: Sender::External(0),
        authenticated_data: vec![],
        content: Content::Proposal(Proposal::Add(kp.clone())),
    };
    let m = protection::build_public_message(content, &dc_private, None, None, None).unwrap();
    let op27 = Proposals::Append(vec![MlsMessage::Public(m)]).to_bytes();
    let cw = d
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], Some(&[US]))
        .unwrap()
        .unwrap();
    let k = welcome::join(
        &Welcome::from_bytes(&cw.welcome.unwrap()).unwrap(),
        &kp,
        &keys.init_private,
        &keys.encryption_private,
        None,
    )
    .unwrap();
    d.process_commit(&cw.commit).unwrap();
    // After the commit Discord announces a transition (op 29 → op 22); ID 0 = apply immediately.
    // davey only sets up the frame keys at this point.
    d.prepare_transition(0, 1).unwrap();
    (d, Group::from_join(k, keys.signature_private))
}

fn opus_frame(i: usize) -> Vec<u8> {
    // Realistic size (20 ms, ~64 kb/s ≈ 160 bytes), content varies per frame.
    (0..160).map(|k| ((k * 31 + i * 7) % 251) as u8).collect()
}

#[test]
fn davey_encrypts_we_decrypt() {
    let (mut d, group) = shared_group();
    let mut decryptor = FrameDecryptor::new(&group.frame_base_key(DAVEY));
    for i in 0..100 {
        let frame = opus_frame(i);
        let encrypted = d.encrypt_opus(&frame).unwrap().into_owned();
        assert_ne!(encrypted, frame);
        assert_eq!(
            decryptor
                .decrypt(&encrypted)
                .unwrap_or_else(|e| panic!("frame {i}: {e}")),
            frame,
            "frame {i}"
        );
    }
}

#[test]
fn we_encrypt_davey_decrypts() {
    let (mut d, group) = shared_group();
    let mut encryptor = FrameEncryptor::new(&group.frame_base_key(US));
    for i in 0..100 {
        let frame = opus_frame(i);
        let encrypted = encryptor.encrypt_opus(&frame).unwrap();
        let decrypted = d
            .decrypt(US, MediaType::AUDIO, &encrypted)
            .unwrap_or_else(|e| panic!("davey could not decrypt frame {i}: {e:?}"));
        assert_eq!(decrypted, frame, "frame {i}");
    }
    // The silence frame passes through unencrypted, and davey accepts it that way too.
    let s = encryptor.encrypt_opus(&SILENCE).unwrap();
    assert_eq!(s, SILENCE);
    assert_eq!(d.decrypt(US, MediaType::AUDIO, &s).unwrap(), SILENCE);
}

#[test]
fn does_not_decrypt_with_another_users_key() {
    let (mut d, group) = shared_group();
    // Try to decrypt davey's frame with OUR base key: the tag must not match.
    let mut wrong = FrameDecryptor::new(&group.frame_base_key(US));
    let encrypted = d.encrypt_opus(&opus_frame(0)).unwrap().into_owned();
    assert!(wrong.decrypt(&encrypted).is_err());
}
