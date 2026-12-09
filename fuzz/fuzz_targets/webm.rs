//! WebM parser fed in chunks (the first byte picks the chunk size), like a download.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_media::webm::{opus_head, Parser};

fuzz_target!(|data: &[u8]| {
    let Some((&first, data)) = data.split_first() else {
        return;
    };
    let chunk = usize::from(first).max(1) * 16;
    let mut parser = Parser::new();
    'outer: for piece in data.chunks(chunk) {
        parser.feed(piece);
        loop {
            match parser.next_block() {
                Ok(Some(block)) => {
                    let _ = rl_media::ogg::packet_samples(&block.data);
                }
                Ok(None) => break,
                Err(_) => break 'outer,
            }
        }
    }
    for track in &parser.info().tracks {
        let _ = opus_head(&track.codec_private);
    }
});
