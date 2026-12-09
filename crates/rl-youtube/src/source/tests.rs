use super::*;

const FLAC: &[u8] = include_bytes!("../../../rl-media/tests/data/flac-s16-long.flac");

/// Read from the middle with a target before it (an estimate that overshot): the audio is
/// labelled with where it really starts, not with the target.
#[test]
fn flac_from_past_the_target_says_where_it_begins() {
    let mut partial = rl_media::flac::PartialHeader::default();
    let rl_media::flac::HeaderProgress::Done(h) =
        rl_media::flac::parse_header(FLAC, 0, &mut partial).unwrap()
    else {
        panic!("header");
    };
    let mut z = FlacToOpus {
        reader: rl_media::flac::FrameReader::new(h.info),
        pcm: PcmToOpus::new(h.info.rate, usize::from(h.info.channels)).unwrap(),
        target_sample: 0,
        started: false,
        samples: Vec::new(),
        late_ms: None,
    };
    let mid = (h.first_frame as usize + FLAC.len()) / 2;
    let mut out = Vec::new();
    z.feed(&FLAC[mid..], &mut out).unwrap();
    let t = z.begins_at().expect("late start reported");
    assert!((700..1_300).contains(&t), "{t}");
    // From the start: nothing to report.
    let mut z2 = FlacToOpus {
        reader: rl_media::flac::FrameReader::new(h.info),
        pcm: PcmToOpus::new(h.info.rate, usize::from(h.info.channels)).unwrap(),
        target_sample: 0,
        started: false,
        samples: Vec::new(),
        late_ms: None,
    };
    z2.feed(&FLAC[h.first_frame as usize..], &mut out).unwrap();
    assert_eq!(z2.begins_at(), None);
}

const VORBIS: &[u8] = include_bytes!("../../../rl-media/tests/data/vorbis-stereo.ogg");
/// 3 s at 22.05 kHz in pages of 0.2 s.
const VORBIS_PAGES: &[u8] = include_bytes!("../../../rl-media/tests/data/vorbis-mono-pages.ogg");

/// `file` with `offset` added to its granule positions (a recording that joined a live
/// stream that far in) and its serial changed to `serial`.
fn rewritten(file: &[u8], offset: u64, serial: Option<u32>) -> Vec<u8> {
    let mut out = file.to_vec();
    let mut at = 0;
    while let Some((_, granule, _, body)) = ogg_page_head(&out, at) {
        let len = body - at
            + out[at + 27..body]
                .iter()
                .map(|&s| usize::from(s))
                .sum::<usize>();
        if granule != 0 && granule != u64::MAX {
            out[at + 6..at + 14].copy_from_slice(&(granule + offset).to_le_bytes());
        }
        if let Some(s) = serial {
            out[at + 14..at + 18].copy_from_slice(&s.to_le_bytes());
        }
        out[at + 22..at + 26].fill(0);
        let crc = rl_media::ogg::crc32(&out[at..at + len]);
        out[at + 22..at + 26].copy_from_slice(&crc.to_le_bytes());
        at += len;
    }
    assert_eq!(at, out.len());
    out
}

fn tail(b: &[u8]) -> &[u8] {
    &b[b.len().saturating_sub(OGG_TAIL as usize)..]
}

#[test]
fn vorbis_timeline_from_the_first_audio_page() {
    let s = vorbis_start(VORBIS).unwrap();
    assert!(s.headers.is_some());
    let (audio_start, base) = s.first_audio.unwrap();
    assert_eq!(base, 0, "a file encoded from its start");
    assert_eq!(ogg_length_ms(tail(VORBIS), s.timeline), Some(2_000));
    // A recording that joined a stream an hour in: the same timeline.
    let hour = 44_100 * 3_600;
    let joined = rewritten(VORBIS, hour, None);
    let j = vorbis_start(&joined).unwrap();
    assert_eq!(j.first_audio, Some((audio_start, hour)));
    assert_eq!(ogg_length_ms(tail(&joined), j.timeline), Some(2_000));
    // Read up to the first audio page only: not known yet.
    let cut = vorbis_start(&VORBIS[..audio_start as usize]).unwrap();
    assert!(cut.headers.is_some() && cut.first_audio.is_none());
    // Chained: the first link's serial and timeline; the file's end is the next link's, so
    // the length is unknown.
    let mut chained = VORBIS.to_vec();
    chained.extend(rewritten(
        VORBIS,
        0,
        Some(s.timeline.serial.wrapping_add(1)),
    ));
    // An encoder's own small pages: from 0 too.
    let small = vorbis_start(VORBIS_PAGES).unwrap();
    assert_eq!(small.first_audio.map(|(_, b)| b), Some(0));
    assert_eq!(
        ogg_length_ms(tail(VORBIS_PAGES), small.timeline),
        Some(3_000)
    );
    let c = vorbis_start(&chained).unwrap();
    assert_eq!(c.timeline, s.timeline);
    assert_eq!(ogg_length_ms(tail(&chained), c.timeline), None);
}

/// From the middle, as on a first opening at a position: the bytes read for the headers (the
/// file's start) come first, then those from the estimated position. The headers' granule
/// (0) must not time the audio after them.
#[test]
fn vorbis_seek_is_timed_by_the_audio_pages() {
    let hour = 22_050 * 3_600;
    for (file, base) in [
        (VORBIS_PAGES.to_vec(), 0),
        (rewritten(VORBIS_PAGES, hour, None), hour),
    ] {
        let s = vorbis_start(&file).unwrap();
        let (ident, setup) = s.headers.unwrap();
        let (audio_start, b) = s.first_audio.unwrap();
        assert_eq!(b, base);
        let head = VorbisHead {
            ident,
            setup,
            serial: s.timeline.serial,
            rate: s.timeline.rate,
            base: b,
            audio_start,
            total_ms: Some(3_000),
            length_read: true,
        };
        // The page that ends at 0.8 s: the audio after it is timed from there, so 0.7 s of
        // it is dropped and 1.5 s to 3 s plays.
        let at = (0..file.len())
            .find(|&i| ogg_page_head(&file, i).is_some_and(|(_, g, ..)| g == base + 17_920))
            .unwrap();
        let mut z = VorbisToOpus::from_middle(&head, 1_500).unwrap();
        let mut out = Vec::new();
        z.feed(&file[..audio_start as usize], &mut out).unwrap();
        z.feed(&file[at..], &mut out).unwrap();
        // 75 packets of 20 ms, less the resampler's delay and the last block.
        assert!((65..=76).contains(&out.len()), "{base}: {}", out.len());
        assert_eq!(z.begins_at(), None);
    }
}
