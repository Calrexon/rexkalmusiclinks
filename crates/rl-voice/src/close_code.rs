//! Voice gateway close codes and what to do about them (`docs/ses-agi-dave-notlari.md` §4).

/// What to do after a close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Try Resume (op 7) with the same session.
    Resume,
    /// The bot must provide new voice info (new session); we do not reconnect ourselves.
    NewSession,
    /// Do not reconnect: Discord closed on purpose.
    DoNotReconnect,
    /// Something we sent is wrong; retrying gives the same error.
    OurFault,
    /// The channel requires DAVE.
    DaveRequired,
    /// Unknown code or network drop: Resume may be tried.
    Unknown,
}

/// Meaning and action of a close code.
pub fn interpret(code: u16) -> (&'static str, Action) {
    use Action::*;
    match code {
        1000 => ("normal closure", DoNotReconnect),
        4001 => ("unknown opcode", OurFault),
        4002 => ("failed to decode payload", OurFault),
        4003 => ("message before Identify", OurFault),
        4004 => ("authentication failed (token)", DoNotReconnect),
        4005 => ("second Identify", OurFault),
        4006 => ("session no longer valid", NewSession),
        4009 => ("session timeout", NewSession),
        4011 => ("server not found", NewSession),
        4012 => ("unknown protocol", OurFault),
        4014 => (
            "disconnected (kicked / main gateway dropped)",
            DoNotReconnect,
        ),
        4015 => ("voice server crashed", Resume),
        4016 => ("unknown encryption mode", OurFault),
        4017 => ("DAVE required", DaveRequired),
        4020 => ("bad request", OurFault),
        4021 => ("rate limited", DoNotReconnect),
        4022 => (
            "call terminated (channel deleted / voice server changed)",
            DoNotReconnect,
        ),
        _ => ("undocumented code", Unknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_codes() {
        assert_eq!(interpret(4017).1, Action::DaveRequired);
        assert_eq!(interpret(4015).1, Action::Resume);
        assert_eq!(interpret(4006).1, Action::NewSession);
        assert_eq!(interpret(4014).1, Action::DoNotReconnect);
        assert_eq!(interpret(4999).1, Action::Unknown);
    }
}
