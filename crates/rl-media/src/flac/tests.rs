//! Bit-exact against ffmpeg: the fixtures were encoded by ffmpeg (`tests/data/flac-*.flac`) and
//! the hashes are of ffmpeg's own decoding (`ffmpeg -i x.flac -f s16le -` / `-f s32le -`, where
//! 24-bit samples come shifted up by 8).

use super::*;
use sha2::{Digest, Sha256};

const S16_STEREO: &[u8] = include_bytes!("../../tests/data/flac-s16-stereo.flac");
const S24_MONO: &[u8] = include_bytes!("../../tests/data/flac-s24-mono.flac");
const S16_FIXED: &[u8] = include_bytes!("../../tests/data/flac-s16-fixed.flac");
const S16_LONG: &[u8] = include_bytes!("../../tests/data/flac-s16-long.flac");

fn header(file: &[u8]) -> FlacHeader {
    match parse_header(file, 0, &mut PartialHeader::default()).unwrap() {
        HeaderProgress::Done(h) => h,
        other => panic!("{other:?}"),
    }
}

/// Every frame of the file, decoded.
fn decode_all(file: &[u8], from: usize) -> Vec<Frame> {
    let h = header(file);
    let mut r = FrameReader::new(h.info);
    let mut frames = Vec::new();
    let start = if from == 0 {
        h.first_frame as usize
    } else {
        from
    };
    // Fed in odd pieces, as from the network.
    for piece in file[start..].chunks(3_001) {
        r.feed(piece);
        while let Some(f) = r.next_frame().unwrap() {
            frames.push(f);
        }
    }
    r.end();
    while let Some(f) = r.next_frame().unwrap() {
        frames.push(f);
    }
    frames
}

