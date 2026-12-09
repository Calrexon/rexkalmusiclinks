//! Volume change inside the Opus packet (feature `packet-gain`, experimental).
//!
//! YouTube's Opus is CELT-only: each packet codes the energy of 21 frequency bands and, apart
//! from it, the shape of the spectrum inside each band. Turning the volume down is a shift of the
//! band energies, so the packet is read up to its normalized shapes, the energies are shifted and
//! the packet is written again — no PCM, no MDCT, no second encoder generation. Measured against
//! decode → scale → encode (`docs/yuk-denemesi.md`): about half the CPU and 9–14 dB less noise.
//!
//! Limits: only attenuation (there is no limiter in this domain), only 20 ms fullband stereo
//! CELT packets with one frame; anything else is refused and the caller re-encodes as before.
//! The gain is constant over a frame: steps between frames are smoothed only by the codec's own
//! 2.5 ms window overlap, so the caller ramps large changes over several frames.
//!
//! The work is done in C (`celt_gain.c`) with libopus's internal functions.

#![allow(unsafe_code)] // Calls into celt_gain.c; each block says what it relies on.

/// Largest step of the gain between two frames, in powers of two (1 = 6 dB).
pub const MAX_STEP: f32 = 1.0;
/// Below this (in powers of two: −48 dB) the listener is sent silence frames.
const FLOOR: f32 = -8.0;
/// Coming out of silence the gain starts this far under its target (−18 dB).
const RISE: f32 = 3.0;

/// Whether `packet` is of the kind [`PacketGain`] handles: CELT, fullband, 20 ms, stereo, one
/// frame (RFC 6716 §3.1).
pub fn handles(packet: &[u8]) -> bool {
    packet
        .first()
        .is_some_and(|toc| toc >> 3 == 31 && toc & 0b111 == 0b100)
}

/// One stream's state: the band energies of the source and of what has been sent.
pub struct PacketGain {
    #[cfg(feature = "packet-gain")]
    raw: std::ptr::NonNull<core::ffi::c_void>,
    /// The gain of the last frame, as a power of two (0 = unchanged).
    shift: f32,
}

// The C state is plain memory owned by this value.
#[cfg(feature = "packet-gain")]
unsafe impl Send for PacketGain {}

#[cfg(feature = "packet-gain")]
unsafe extern "C" {
    fn rl_celt_gain_new() -> *mut core::ffi::c_void;
    fn rl_celt_gain_free(x: *mut core::ffi::c_void);
    fn rl_celt_gain_reset_source(x: *mut core::ffi::c_void);
    fn rl_celt_gain_force_intra(x: *mut core::ffi::c_void);
    fn rl_celt_gain_follow_source(x: *mut core::ffi::c_void);
    fn rl_celt_gain_follow_source_at(x: *mut core::ffi::c_void, offset: f32);
    fn rl_celt_gain_silence(x: *mut core::ffi::c_void);
    fn rl_celt_gain_muted(x: *mut core::ffi::c_void);
    fn rl_celt_gain_keep_shapes(x: *mut core::ffi::c_void) -> *const f32;
    fn rl_celt_gain_range(x: *mut core::ffi::c_void, which: i32) -> u32;
    fn rl_celt_gain_frame(
        x: *mut core::ffi::c_void,
        input: *const u8,
        len: i32,
        out: *mut u8,
        shift: f32,
    ) -> i32;
}

impl PacketGain {
    /// `None` without the `packet-gain` feature, or when the linked libopus is not the version
    /// the glue was written against.
    pub fn new() -> Option<Self> {
        #[cfg(feature = "packet-gain")]
        {
            // SAFETY: no arguments; returns null or a state that `Drop` frees.
            let raw = std::ptr::NonNull::new(unsafe { rl_celt_gain_new() })?;
            Some(PacketGain { raw, shift: 0.0 })
        }
        #[cfg(not(feature = "packet-gain"))]
        None
    }

