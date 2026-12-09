//! MLS key schedule (RFC 9420 §8), exporter (§8.5) and transcript hashes (§8.2).
//!
//! DAVE's frame keys are derived from the exporter; since PrivateMessage is not used,
//! `encryption_secret` / `sender_data_secret` are derived but not consumed (no secret tree).

use crate::crypto::{self, NH};

/// The secrets of an epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochSecrets {
    pub joiner: [u8; NH],
    pub welcome: [u8; NH],
    pub epoch: [u8; NH],
    pub sender_data: [u8; NH],
    pub encryption: [u8; NH],
    pub exporter: [u8; NH],
    pub external: [u8; NH],
    pub confirmation_key: [u8; NH],
    pub membership_key: [u8; NH],
    pub resumption_psk: [u8; NH],
    pub epoch_authenticator: [u8; NH],
    /// The init_secret of the next epoch.
    pub next_init: [u8; NH],
}

/// §8: derives the epoch secrets from the previous `init_secret`, `commit_secret`, `psk_secret`
/// and the GroupContext bytes of the **new** epoch.
pub fn derive_epoch(init: &[u8], commit: &[u8], psk: &[u8], group_context: &[u8]) -> EpochSecrets {
    let joiner: [u8; NH] =
        crypto::expand_with_label(&crypto::extract(init, commit), b"joiner", group_context, NH)
            .try_into()
            .unwrap();
    derive_from_joiner(&joiner, psk, group_context)
}

/// A member joining with a Welcome takes the `joiner_secret` from GroupSecrets; the rest is the
/// same.
pub fn derive_from_joiner(joiner: &[u8; NH], psk: &[u8], group_context: &[u8]) -> EpochSecrets {
    let intermediate = crypto::extract(joiner, psk);
    let epoch: [u8; NH] = crypto::expand_with_label(&intermediate, b"epoch", group_context, NH)
        .try_into()
        .unwrap();
    let mut s = from_epoch_secret(epoch);
    s.joiner = *joiner;
    s.welcome = crypto::derive_secret(&intermediate, b"welcome");
    s
}

/// The secrets derived from the epoch secret. The group creator starts epoch 0 with a random
/// epoch secret (§11); that epoch has no joiner/welcome (zero).
pub fn from_epoch_secret(epoch: [u8; NH]) -> EpochSecrets {
    let t = |l: &[u8]| crypto::derive_secret(&epoch, l);
    EpochSecrets {
        joiner: [0; NH],
        welcome: [0; NH],
        epoch,
        sender_data: t(b"sender data"),
        encryption: t(b"encryption"),
        exporter: t(b"exporter"),
        external: t(b"external"),
        confirmation_key: t(b"confirm"),
        membership_key: t(b"membership"),
        resumption_psk: t(b"resumption"),
        epoch_authenticator: t(b"authentication"),
        next_init: t(b"init"),
    }
}

/// §8.5 MLS-Exporter(Label, Context, Length).
pub fn export(exporter: &[u8], label: &[u8], context: &[u8], n: usize) -> Vec<u8> {
    let secret = crypto::derive_secret(exporter, label);
    crypto::expand_with_label(&secret, b"exported", &crypto::hash(context), n)
}

/// §8.2 confirmed_transcript_hash = Hash(interim_previous || ConfirmedTranscriptHashInput).
pub fn confirmed_transcript_hash(interim_previous: &[u8], input: &[u8]) -> [u8; NH] {
    let mut v = interim_previous.to_vec();
    v.extend_from_slice(input);
    crypto::hash(&v)
}

/// §8.2 interim_transcript_hash = Hash(confirmed || InterimTranscriptHashInput{confirmation_tag<V>}).
pub fn interim_transcript_hash(confirmed: &[u8], confirmation_tag: &[u8]) -> [u8; NH] {
    let mut w = crate::tls::Writer::default();
    w.opaque(confirmation_tag);
    let mut v = confirmed.to_vec();
    v.extend_from_slice(&w.data);
    crypto::hash(&v)
}

