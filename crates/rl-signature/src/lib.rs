//! YouTube signature solver ([J2], M8) — replaces yt-cipher, runs inside the program.
//!
//! Flow: player script (the caller downloads it; this crate never touches the network) →
//! `preprocess` (parse with oxc, take the outer wrapper's body, drop side-effect statements, find
//! the `n`/`sig` candidates with the ejs patterns, append `_result.n/sig`) → `engine` (run the
//! whole script in a QuickJS sandbox) → `pool` (thread pool, player cache).
//!
//! Public API:
//! ```ignore
//! let c = rl_signature::Solver::new(rl_signature::Config::default());
//! let key = rl_signature::Player::from_url(&url)?.key();   // "edc3ba07-main"
//! c.prepare(&key, &script)?;             // preprocessing (CPU; spawn_blocking in async code)
//! let n = c.n(&key, "IlLiA21ny7gqA2m4p37").await?;
//! let s = c.sig(&key, &ciphered).await?;
//! let sts = c.sts(&key);                 // or rl_signature::find_sts(&script)
//! let url = rl_signature::url::rewrite(&stream, Some((&s, Some("sig"))), Some(&n));
//! ```

pub mod engine;
pub mod player;
mod pool;
pub mod preprocess;
pub mod url;

pub use engine::{Kind, Limits};
pub use player::{Player, PlayerVariant};
pub use pool::{Config, Info, Solver};

/// The script's signatureTimestamp. yt-cipher takes the first match of
/// `/(signatureTimestamp|sts):(\d+)/`; we look for `signatureTimestamp:` first (a bare `sts:` can
/// be the end of another name, e.g. `hosts:`), and fall back to the first `sts:` otherwise. Both
/// give the same result on every known player.
pub fn find_sts(script: &str) -> Option<u64> {
    ["signatureTimestamp:", "sts:"]
        .into_iter()
        .find_map(|needle| {
            script.match_indices(needle).find_map(|(i, _)| {
                let rest = &script[i + needle.len()..];
                let end = rest
                    .bytes()
                    .position(|b| !b.is_ascii_digit())
                    .unwrap_or(rest.len());
                (end > 0).then(|| rest[..end].parse().ok()).flatten()
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sts() {
        assert_eq!(
            find_sts("a={sts:1,b:2};c={signatureTimestamp:20518}"),
            Some(20518)
        );
        assert_eq!(find_sts("x=sts:;y={sts:42}"), Some(42));
        assert_eq!(find_sts("signatureTimestamp:x"), None);
    }
}