    /// Starting on a stream: `previous` are its last packets (oldest first, none at the start of
    /// a track), read to learn the source's band energies; `gain` is the level the listener hears
    /// now (≤ 1). `from_source`: the listener's decoder was given the source's own packets up to
    /// here, so it holds what the source's decoder holds and the frames go on from that, exactly
    /// as they would have unchanged. Otherwise (it was fed by the re-encoding path) its state is
    /// unknown and the first frame is coded without prediction.
    pub fn open<'a>(
        &mut self,
        previous: impl IntoIterator<Item = &'a [u8]>,
        gain: f32,
        from_source: bool,
    ) {
        self.reset_source();
        let mut scratch = Vec::new();
        for p in previous {
            if handles(p) {
                let _ = self.frame(p, 0.0, &mut scratch);
            }
        }
        self.shift = shift_of(gain);
        #[cfg(feature = "packet-gain")]
        // SAFETY: `raw` is a live state.
        unsafe {
            if from_source {
                rl_celt_gain_follow_source(self.raw.as_ptr());
            } else {
                rl_celt_gain_force_intra(self.raw.as_ptr());
            }
        }
        #[cfg(not(feature = "packet-gain"))]
        let _ = from_source;
    }

    /// After `open` from the source, before a track's first frame: the last audio the listener
    /// was sent (the track before) was at `gain`, so its decoder is that far from where the
    /// unchanged streams would have left it.
    pub fn listener_heard(&mut self, gain: f32) {
        #[cfg(feature = "packet-gain")]
        if gain > 0.0 && gain != 1.0 {
            // SAFETY: `raw` is a live state.
            unsafe {
                rl_celt_gain_follow_source_at(self.raw.as_ptr(), gain.log2().max(FLOOR));
            }
        }
        #[cfg(not(feature = "packet-gain"))]
        let _ = gain;
    }

    /// The listener was sent a silence frame that is not in the source (a pause).
    pub fn silence_sent(&mut self) {
        #[cfg(feature = "packet-gain")]
        // SAFETY: `raw` is a live state.
        unsafe {
            rl_celt_gain_silence(self.raw.as_ptr());
        }
    }

    /// Forgets the source's energies (before reading a stream from another place).
    pub fn reset_source(&mut self) {
        #[cfg(feature = "packet-gain")]
        // SAFETY: `raw` is a live state.
        unsafe {
            rl_celt_gain_reset_source(self.raw.as_ptr());
        }
    }

    /// The gain of the last frame written (linear).
    pub fn current_gain(&self) -> f32 {
        if self.shift <= FLOOR {
            0.0
        } else {
            self.shift.exp2()
        }
    }

    /// The packet with its volume changed towards `gain` (0–1; at most [`MAX_STEP`] from the
    /// last frame's). `None`: this packet cannot be handled; the state stays usable but the
    /// caller should re-encode from here on.
    pub fn apply(&mut self, packet: &[u8], gain: f32) -> Option<Vec<u8>> {
        if !handles(packet) {
            return None;
        }
        let target = shift_of(gain);
        // Out of silence: from just under the target, not from the floor.
        let from = if self.shift <= FLOOR {
            (target - RISE).max(FLOOR)
        } else {
            self.shift
        };
        let shift = target.clamp(from - MAX_STEP, from + MAX_STEP);
        let mut out = Vec::new();
        // The source is read even while muted, to keep up with its energies.
        self.frame(packet, shift, &mut out)?;
        self.shift = shift;
        if shift <= FLOOR {
            out.truncate(1);
            out.extend_from_slice(&[0xFF, 0xFE]);
            #[cfg(feature = "packet-gain")]
            // SAFETY: `raw` is a live state.
            unsafe {
                rl_celt_gain_muted(self.raw.as_ptr());
            }
        }
        Some(out)
    }

    /// Checks only: the range coder's final state of the last packet handled, as read from the
    /// source packet and as written (0: none, as for a silence frame). A decoder given the same
    /// packet ends with the same value (`OPUS_GET_FINAL_RANGE`).
    #[cfg(feature = "packet-gain")]
    pub fn final_ranges(&self) -> (u32, u32) {
        // SAFETY: `raw` is a live state.
        let (read, written) = unsafe {
            (
                rl_celt_gain_range(self.raw.as_ptr(), 0),
                rl_celt_gain_range(self.raw.as_ptr(), 1),
            )
        };
        // Muted: a silence frame went out in place of what was written.
        (read, if self.shift <= FLOOR { 0 } else { written })
    }

    /// Measurement only: the normalized band shapes (960 values a channel, left then right) read
    /// from the last packet handled, as they were before writing. The first call switches the
    /// keeping on and returns zeros.
    #[cfg(feature = "packet-gain")]
    pub fn shapes(&mut self) -> Vec<f32> {
        // SAFETY: `raw` is a live state; the function returns null or 2 × 960 values that live
        // as long as the state.
        unsafe {
            let p = rl_celt_gain_keep_shapes(self.raw.as_ptr());
            if p.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(p, 2 * 960).to_vec()
            }
        }
    }

    /// One packet at `shift`; the result (with its TOC byte) in `out`.
    fn frame(&mut self, packet: &[u8], shift: f32, out: &mut Vec<u8>) -> Option<()> {
        #[cfg(feature = "packet-gain")]
        {
            let len = i32::try_from(packet.len() - 1).ok()?;
            out.clear();
            out.resize(packet.len(), 0);
            out[0] = packet[0];
            // SAFETY: `raw` is a live state; `input` and `out` are `len` bytes each, which is
            // what the function reads and writes.
            let n = unsafe {
                rl_celt_gain_frame(
                    self.raw.as_ptr(),
                    packet[1..].as_ptr(),
                    len,
                    out[1..].as_mut_ptr(),
                    shift,
                )
            };
            match n {
                // A silence frame: it is the same at any volume.
                0 => out.copy_from_slice(packet),
                n if n == len => {}
                _ => return None,
            }
            Some(())
        }
        #[cfg(not(feature = "packet-gain"))]
        {
            let _ = (packet, shift, out);
            None
        }
    }
}

