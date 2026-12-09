//! Discord voice gateway (WSS), UDP + IP discovery, RTP and transport encryption.
//!
//! Plan components: [B][C][D] (see `docs/rezaletlink-plan.md`, protocol notes
//! `docs/ses-agi-dave-notlari.md`).
//!
//! The crate's input is the same information the bot gives Lavalink with the `voice` PATCH
//! ([`VoiceInfo`]): it never talks to the Discord main gateway. That is the bot's job; in testing
//! `rl-tools connect` does it.

pub mod address;
pub mod binary;
pub mod close_code;
pub mod connection;
pub mod ip_discovery;
pub mod mode;
pub mod opcode;
pub mod rtp;

pub use connection::{Config, Event, OutgoingMessage, VoiceInfo, redact_for_log, run};

/// Plan letters of the crate.
pub const COMPONENTS: &str = "[B][C][D]";

/// Installs the `ring` crypto provider for TLS. May be called more than once.
///
/// rustls 0.23 does not pick a provider by itself; `ring` is used because `aws-lc-rs` needs
/// cmake/NASM on Windows.
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
