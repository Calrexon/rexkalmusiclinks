//! M2 step 8 (before): the DAVE session state machine against davey, in a test that imitates the
//! voice gateway. Opcode payloads have the shape discord.js + davey actually send.

use std::num::NonZeroU16;

use davey::{DaveSession as DaveySession, MediaType, ProposalsOperationType};
use rl_dave::dave::Proposals;
use rl_dave::mls::{
    Content, Credential, ExternalSender, FramedContent, MlsMessage, Proposal, Sender,
};
use rl_dave::session::{
    DaveSession, Notification, OP_COMMIT_WELCOME, OP_KEY_PACKAGE, OP_READY, Output,
};
use rl_dave::tls::{Reader, Tls};
use rl_dave::{crypto, protection};
use serde_json::json;

const CHANNEL: u64 = 843280951017996331;
const US: u64 = 1177415916884074617;
const DAVEY: u64 = 313032342459645952;

struct Gateway {
    es: Vec<u8>,
    private: [u8; 32],
}

impl Gateway {
    fn new() -> Self {
        let (private, public) = crypto::generate_signature_key();
        let es = ExternalSender {
            signature_key: public,
            credential: Credential { identity: vec![0] },
        }
        .to_bytes();
        Gateway { es, private }
    }

    /// op 27 payload: proposals adding the given key packages.
    fn add(&self, epoch: u64, packages: &[&[u8]]) -> Vec<u8> {
        let m = packages
            .iter()
            .map(|kp| {
                let content = FramedContent {
                    group_id: CHANNEL.to_be_bytes().to_vec(),
                    epoch,
                    sender: Sender::External(0),
                    authenticated_data: vec![],
                    content: Content::Proposal(Proposal::Add(
                        rl_dave::mls::KeyPackage::from_bytes(kp).unwrap(),
                    )),
                };
                MlsMessage::Public(
                    protection::build_public_message(content, &self.private, None, None, None)
                        .unwrap(),
                )
            })
            .collect();
        Proposals::Append(m).to_bytes()
    }
}

fn kp_output(c: &[Output]) -> Vec<u8> {
    c.iter()
        .find_map(|x| match x {
            Output::Binary { op, payload } if *op == OP_KEY_PACKAGE => Some(payload.clone()),
            _ => None,
        })
        .expect("expected op 26")
}

fn setup_davey(g: &Gateway) -> (DaveySession, Vec<u8>) {
    let mut d = DaveySession::new(NonZeroU16::new(1).unwrap(), DAVEY, CHANNEL, None).unwrap();
    d.set_external_sender(&g.es).unwrap();
    let kp = d.create_key_package().unwrap();
    (d, kp)
}

fn tid(payload: &[u8], t: u16) -> Vec<u8> {
    let mut v = t.to_be_bytes().to_vec();
    v.extend_from_slice(payload);
    v
}

fn frames_both_ways(us: &mut DaveSession, d: &mut DaveySession) {
    for i in 0..10u8 {
        let frame = vec![i; 120];
        let s = d.encrypt_opus(&frame).unwrap().into_owned();
        let dec = us.decryptors.get_mut(&DAVEY).expect("decryptor for davey");
        assert_eq!(dec.decrypt(&s).unwrap(), frame);
        let s = us
            .encryptor
            .as_mut()
            .expect("encryptor")
            .encrypt_opus(&frame)
            .unwrap();
        assert_eq!(d.decrypt(US, MediaType::AUDIO, &s).unwrap(), frame);
    }
}

#[test]
fn davey_commits_we_join_with_welcome() {
    let g = Gateway::new();
    let (mut us, c) = DaveSession::new(1, US, CHANNEL);
    let our_kp = kp_output(&c);
    let (mut d, _) = setup_davey(&g);
    us.binary(25, &g.es);

    // The gateway proposes our key package; davey commits. Since the proposal we receive contains
    // our own package, we must not create a commit.
    let op27 = g.add(0, &[&our_kp]);
    let (c, _) = us.binary(27, &op27);
    assert!(c.is_empty(), "we do not commit our own addition: {c:?}");
    let cw = d
        .process_proposals(ProposalsOperationType::APPEND, &op27[1..], None)
        .unwrap()
        .unwrap();

    // The gateway picks davey's commit: op 29 to davey, op 30 to us (transition 5).
    d.process_commit(&cw.commit).unwrap();
    let (c, n) = us.binary(30, &tid(&cw.welcome.unwrap(), 5));
    assert!(
        n.iter()
            .any(|x| matches!(x, Notification::Epoch { epoch: 1, .. })),
        "{n:?}"
    );
    assert_eq!(
        c,
        vec![Output::TransitionId {
            op: OP_READY,
            transition: 5
        }]
    );
    assert_eq!(us.members(), vec![DAVEY, US]);

    // op 22: the transition is executed, the frame keys take effect.
    d.prepare_transition(5, 1).unwrap();
    d.execute_transition(5).unwrap();
    let (_, n) = us.json(22, &json!({"transition_id": 5}));
    assert!(
        n.iter()
            .any(|x| matches!(x, Notification::TransitionExecuted { transition: 5, .. }))
    );
    frames_both_ways(&mut us, &mut d);

    // When the channel empties (op 24 epoch=1) the old frame keys must be deleted.
    us.json(24, &json!({"epoch": 1, "protocol_version": 1}));
    assert!(us.encryptor.is_none() && us.decryptors.is_empty());
}

#[test]
fn our_commit_is_chosen_davey_joins_with_welcome() {
    let g = Gateway::new();
    let (mut us, _) = DaveSession::new(1, US, CHANNEL);
    let (mut d, davey_kp) = setup_davey(&g);
    us.binary(25, &g.es);

    let op27 = g.add(0, &[&davey_kp]);
    let (c, _) = us.binary(27, &op27);
    let [
        Output::Binary {
            op: OP_COMMIT_WELCOME,
            payload,
        },
    ] = c.as_slice()
    else {
        panic!("expected op 28: {c:?}");
    };
    // op 28 = commit (MLSMessage) ‖ welcome: split in two like the gateway does.
    let mut r = Reader::new(payload);
    MlsMessage::decode(&mut r).unwrap();
    let welcome = &payload[payload.len() - r.remaining()..];
    let commit = &payload[..payload.len() - r.remaining()];

    let (c, n) = us.binary(29, &tid(commit, 7));
    assert!(
        n.iter().any(|x| matches!(
            x,
            Notification::Epoch {
                epoch: 1,
                our_commit: true,
                ..
            }
        )),
        "{n:?}"
    );
    assert_eq!(
        c,
        vec![Output::TransitionId {
            op: OP_READY,
            transition: 7
        }]
    );
    d.process_welcome(welcome, None).unwrap();

    d.prepare_transition(7, 1).unwrap();
    d.execute_transition(7).unwrap();
    us.json(22, &json!({"transition_id": 7}));
    assert_eq!(
        d.get_epoch_authenticator().unwrap().as_slice(),
        &us.group().unwrap().secrets.epoch_authenticator[..]
    );
    frames_both_ways(&mut us, &mut d);
}

#[test]
fn prepare_epoch_1_starts_over() {
    let g = Gateway::new();
    let (mut us, c0) = DaveSession::new(1, US, CHANNEL);
    us.binary(25, &g.es);
    let (c, n) = us.json(24, &json!({"epoch": 1, "protocol_version": 1}));
    let new_kp = kp_output(&c);
    assert_ne!(new_kp, kp_output(&c0), "a new key package must be created");
    assert!(n.iter().any(|x| matches!(x, Notification::Reset { .. })));
}