#[cfg(feature = "packet-gain")]
impl Drop for PacketGain {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `rl_celt_gain_new` and is freed once.
        unsafe { rl_celt_gain_free(self.raw.as_ptr()) }
    }
}

fn shift_of(gain: f32) -> f32 {
    if gain > 0.0 {
        gain.min(1.0).log2().max(FLOOR)
    } else {
        FLOOR
    }
}

#[cfg(all(test, feature = "packet-gain"))]
mod tests {
    use opus::{Channels, Decoder};

    use super::*;
    use crate::encode::OpusFramer;

    /// A few seconds of something music-like (tones, a beat, noise), as 20 ms Opus packets.
    fn packets(seconds: f64) -> Vec<Vec<u8>> {
        let n = (seconds * 48_000.0) as usize;
        let mut seed = 0x2545_f491_u32;
        let mut pcm = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f64 / 48_000.0;
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = f64::from(seed as i32) / f64::from(i32::MAX);
            let beat = (-((t * 2.0).fract()) * 18.0).exp();
            let l = 0.25 * (t * 220.0 * std::f64::consts::TAU).sin()
                + 0.15 * (t * 1318.5 * std::f64::consts::TAU).sin()
                + 0.2 * beat * noise;
            let r = 0.25 * (t * 277.2 * std::f64::consts::TAU).sin()
                + 0.1 * (t * 3520.0 * std::f64::consts::TAU).sin()
                + 0.2 * beat * noise;
            pcm.push(l as f32);
            pcm.push(r as f32);
        }
        let mut k = OpusFramer::new().unwrap();
        k.push(&pcm);
        std::iter::from_fn(|| k.next_frame().unwrap()).collect()
    }

    fn decode(packets: &[Vec<u8>]) -> Vec<f32> {
        let mut d = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        let mut v = Vec::new();
        for p in packets {
            let n = d.decode_float(p, &mut pcm, false).unwrap();
            assert_eq!(n, 960);
            v.extend_from_slice(&pcm);
        }
        v
    }

    /// SNR in dB of `x` against `reference × gain`, leaving out the first `skip` frames.
    fn snr(reference: &[f32], x: &[f32], gain: f32, skip: usize) -> f64 {
        let (mut s, mut e) = (0f64, 0f64);
        for (r, y) in reference.iter().zip(x).skip(skip * 1920) {
            let r = f64::from(*r * gain);
            s += r * r;
            e += (r - f64::from(*y)).powi(2);
        }
        10.0 * (s / e).log10()
    }

    #[test]
    fn our_encoder_makes_packets_this_handles() {
        let source = packets(1.0);
        assert!(source.len() >= 49);
        assert!(source.iter().all(|p| handles(p)), "TOC {:#x}", source[0][0]);
        assert!(!handles(&[]));
        assert!(!handles(&[0x78])); // CELT fullband 20 ms, mono
        assert!(!handles(&[0xfd])); // two frames
    }

    #[test]
    fn unchanged_at_gain_one() {
        let source = packets(3.0);
        let mut g = PacketGain::new().unwrap();
        let out: Vec<_> = source.iter().map(|p| g.apply(p, 1.0).unwrap()).collect();
        assert!(out.iter().zip(&source).all(|(a, b)| a.len() == b.len()));
        let quality = snr(&decode(&source), &decode(&out), 1.0, 5);
        assert!(quality > 30.0, "{quality}");
    }

    #[test]
    fn turns_the_volume_down() {
        let source = packets(3.0);
        let reference = decode(&source);
        for gain in [0.8f32, 0.3, 0.06] {
            let mut g = PacketGain::new().unwrap();
            g.open([], gain, false);
            let out: Vec<_> = source.iter().map(|p| g.apply(p, gain).unwrap()).collect();
            let quality = snr(&reference, &decode(&out), gain, 10);
            assert!(quality > 25.0, "gain {gain}: {quality}");
            assert!((g.current_gain() - gain).abs() < 1e-4);
        }
    }

    #[test]
    fn ramps_between_levels() {
        let source = packets(1.0);
        let mut g = PacketGain::new().unwrap();
        g.apply(&source[0], 1.0).unwrap();
        g.apply(&source[1], 0.1).unwrap();
        assert!((g.current_gain() - 0.5).abs() < 1e-4);
        g.apply(&source[2], 0.1).unwrap();
        assert!((g.current_gain() - 0.25).abs() < 1e-4);
        for p in &source[3..10] {
            g.apply(p, 0.0).unwrap();
        }
        assert!(g.current_gain() < 0.002);
        for p in &source[10..40] {
            g.apply(p, 0.0).unwrap();
        }
        assert_eq!(g.current_gain(), 0.0);
        // Silent enough: below −90 dB.
        let out: Vec<_> = source[40..49]
            .iter()
            .map(|p| g.apply(p, 0.0).unwrap())
            .collect();
        let peak = decode(&out).iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak < 3e-5, "{peak}");
    }

    /// Damaged packets must not crash or abort (libopus is built with its assertions on) and
    /// must give either nothing or a packet of the same length that a decoder accepts.
    #[test]
    fn survives_damaged_packets() {
        let source = packets(2.0);
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut g = PacketGain::new().unwrap();
        let mut d = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 5760 * 2];
        let (mut handled, mut refused) = (0, 0);
        for round in 0..40 {
            for p in &source {
                let mut p = p.clone();
                match round % 4 {
                    0 => {
                        let flips = 1 + next() % 4;
                        for _ in 0..flips {
                            let at = 1 + next() as usize % (p.len() - 1);
                            p[at] ^= 1 << (next() % 8);
                        }
                    }
                    1 => p.truncate(1 + next() as usize % p.len()),
                    2 => {
                        for b in &mut p[1..] {
                            *b = next() as u8;
                        }
                    }
                    _ => {
                        let at = 1 + next() as usize % (p.len() - 1);
                        for b in &mut p[at..] {
                            *b = next() as u8;
                        }
                    }
                }
                let gain = [1.0, 0.5, 0.05, 0.0][next() as usize % 4];
                match g.apply(&p, gain) {
                    Some(out) => {
                        // The same size, or a silence frame once muted.
                        assert!(out.len() == p.len() || g.current_gain() == 0.0);
                        assert!(d.decode_float(&out, &mut pcm, false).is_ok());
                        assert!(pcm.iter().all(|x| x.is_finite()));
                        handled += 1;
                    }
                    None => refused += 1,
                }
            }
        }
        assert!(handled > 1000, "{handled} handled, {refused} refused");
    }

    /// What we read is what a decoder reads from the source packet, and what we write is what
    /// a decoder reads back: the range coder ends in the same state on both sides.
    #[test]
    fn decoders_read_what_was_written() {
        let source = packets(3.0);
        let mut g = PacketGain::new().unwrap();
        let mut a = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut b = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        for (i, p) in source.iter().enumerate() {
            let gain = [1.0, 0.3, 0.06, 0.8][i / 40 % 4];
            let out = g.apply(p, gain).unwrap();
            let (read, written) = g.final_ranges();
            a.decode_float(p, &mut pcm, false).unwrap();
            assert_eq!(a.get_final_range().unwrap(), read, "frame {i}: source");
            b.decode_float(&out, &mut pcm, false).unwrap();
            assert_eq!(b.get_final_range().unwrap(), written, "frame {i}: output");
        }
    }

    /// Digital silence in the middle of a track (tiny packets) does not end the packet path, and
    /// the music after it comes back at the right level.
    #[test]
    fn digital_silence_stays_on_the_packet_path() {
        let music = packets(1.0);
        let mut k = OpusFramer::new().unwrap();
        let tone: Vec<f32> = (0..48_000 * 2)
            .map(|i| 0.3 * ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin())
            .collect();
        k.push(&tone);
        k.push(&vec![0f32; 48_000 * 2 * 2]);
        k.push(&tone);
        let mut source: Vec<Vec<u8>> = std::iter::from_fn(|| k.next_frame().unwrap()).collect();
        source.extend(music);
        let shortest = source.iter().map(Vec::len).min().unwrap();
        assert!(
            shortest < 9,
            "the encoder writes short packets for silence: {shortest}"
        );
        let mut g = PacketGain::new().unwrap();
        let mut d = Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut pcm = vec![0f32; 960 * 2];
        let mut out = Vec::new();
        for (i, p) in source.iter().enumerate() {
            assert!(handles(p), "frame {i}: {:#x}, {} bytes", p[0], p.len());
            let o = g
                .apply(p, 0.3)
                .unwrap_or_else(|| panic!("frame {i}: {} bytes", p.len()));
            d.decode_float(&o, &mut pcm, false).unwrap();
            let written = g.final_ranges().1;
            assert!(
                written == 0 || written == d.get_final_range().unwrap(),
                "frame {i}"
            );
            out.push(o);
        }
        let (reference, got) = (decode(&source), decode(&out));
        // The tone after the silence and the music after it, from the first frame on.
        let after = 150 * 1920;
        let db = snr(&reference[after..], &got[after..], 0.3, 0);
        assert!(db > 25.0, "{db}");
    }
}
