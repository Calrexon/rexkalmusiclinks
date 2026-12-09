//! Ogg Opus reader.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(ogg) = rl_media::ogg::read(data) {
        for p in &ogg.packets {
            let _ = rl_media::ogg::packet_samples(p);
        }
    }
});