fn pcm_hash(frames: &[Frame], bits: u32) -> String {
    let mut h = Sha256::new();
    for f in frames {
        for &s in &f.samples {
            if bits <= 16 {
                h.update((s as i16).to_le_bytes());
            } else {
                h.update((s << (32 - bits)).to_le_bytes());
            }
        }
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn bit_exact_with_ffmpeg() {
    for (file, bits, want) in [
        (
            S16_STEREO,
            16,
            "4eb942b25864dd96b2798fd9f2052eb25672e07fae5ec63c6f780bec3018431e",
        ),
        (
            S16_FIXED,
            16,
            "a91f6b45175732b9a5c051c5c8770098b76dcb10a0bbe9a09a03dae19a08a0e1",
        ),
        (
            S16_LONG,
            16,
            "d8262ebc550730a9280754bddff3788c685bfbdbb7237f73eb9c8d80a0536dd1",
        ),
        (
            S24_MONO,
            24,
            "e21dffa96fa9b21e48156e98e73be93fccd57f1da94ec0894ebe95fe51a402ef",
        ),
    ] {
        let h = header(file);
        assert_eq!(u32::from(h.info.bits), bits);
        let frames = decode_all(file, 0);
        let total: usize = frames.iter().map(|f| f.block_size).sum();
        assert_eq!(total as u64, h.info.total_samples);
        assert_eq!(
            pcm_hash(&frames, bits),
            want,
            "bits {bits}, {} frames",
            frames.len()
        );
    }
}

#[test]
fn header_and_seek_positions() {
    let h = header(S16_LONG);
    assert_eq!(h.info.rate, 44_100);
    assert_eq!(h.info.channels, 2);
    assert_eq!(h.duration_ms(), Some(2_000));
    assert_eq!(h.position(0, None), h.first_frame);
    // No seek table in this file: a position estimated from the size, 5 s early (here: the
    // first frame); then decoding from the middle of the file resynchronises.
    assert_eq!(
        h.position(1_500, Some(S16_LONG.len() as u64)),
        h.first_frame
    );
    let p = (h.first_frame as usize + S16_LONG.len()) / 2;
    // Starting there gives frames whose numbers continue the full decode's.
    let all = decode_all(S16_LONG, 0);
    let mid = decode_all(S16_LONG, p);
    let first = &mid[0];
    let same = all
        .iter()
        .find(|f| f.sample == first.sample)
        .expect("same frame");
    assert_eq!(same.samples, first.samples);
    assert!(first.sample <= 1_500 * 44);
    // With a seek table: its point at or before the target.
    let mut t = h.clone();
    t.seek_table = vec![
        SeekPoint {
            sample: 0,
            offset: 0,
        },
        SeekPoint {
            sample: 44_100,
            offset: 9_000,
        },
    ];
    assert_eq!(t.position(1_500, None), t.first_frame + 9_000);
    assert_eq!(t.position(900, None), t.first_frame);
    // A header read from a later base needs the start.
    assert!(parse_header(&S16_LONG[10..], 10, &mut PartialHeader::default()).is_err());
}

#[test]
fn big_metadata_can_be_skipped() {
    // A 1 MB padding block between STREAMINFO and the frames: the parser asks for the bytes
    // after it instead of reading through it.
    let h = header(S16_FIXED);
    let mut file = b"fLaC".to_vec();
    file.push(0x00); // STREAMINFO, not last
    file.extend_from_slice(&[0, 0, 34]);
    file.extend_from_slice(&S16_FIXED[8..42]);
    let pad = 1_000_000usize;
    file.push(0x81); // PADDING, last
    file.extend_from_slice(&[(pad >> 16) as u8, (pad >> 8) as u8, pad as u8]);
    let mut partial = PartialHeader::default();
    // Only the first 100 bytes are there: the parser ends at the padding's end.
    match parse_header(&file[..file.len().min(100)], 0, &mut partial).unwrap() {
        HeaderProgress::Done(d) => {
            assert_eq!(d.first_frame, file.len() as u64 + pad as u64);
            assert_eq!(d.info, h.info);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn damaged_input_does_not_panic() {
    let h = header(S16_STEREO);
    let audio = &S16_STEREO[h.first_frame as usize..];
    let clean = decode_all(S16_STEREO, 0).len();
    // A flipped byte: that frame fails its CRC and is skipped, the others decode.
    for at in [100, audio.len() / 4, audio.len() / 2, audio.len() - 50] {
        let mut bad = audio.to_vec();
        bad[at] ^= 0x5A;
        let mut r = FrameReader::new(h.info);
        r.feed(&bad);
        r.end();
        let mut n = 0;
        while r.next_frame().unwrap().is_some() {
            n += 1;
        }
        assert!(n + 2 >= clean && n <= clean, "{n} of {clean}");
    }
    // Cut anywhere, and garbage: no panic.
    for cut in (0..audio.len()).step_by(997) {
        let mut r = FrameReader::new(h.info);
        r.feed(&audio[..cut]);
        r.end();
        while r.next_frame().unwrap().is_some() {}
    }
    let mut x: u32 = 1;
    let noise: Vec<u8> = (0..200_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if x % 7 == 0 { 0xFF } else { (x >> 8) as u8 }
        })
        .collect();
    let mut r = FrameReader::new(h.info);
    r.feed(&noise);
    r.end();
    while r.next_frame().unwrap().is_some() {}
    for header_cut in 0..60 {
        let _ = parse_header(&S16_STEREO[..header_cut], 0, &mut PartialHeader::default());
    }
}

#[test]
fn fixed_block_time_from_the_frame_not_streaminfo_max() {
    // A STREAMINFO maximum rounded up by the encoder must not move the frames' times.
    let h = header(S16_LONG);
    let mut info = h.info;
    info.max_block = info.max_block.saturating_add(512);
    let mut r = FrameReader::new(info);
    r.feed(&S16_LONG[h.first_frame as usize..]);
    r.end();
    let mut expected = 0u64;
    while let Some(f) = r.next_frame().unwrap() {
        assert_eq!(f.sample, expected);
        expected += f.block_size as u64;
    }
    assert_eq!(expected, h.info.total_samples);
}

#[test]
fn fixed_block_time_with_a_minimum_left_at_16() {
    // STREAMINFO's minimum below the real size: the short last frame still gets its time from
    // the full frames before it.
    let h = header(S16_LONG);
    let mut info = h.info;
    info.min_block = 16;
    let mut r = FrameReader::new(info);
    r.feed(&S16_LONG[h.first_frame as usize..]);
    r.end();
    let mut expected = 0u64;
    while let Some(f) = r.next_frame().unwrap() {
        assert_eq!(f.sample, expected);
        expected += f.block_size as u64;
    }
    assert_eq!(expected, h.info.total_samples);
}

#[test]
fn last_frame_read_first_with_a_minimum_left_at_16() {
    // A seek that lands on the short last frame: its time from the stream's block size, not
    // from its own.
    let h = header(S16_LONG);
    let all = decode_all(S16_LONG, 0);
    let last = all.last().unwrap();
    assert!(last.block_size < all[0].block_size);
    let mut info = h.info;
    info.min_block = 16;
    let f = (h.first_frame as usize..S16_LONG.len())
        .rev()
        .find_map(|at| {
            let mut r = FrameReader::new(info);
            r.feed(&S16_LONG[at..]);
            r.end();
            r.next_frame().ok().flatten()
        })
        .unwrap();
    assert_eq!(f.block_size, last.block_size);
    assert_eq!(f.sample, last.sample);
}
