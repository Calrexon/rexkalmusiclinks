//! Plain HTTP audio: probing files on a local server, playing Ogg Opus, live (radio) streams that
//! reconnect, and the guard that keeps user urls off private addresses.
mod common;

use std::time::Duration;

use common::{Behaviour, server};
use rl_youtube::direct::probe;
use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, SourceEvent, StreamUrl};

const MP3: &[u8] = include_bytes!("../../rl-media/tests/data/mp3-sine.mp3");
const OPUS: &[u8] = include_bytes!("../../rl-media/tests/data/one-second.opus");

fn downloader(public_only: bool) -> Downloader {
    Downloader::new(Config {
        chunk: 8_000,
        retries: 3,
        idle_timeout: Duration::from_millis(500),
        initial_backoff: Duration::from_millis(10),
        channel: 4,
        public_only,
        ..Default::default()
    })
    .unwrap()
}

/// Frame times of a source read to the end.
async fn times(mut k: NetworkSource) -> Vec<u64> {
    let mut t = Vec::new();
    while let Some(e) = k.next_event().await {
        match e {
            SourceEvent::Frame { time_ms, .. } => t.push(time_ms),
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
            SourceEvent::Info(_) => {}
        }
    }
    t
}

#[tokio::test]
async fn mp3_file_is_probed_with_its_length() {
    let s = server(MP3.to_vec(), Behaviour::default()).await;
    let p = probe(&downloader(false), &s.url).await.unwrap();
    assert_eq!(p.container, Container::Mp3);
    assert!(!p.live);
    assert_eq!(p.size, Some(MP3.len() as u64));
    assert_eq!(p.title, "audio");
    let ms = p.duration_ms.expect("length");
    assert!(ms > 500, "{ms}");
}

#[tokio::test]
async fn ogg_opus_file_plays_and_seeks() {
    let s = server(OPUS.to_vec(), Behaviour::default()).await;
    let d = downloader(false);
    let p = probe(&d, &s.url).await.unwrap();
    assert_eq!(p.container, Container::Ogg);
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(
        d.clone(),
        url.clone(),
        Container::Ogg,
        0,
        None,
        p.size,
    ))
    .await;
    assert!((50..=52).contains(&all.len()), "{}", all.len());
    assert!(all.windows(2).all(|w| w[1] == w[0] + 20));
    let from = times(NetworkSource::open(
        d,
        url,
        Container::Ogg,
        500,
        None,
        p.size,
    ))
    .await;
    assert_eq!(from[0], 500);
}

#[tokio::test]
async fn ogg_flac_is_refused_when_loading() {
    // A beginning-of-stream page holding an Ogg FLAC mapping header (CRC filled in by the
    // reader-independent helper below). Ogg Vorbis is played since 11.11.2026; Ogg FLAC is not.
    let body = b"\x7fFLAC\x01\x00\x00\x01fLaC";
    let mut page = b"OggS\x00\x02".to_vec();
    page.extend_from_slice(&[0; 8]);
    page.extend_from_slice(&7u32.to_le_bytes());
    page.extend_from_slice(&0u32.to_le_bytes());
    page.extend_from_slice(&[0; 4]);
    page.push(1);
    page.push(body.len() as u8);
    page.extend_from_slice(body);
    let crc = ogg_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    page.extend(std::iter::repeat_n(0u8, 4096));
    let s = server(page, Behaviour::default()).await;
    let e = probe(&downloader(false), &s.url).await.unwrap_err();
    assert!(e.contains("Ogg FLAC"), "{e}");
}

fn ogg_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// With `public_only` the local test server (127.0.0.1, and `localhost` by name) is refused.
#[tokio::test]
async fn private_addresses_are_refused() {
    let s = server(MP3.to_vec(), Behaviour::default()).await;
    let e = probe(&downloader(true), &s.url).await.unwrap_err();
    assert!(e.contains("not allowed"), "{e}");
    let by_name = s.url.replace("127.0.0.1", "localhost");
    let e = probe(&downloader(true), &by_name).await.unwrap_err();
    assert!(e.contains("not allowed"), "{e}");
    assert!(
        s.ranges.lock().unwrap().is_empty(),
        "no request reached the server"
    );
}

