//! YouTube InnerTube client, signature solver and ranged download.
//!
//! Plan components: [J][J2][K] (see `docs/rezaletlink-plan.md`).
//! M5: ranged download (`download`); M6: InnerTube, yt-cipher; M8: our own signature solver
//! (`signature`, with the `rl-signature` crate).

pub mod auth;
pub mod cipher;
pub mod direct;
pub mod download;
pub mod fetch;
pub mod guard;
pub mod health;
pub mod hls;
pub mod http;
pub mod innertube;
pub mod outbound;
pub mod pool;
pub mod prefetch;
pub mod route;
pub mod signature;
pub mod source;
pub mod youtube;

/// Plan letters of the crate; to show that the skeleton compiles and is tested.
pub const COMPONENTS: &str = "[J][J2][K]";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_compiles() {
        assert!(!COMPONENTS.is_empty());
    }
}
