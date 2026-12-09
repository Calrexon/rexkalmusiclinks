//! DAVE session state machine fed server binary opcodes: `[op][len u16 LE][payload]...`, op
//! mapped onto 25 (external sender), 27 (proposals), 29 (commit), 30 (welcome).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_dave::session::DaveSession;

const OPS: [u8; 4] = [25, 27, 29, 30];
const MAX_MESSAGES: usize = 16;

fuzz_target!(|data: &[u8]| {
    let (mut session, _) = DaveSession::new(1, 1_000_000_000_000_000_001, 2);
    let mut rest = data;
    for _ in 0..MAX_MESSAGES {
        if rest.len() < 3 {
            break;
        }
        let op = OPS[usize::from(rest[0] % 4)];
        let len = usize::from(u16::from_le_bytes([rest[1], rest[2]])).min(rest.len() - 3);
        let payload = &rest[3..3 + len];
        rest = &rest[3 + len..];
        let _ = session.binary(op, payload);
    }
});
