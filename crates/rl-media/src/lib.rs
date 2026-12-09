//! WebM parsing, Opus passthrough/decoding/encoding and filters.
//!
//! Plan components: [G][H][I] (see `docs/rezaletlink-plan.md`).
//! Still a skeleton; the content will be written in the relevant milestone.

pub mod aac;
pub mod aac_decoder;
pub mod adts;
pub mod celt_gain;
pub mod encode;
pub mod filter;
pub mod flac;
pub mod fmp4;
pub mod mp3;
pub mod mp4;
pub mod ogg;
pub mod resample;
pub mod ts;
pub mod vorbis;
pub mod wav;
pub mod webm;

/// Plan letters of the crate; to show that the skeleton compiles and is tested.
pub const COMPONENTS: &str = "[G][H][I]";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_compiles() {
        assert!(!COMPONENTS.is_empty());
    }
}
