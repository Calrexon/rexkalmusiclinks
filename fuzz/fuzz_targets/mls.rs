//! MLS / DAVE structures (TLS presentation language). The first byte picks the type; whatever
//! decodes must encode back to something that decodes again.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_dave::tls::Tls;
use rl_dave::{dave, mls, ratchet, welcome};

fn check<T: Tls>(data: &[u8]) {
    if let Ok(x) = T::from_bytes(data) {
        let bytes = x.to_bytes();
        assert!(
            T::from_bytes(&bytes).is_ok(),
            "re-encoded value does not decode"
        );
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else {
        return;
    };
    match kind % 16 {
        0 => check::<mls::MlsMessage>(data),
        1 => check::<mls::Welcome>(data),
        2 => check::<mls::Commit>(data),
        3 => check::<mls::Proposal>(data),
        4 => check::<mls::PublicMessage>(data),
        5 => check::<mls::KeyPackage>(data),
        6 => check::<mls::LeafNode>(data),
        7 => check::<mls::ExternalSender>(data),
        8 => check::<mls::GroupContext>(data),
        9 => check::<mls::UpdatePath>(data),
        10 => check::<ratchet::RatchetTree>(data),
        11 => check::<welcome::GroupInfo>(data),
        12 => check::<welcome::GroupSecrets>(data),
        13 => check::<dave::Proposals>(data),
        14 => check::<mls::AuthenticatedContent>(data),
        _ => check::<mls::FramedContent>(data),
    }
});