/// A live stream asks without a range and, when the connection breaks, asks again: the bytes keep
/// coming (a radio has no end; here the server cuts the first two answers halfway).
#[tokio::test]
async fn live_stream_reconnects() {
    let s = server(
        MP3.to_vec(),
        Behaviour {
            drop_after_half: 2,
            ..Default::default()
        },
    )
    .await;
    let d = downloader(false).live();
    let mut stream = d.stream(s.url.parse().unwrap(), 0);
    let mut n = 0usize;
    while n < MP3.len() * 2 {
        match tokio::time::timeout(Duration::from_secs(5), stream.next_chunk()).await {
            Ok(Some(Ok(b))) => n += b.len(),
            other => panic!("stream stopped after {n} bytes: {other:?}"),
        }
    }
    let asked = s.ranges.lock().unwrap().clone();
    assert!(asked.len() >= 3, "{asked:?}");
    assert!(
        asked.iter().all(String::is_empty),
        "no range header: {asked:?}"
    );
}

const WEBM: &[u8] = include_bytes!("../../rl-media/tests/data/webm-front.webm");
const MP4: &[u8] = include_bytes!("../../rl-media/tests/data/mp4-front.mp4");

/// WebM and MP4 files: probed with their length (never as a live stream) and played to the end.
#[tokio::test]
async fn webm_and_mp4_files() {
    // (file, container, length in s): the WebM fixture is 6 s, the MP4 one 4.04 s.
    for (data, container, secs) in [(WEBM, Container::Webm, 6), (MP4, Container::Mp4, 4)] {
        let s = server(data.to_vec(), Behaviour::default()).await;
        let d = downloader(false);
        let p = probe(&d, &s.url).await.unwrap();
        assert_eq!(p.container, container);
        assert!(!p.live);
        let ms = p.duration_ms.expect("length");
        assert!(ms.abs_diff(secs * 1000) < 300, "{container:?}: {ms}");
        let url = StreamUrl::fixed(p.url.parse().unwrap());
        let t = times(NetworkSource::open(d, url, container, 0, None, p.size)).await;
        assert!(
            t.len() as u64 >= secs * 50 - 10,
            "{container:?}: {} frames",
            t.len()
        );
    }
}

/// A file sent without a length looks like a radio (live, no seeking), but when the server ends
/// the body it ends: it is not asked for again and played forever.
#[tokio::test]
async fn file_without_length_plays_once() {
    let s = server(
        MP3.to_vec(),
        Behaviour {
            no_length: true,
            ..Default::default()
        },
    )
    .await;
    let d = downloader(false);
    let p = probe(&d, &s.url).await.unwrap();
    assert_eq!(p.container, Container::Mp3);
    assert!(p.live);
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let before = s.ranges.lock().unwrap().len();
    let t = tokio::time::timeout(
        Duration::from_secs(10),
        times(NetworkSource::open(
            d.live(),
            url,
            Container::Mp3,
            0,
            None,
            None,
        )),
    )
    .await
    .expect("the stream must end");
    assert!(!t.is_empty());
    let asked = s.ranges.lock().unwrap().len() - before;
    assert_eq!(asked, 1, "the file was asked for {asked} times");
}

const WAV: &[u8] = include_bytes!("../../rl-media/tests/data/wav-sine.wav");

