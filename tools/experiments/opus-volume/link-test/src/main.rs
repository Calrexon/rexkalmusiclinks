//! Does the packet-domain volume glue link against the libopus the `opus` crate builds, and does
//! it give the same results as on Linux? `link-test <packets> <gain>`
use std::time::Instant;

use opus::{Channels, Decoder};

unsafe extern "C" {
    fn rl_xcode_new() -> *mut core::ffi::c_void;
    fn rl_xcode_free(x: *mut core::ffi::c_void);
    fn rl_xcode_frame(x: *mut core::ffi::c_void, input: *const u8, len: i32, out: *mut u8, shift: f32) -> i32;
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&args[1])?;
    let gain: f32 = args[2].parse()?;
    let shift = gain.log2();
    let mut a = Decoder::new(48_000, Channels::Stereo)?;
    let mut b = Decoder::new(48_000, Channels::Stereo)?;
    let x = unsafe { rl_xcode_new() };
    let (mut p, mut frames, mut identical, mut skipped) = (0usize, 0usize, 0usize, 0usize);
    let (mut s, mut e) = (0f64, 0f64);
    let mut took = std::time::Duration::ZERO;
    let mut pa = vec![0f32; 1920];
    let mut pb = vec![0f32; 1920];
    let mut out = vec![0u8; 2000];
    while p + 2 <= data.len() {
        let len = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
        let pkt = &data[p + 2..p + 2 + len];
        p += 2 + len;
        if a.decode_float(pkt, &mut pa, false)? != 960 {
            continue;
        }
        let t = Instant::now();
        let n = unsafe { rl_xcode_frame(x, pkt[1..].as_ptr(), len as i32 - 1, out[1..].as_mut_ptr(), shift) };
        took += t.elapsed();
        if n < 0 {
            skipped += 1;
            out[..len].copy_from_slice(pkt);
        } else {
            out[0] = pkt[0];
            identical += usize::from(out[..len] == *pkt);
        }
        b.decode_float(&out[..len], &mut pb, false)?;
        frames += 1;
        if frames > 50 {
            for (r, y) in pa.iter().zip(&pb) {
                let r = f64::from(*r * gain);
                s += r * r;
                e += (r - f64::from(*y)) * (r - f64::from(*y));
            }
        }
    }
    unsafe { rl_xcode_free(x) };
    let seconds = frames as f64 * 0.02;
    println!(
        "{frames} frames, gain {gain}: {:.3} ms per s, SNR {:.2} dB, {identical} identical packets, {skipped} not handled",
        took.as_secs_f64() * 1000.0 / seconds,
        10.0 * (s / e).log10()
    );
    Ok(())
}
