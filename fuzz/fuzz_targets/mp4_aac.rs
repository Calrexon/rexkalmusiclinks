//! MP4 (itag 18): find and read `moov`, split the audio samples and decode the first ones.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_media::aac::AacDecoder;
use rl_media::mp4::{find_moov, read_moov, MoovLocation, SampleSplitter};

/// Enough frames to reach SBR state that carries over between frames.
const MAX_FRAMES: usize = 64;

fuzz_target!(|data: &[u8]| {
    let Ok(MoovLocation::Here { start, end }) = find_moov(data) else {
        return;
    };
    let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
        return;
    };
    if end > data.len() || start > end {
        return;
    }
    let Ok(info) = read_moov(&data[start..end]) else {
        return;
    };
    let _ = info.duration_ms();
    let mut splitter = SampleSplitter::new(&info, 0);
    let Ok(from) = usize::try_from(splitter.start()) else {
        return;
    };
    if from >= data.len() {
        return;
    }
    splitter.feed(&data[from..]);
    let Ok(mut decoder) = AacDecoder::new(&info.asc) else {
        return;
    };
    for _ in 0..MAX_FRAMES {
        let Some((_, frame)) = splitter.next_sample() else {
            break;
        };
        let _ = decoder.decode(&frame);
    }
});