/// WAV (with a LIST chunk before the samples): probed with its length, played through the PCM
/// chain, seekable by byte position.
#[tokio::test]
async fn wav_file_plays_and_seeks() {
    let s = server(WAV.to_vec(), Behaviour::default()).await;
    let d = downloader(false);
    let p = probe(&d, &s.url).await.unwrap();
    assert_eq!(p.container, Container::Wav);
    assert_eq!(p.duration_ms, Some(1000));
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(
        d.clone(),
        url.clone(),
        Container::Wav,
        0,
        None,
        p.size,
    ))
    .await;
    // One second: ~50 frames of 20 ms (the resampler holds back a little at the end).
    assert!((48..=51).contains(&all.len()), "{}", all.len());
    assert!(all.windows(2).all(|w| w[1] == w[0] + 20));
    let from = times(NetworkSource::open(
        d,
        url,
        Container::Wav,
        500,
        None,
        p.size,
    ))
    .await;
    assert_eq!(from.first(), Some(&500));
    assert!((23..=26).contains(&from.len()), "{}", from.len());
}

#[test]
fn wav_encodings_are_named() {
    // ADPCM (format 2) is refused at probe time with a reason.
    let mut v =
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x02\0\x02\0\x44\xac\0\0\0\0\0\0\x00\x08\x04\0data\0\0\0\0"
            .to_vec();
    v.extend_from_slice(&[0; 64]);
    let e = rl_youtube::direct::sniff(&v, "audio/wav").unwrap_err();
    assert!(e.contains("not supported"), "{e}");
}

const FLAC: &[u8] = include_bytes!("../../rl-media/tests/data/flac-s16-long.flac");

/// FLAC: probed with its length, played through the decoder, seekable (no seek table in this
/// file: from an estimated position, resynchronised).
#[tokio::test]
async fn flac_file_plays_and_seeks() {
    let s = server(FLAC.to_vec(), Behaviour::default()).await;
    let d = downloader(false);
    let p = probe(&d, &s.url).await.unwrap();
    assert_eq!(p.container, Container::Flac);
    assert_eq!(p.duration_ms, Some(2_000));
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(
        d.clone(),
        url.clone(),
        Container::Flac,
        0,
        None,
        p.size,
    ))
    .await;
    assert!((98..=101).contains(&all.len()), "{}", all.len());
    assert!(all.windows(2).all(|w| w[1] == w[0] + 20));
    let from = times(NetworkSource::open(
        d,
        url,
        Container::Flac,
        1_200,
        None,
        p.size,
    ))
    .await;
    assert_eq!(from.first(), Some(&1_200));
    assert!((38..=41).contains(&from.len()), "{}", from.len());
}

#[test]
fn id3_in_front_decides_by_what_follows() {
    let mut tagged = b"ID3\x04\x00\x00\x00\x00\x00\x0A".to_vec();
    tagged.extend_from_slice(&[0; 10]);
    let mut flac = tagged.clone();
    flac.extend_from_slice(b"fLaC\0\0\0\x22");
    flac.resize(4096, 0);
    assert!(rl_youtube::direct::sniff(&flac, "").is_err());
    let mut mp3 = tagged;
    mp3.extend_from_slice(&MP3[..4096]);
    assert_eq!(rl_youtube::direct::sniff(&mp3, ""), Ok(Container::Mp3));
}

const VORBIS: &[u8] = include_bytes!("../../rl-media/tests/data/vorbis-stereo.ogg");

/// Ogg Vorbis: recognised (not refused as "Ogg, not Opus"), its length from the last page's
/// granule position, played through the decoder, seekable (decoded from the start).
#[tokio::test]
async fn vorbis_file_plays_and_seeks() {
    let s = server(VORBIS.to_vec(), Behaviour::default()).await;
    let d = downloader(false);
    let p = probe(&d, &s.url).await.unwrap();
    assert_eq!(p.container, Container::Vorbis);
    assert_eq!(p.duration_ms, Some(2_000));
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(
        d.clone(),
        url.clone(),
        Container::Vorbis,
        0,
        None,
        p.size,
    ))
    .await;
    assert!((98..=102).contains(&all.len()), "{}", all.len());
    assert!(all.windows(2).all(|w| w[1] == w[0] + 20));
    let from = times(NetworkSource::open(
        d,
        url,
        Container::Vorbis,
        1_500,
        None,
        p.size,
    ))
    .await;
    assert_eq!(from.first(), Some(&1_500));
    assert!((23..=27).contains(&from.len()), "{}", from.len());
}
