//! AAC decoder on raw frames: `[asc_len u8][asc][len u16 LE][frame]...`. Decoder state (SBR,
//! overlap) is kept across frames.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_media::aac::AacDecoder;

const MAX_FRAMES: usize = 64;

fuzz_target!(|data: &[u8]| {
    let Some((&asc_len, rest)) = data.split_first() else {
        return;
    };
    let asc_len = usize::from(asc_len % 8);
    if rest.len() < asc_len {
        return;
    }
    let (asc, mut rest) = rest.split_at(asc_len);
    let Ok(mut decoder) = AacDecoder::new(asc) else {
        return;
    };
    for _ in 0..MAX_FRAMES {
        if rest.len() < 2 {
            break;
        }
        let len = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        let frame = &rest[2..2 + len];
        rest = &rest[2 + len..];
        if let Ok(pcm) = decoder.decode(frame) {
            assert!(pcm.iter().all(|x| x.is_finite()), "non-finite PCM");
        }
    }
});
