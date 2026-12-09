//! Voice gateway opcodes (v8). Source: `docs/ses-agi-dave-notlari.md` §3.

pub const IDENTIFY: u8 = 0;
pub const SELECT_PROTOCOL: u8 = 1;
pub const READY: u8 = 2;
pub const HEARTBEAT: u8 = 3;
pub const SESSION_DESCRIPTION: u8 = 4;
pub const SPEAKING: u8 = 5;
pub const HEARTBEAT_ACK: u8 = 6;
pub const RESUME: u8 = 7;
pub const HELLO: u8 = 8;
pub const RESUMED: u8 = 9;
pub const CLIENTS_CONNECT: u8 = 11;
pub const CLIENT_DISCONNECT: u8 = 13;
pub const DAVE_PREPARE_TRANSITION: u8 = 21;
pub const DAVE_EXECUTE_TRANSITION: u8 = 22;
pub const DAVE_TRANSITION_READY: u8 = 23;
pub const DAVE_PREPARE_EPOCH: u8 = 24;
pub const DAVE_MLS_EXTERNAL_SENDER: u8 = 25;
pub const DAVE_MLS_KEY_PACKAGE: u8 = 26;
pub const DAVE_MLS_PROPOSALS: u8 = 27;
pub const DAVE_MLS_COMMIT_WELCOME: u8 = 28;
pub const DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION: u8 = 29;
pub const DAVE_MLS_WELCOME: u8 = 30;
pub const DAVE_MLS_INVALID_COMMIT_WELCOME: u8 = 31;

/// Readable name for logs.
pub fn name(op: u8) -> &'static str {
    match op {
        IDENTIFY => "Identify",
        SELECT_PROTOCOL => "Select Protocol",
        READY => "Ready",
        HEARTBEAT => "Heartbeat",
        SESSION_DESCRIPTION => "Session Description",
        SPEAKING => "Speaking",
        HEARTBEAT_ACK => "Heartbeat ACK",
        RESUME => "Resume",
        HELLO => "Hello",
        RESUMED => "Resumed",
        CLIENTS_CONNECT => "Clients Connect",
        CLIENT_DISCONNECT => "Client Disconnect",
        DAVE_PREPARE_TRANSITION => "DAVE Prepare Transition",
        DAVE_EXECUTE_TRANSITION => "DAVE Execute Transition",
        DAVE_TRANSITION_READY => "DAVE Transition Ready",
        DAVE_PREPARE_EPOCH => "DAVE Prepare Epoch",
        DAVE_MLS_EXTERNAL_SENDER => "DAVE MLS External Sender",
        DAVE_MLS_KEY_PACKAGE => "DAVE MLS Key Package",
        DAVE_MLS_PROPOSALS => "DAVE MLS Proposals",
        DAVE_MLS_COMMIT_WELCOME => "DAVE MLS Commit Welcome",
        DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION => "DAVE MLS Announce Commit Transition",
        DAVE_MLS_WELCOME => "DAVE MLS Welcome",
        DAVE_MLS_INVALID_COMMIT_WELCOME => "DAVE MLS Invalid Commit Welcome",
        _ => "undocumented",
    }
}