/// §6.1 confirmation_tag = MAC(confirmation_key, confirmed_transcript_hash).
pub fn confirmation_tag(confirmation_key: &[u8], confirmed: &[u8]) -> [u8; NH] {
    crypto::mac(confirmation_key, confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mls::{AuthenticatedContent, GroupContext, SUITE_P256};
    use crate::tls::Tls;
    use serde_json::Value;

    fn h(v: &Value) -> Vec<u8> {
        let s = v.as_str().unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn first(json: &str) -> Value {
        let v: Vec<Value> = serde_json::from_str(json).unwrap();
        v.into_iter().next().unwrap()
    }

    #[test]
    fn mls_key_schedule_vectors() {
        let v = first(include_str!("../tests/data/mls/key-schedule.json"));
        let group = h(&v["group_id"]);
        let mut init = h(&v["initial_init_secret"]);
        let epochs = v["epochs"].as_array().unwrap();
        assert_eq!(epochs.len(), 5);
        for (i, e) in epochs.iter().enumerate() {
            let gc = GroupContext {
                cipher_suite: SUITE_P256,
                group_id: group.clone(),
                epoch: i as u64,
                tree_hash: h(&e["tree_hash"]),
                confirmed_transcript_hash: h(&e["confirmed_transcript_hash"]),
                extensions: vec![],
            };
            let gc_b = gc.to_bytes();
            assert_eq!(gc_b, h(&e["group_context"]), "epoch {i} GroupContext");
            assert_eq!(GroupContext::from_bytes(&gc_b).unwrap(), gc);

            let s = derive_epoch(&init, &h(&e["commit_secret"]), &h(&e["psk_secret"]), &gc_b);
            let checks = [
                ("joiner_secret", s.joiner),
                ("welcome_secret", s.welcome),
                ("sender_data_secret", s.sender_data),
                ("encryption_secret", s.encryption),
                ("exporter_secret", s.exporter),
                ("external_secret", s.external),
                ("confirmation_key", s.confirmation_key),
                ("membership_key", s.membership_key),
                ("resumption_psk", s.resumption_psk),
                ("epoch_authenticator", s.epoch_authenticator),
                ("init_secret", s.next_init),
            ];
            for (name, value) in checks {
                assert_eq!(value.to_vec(), h(&e[name]), "epoch {i} {name}");
            }
            // external_pub = DeriveKeyPair(external_secret).
            assert_eq!(
                crate::hpke::derive_key_pair(&s.external).unwrap().1,
                h(&e["external_pub"]),
                "epoch {i} external_pub"
            );
            // DAVE frame keys come from here, so the exporter is tested separately.
            let x = &e["exporter"];
            assert_eq!(
                export(
                    &s.exporter,
                    // The vector gives the label as text (it looks hex but is not decoded).
                    x["label"].as_str().unwrap().as_bytes(),
                    &h(&x["context"]),
                    x["length"].as_u64().unwrap() as usize
                ),
                h(&x["secret"]),
                "epoch {i} exporter"
            );
            init = s.next_init.to_vec();
        }
    }

    #[test]
    fn mls_transcript_hashes_vector() {
        let v = first(include_str!("../tests/data/mls/transcript-hashes.json"));
        let raw = h(&v["authenticated_content"]);
        let ac = AuthenticatedContent::from_bytes(&raw).unwrap();
        assert_eq!(ac.to_bytes(), raw);

        let confirmed = confirmed_transcript_hash(
            &h(&v["interim_transcript_hash_before"]),
            &ac.confirmed_transcript_input(),
        );
        assert_eq!(confirmed.to_vec(), h(&v["confirmed_transcript_hash_after"]));

        let tag = ac
            .confirmation_tag
            .as_ref()
            .expect("a commit carries a confirmation tag");
        assert_eq!(
            confirmation_tag(&h(&v["confirmation_key"]), &confirmed).to_vec(),
            *tag,
            "confirmation tag = MAC(confirmation_key, confirmed_transcript_hash)"
        );
        assert_eq!(
            interim_transcript_hash(&confirmed, tag).to_vec(),
            h(&v["interim_transcript_hash_after"])
        );
    }
}
