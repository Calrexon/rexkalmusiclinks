//! Network source: frames from a WebM on a local server, seeking with cues, dropped connection.

mod common;

use std::time::Duration;

use common::{Behaviour, server};
use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, Refresher, SourceEvent, SourceInfo, StreamUrl};

const BACK: &[u8] = include_bytes!("../../rl-media/tests/data/webm-back.webm");
const FRONT: &[u8] = include_bytes!("../../rl-media/tests/data/webm-front.webm");
const UNSIZED: &[u8] = include_bytes!("../../rl-media/tests/data/webm-unsized.webm");

fn downloader() -> Downloader {
    Downloader::new(Config {
        chunk: 8_000,
        retries: 3,
        idle_timeout: Duration::from_millis(300),
        initial_backoff: Duration::from_millis(10),
        channel: 4,
        ..Default::default()
    })
    .unwrap()
}

/// Reads the source to the end: (info, frame times, frames).
async fn read(k: &mut NetworkSource) -> (SourceInfo, Vec<u64>, Vec<Vec<u8>>) {
    let mut info = None;
    let (mut times, mut frames) = (Vec::new(), Vec::new());
    loop {
        match k.next_event().await.expect("source closed early") {
            SourceEvent::Info(b) => info = Some(*b),
            SourceEvent::Frame { data, time_ms } => {
                times.push(time_ms);
                frames.push(data);
            }
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
        }
    }
    (info.expect("no info received"), times, frames)
}

#[tokio::test]
async fn start_to_end_and_seek() {
    for (name, file) in [("back", BACK), ("front", FRONT), ("unsized", UNSIZED)] {
        let s = server(file.to_vec(), Behaviour::default()).await;
        let d = downloader();
        let mut k = NetworkSource::open(
            d.clone(),
            StreamUrl::fixed(s.url.parse().unwrap()),
            Container::Webm,
            0,
            None,
            None,
        );
        let (info, times, frames) = read(&mut k).await;
        assert_eq!(frames.len(), 301, "{name}");
        for target in [2_500u64, 4_100, 5_900] {
            let mut k = NetworkSource::open(
                d.clone(),
                StreamUrl::fixed(s.url.parse().unwrap()),
                Container::Webm,
                target,
                Some(info.clone()),
                None,
            );
            let (_, z, kr) = read(&mut k).await;
            // The first frame is the one covering the target; the rest same as in the full read.
            assert!(
                z[0] <= target && target < z[0] + 20,
                "{name} {target}: first {}",
                z[0]
            );
            let j = times.iter().position(|&x| x == z[0]).unwrap();
            assert_eq!(&frames[j..], &kr[..], "{name} {target}");
        }
    }
}

/// Opened for the first time at a later position (a track played from where it was, without a
/// header read before): after the header the source jumps to the cue before the target instead
/// of reading everything up to it.
#[tokio::test]
async fn first_opening_mid_track_jumps_to_the_cue() {
    for (name, file) in [("back", BACK), ("front", FRONT)] {
        let s = server(file.to_vec(), Behaviour::default()).await;
        let d = downloader();
        let url = || StreamUrl::fixed(s.url.parse().unwrap());
        let mut k = NetworkSource::open(d.clone(), url(), Container::Webm, 0, None, None);
        let (info, times, frames) = read(&mut k).await;
        assert!(matches!(info, SourceInfo::Webm(_)), "{name}: not WebM");
        // Where the cue before the target is, from the whole file (cues at the front or the end).
        let mut whole = rl_media::webm::Parser::new();
        whole.feed(file);
        while whole.next_block().unwrap().is_some() {}
        let target = 5_900u64;
        let (cue_ms, cue_pos) = whole.info().find_cue(target).unwrap();
        assert!(cue_ms > 0, "{name}: the target is in the first cluster");
        // (Reading on from the start in 8000-byte chunks would never start a request there.)
        assert_ne!(cue_pos % 8_000, 0, "{name}");
        s.ranges.lock().unwrap().clear();
        let mut k = NetworkSource::open(d.clone(), url(), Container::Webm, target, None, None);
        let (_, z, kr) = read(&mut k).await;
        assert!(
            z[0] <= target && target < z[0] + 20,
            "{name}: first {}",
            z[0]
        );
        let j = times.iter().position(|&x| x == z[0]).unwrap();
        assert_eq!(&frames[j..], &kr[..], "{name}");
        // A request started at the cue before the target.
        let asked = s.ranges.lock().unwrap().clone();
        assert!(
            asked
                .iter()
                .any(|r| r.starts_with(&format!("bytes={cue_pos}-"))),
            "{name}: no request at {cue_pos} in {asked:?}"
        );
    }
}

#[tokio::test]
async fn frames_complete_on_dropped_connection() {
    let s = server(
        BACK.to_vec(),
        Behaviour {
            drop_after_half: 4,
            ..Default::default()
        },
    )
    .await;
    let mut k = NetworkSource::open(
        downloader(),
        StreamUrl::fixed(s.url.parse().unwrap()),
        Container::Webm,
        0,
        None,
        None,
    );
    let (_, z, frames) = read(&mut k).await;
    assert_eq!(frames.len(), 301);
    assert!(z.windows(2).all(|w| w[1] == w[0] + 20 || w[0] == 0));
}

#[tokio::test]
async fn non_webm_url_gives_error() {
    let s = server(b"hello, this is not a WebM".to_vec(), Behaviour::default()).await;
    let mut k = NetworkSource::open(
        downloader(),
        StreamUrl::fixed(s.url.parse().unwrap()),
        Container::Webm,
        0,
        None,
        None,
    );
    match k.next_event().await {
        Some(SourceEvent::Error(e)) => assert!(e.contains("EBML"), "{e}"),
        o => panic!("{o:?}"),
    }
}

const MP4_FRONT: &[u8] = include_bytes!("../../rl-media/tests/data/mp4-front.mp4");
const MP4_BACK: &[u8] = include_bytes!("../../rl-media/tests/data/mp4-back.mp4");

/// MP4/AAC (itag 18 path): from the start with a dropped connection, then from the middle; moov
/// at the front and at the back.
#[tokio::test]
async fn mp4_from_start_and_seek() {
    for file in [MP4_FRONT, MP4_BACK] {
        let s = server(
            file.to_vec(),
            Behaviour {
                drop_after_half: 2,
                ..Default::default()
            },
        )
        .await;
        let d = downloader();
        let mut k = NetworkSource::open(
            d.clone(),
            StreamUrl::fixed(s.url.parse().unwrap()),
            Container::Mp4,
            0,
            None,
            None,
        );
        let (info, z, frames) = read(&mut k).await;
        assert!((198..=203).contains(&frames.len()), "{}", frames.len());
        assert_eq!(z[0], 0);
        assert!(z.windows(2).all(|w| w[1] == w[0] + 20));
        assert!(matches!(info, SourceInfo::Mp4(_)));
        let mut k = NetworkSource::open(
            d.clone(),
            StreamUrl::fixed(s.url.parse().unwrap()),
            Container::Mp4,
            2_500,
            Some(info),
            None,
        );
        let (_, z, frames) = read(&mut k).await;
        assert_eq!(z[0], 2_500);
        // 4.04 s − 2.5 s ≈ 77 frames.
        assert!((72..=80).contains(&frames.len()), "{}", frames.len());
    }
}

/// Expiring url: 403 after 2 requests; the refresher gives the new path, the download continues
/// from the byte where it stopped, frames complete. On both the WebM and the MP4 path.
#[tokio::test]
async fn expired_url_is_refreshed() {
    for (file, container, expected) in [
        (BACK, Container::Webm, 301..=301),
        (MP4_FRONT, Container::Mp4, 198..=203),
    ] {
        let s = server(
            file.to_vec(),
            Behaviour {
                expiring: Some(("old", 2)),
                ..Default::default()
            },
        )
        .await;
        let old: hyper::Uri = s.url.replace("audio.webm", "old").parse().unwrap();
        let new = s.url.replace("audio.webm", "new");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = calls.clone();
        let refresher: Refresher = std::sync::Arc::new(move || {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let y = new.clone();
            Box::pin(async move { Ok(y) })
        });
        let url = StreamUrl::refreshable(old, refresher);
        let mut k = NetworkSource::open(downloader(), url.clone(), container, 0, None, None);
        let (_, z, frames) = read(&mut k).await;
        assert!(
            expected.contains(&frames.len()),
            "{container:?}: {}",
            frames.len()
        );
        // The first WebM frame is trimmed to 0 because of pre-skip; the rest 20 ms apart, no gaps.
        assert!(z.windows(2).all(|w| w[1] == w[0] + 20 || w[0] == 0));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{container:?}"
        );
        assert!(url.current().path().contains("new"));
        assert!(
            s.ranges
                .lock()
                .unwrap()
                .iter()
                .any(|a| a.starts_with("403"))
        );
    }
}

/// Without a refresher, 403 comes as an error (does not silently stall).
#[tokio::test]
async fn forbidden_without_refresher_is_error() {
    let s = server(
        BACK.to_vec(),
        Behaviour {
            expiring: Some(("audio", 1)),
            ..Default::default()
        },
    )
    .await;
    let mut k = NetworkSource::open(
        downloader(),
        StreamUrl::fixed(s.url.parse().unwrap()),
        Container::Webm,
        0,
        None,
        None,
    );
    loop {
        match k.next_event().await {
            Some(SourceEvent::Error(e)) => {
                assert!(e.contains("403"), "{e}");
                break;
            }
            Some(SourceEvent::Finished) | None => panic!("an error was expected"),
            _ => {}
        }
    }
}

/// Redirected and expiring together: every request is sent on with 302, and the url it lands on
/// expires (403) after two requests. The source refreshes the url once and the track completes.
#[tokio::test]
async fn expired_url_behind_a_redirect_is_refreshed() {
    let s = server(
        BACK.to_vec(),
        Behaviour {
            expiring: Some(("old", 2)),
            redirect: usize::MAX - 1,
            ..Default::default()
        },
    )
    .await;
    let old: hyper::Uri = s.url.replace("audio.webm", "old").parse().unwrap();
    let new = s.url.replace("audio.webm", "new");
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = calls.clone();
    let refresher: Refresher = std::sync::Arc::new(move || {
        c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let y = new.clone();
        Box::pin(async move { Ok(y) })
    });
    let url = StreamUrl::refreshable(old, refresher);
    let mut k = NetworkSource::open(downloader(), url.clone(), Container::Webm, 0, None, None);
    let (_, z, frames) = read(&mut k).await;
    assert_eq!(frames.len(), 301);
    assert!(z.windows(2).all(|w| w[1] == w[0] + 20 || w[0] == 0));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let a = s.ranges.lock().unwrap().clone();
    assert!(a.iter().any(|r| r == "403 /moved/old"), "{a:?}");
    assert!(a.iter().any(|r| r == "302 /new"), "{a:?}");
}

/// A refresher that gives `to` and counts its calls.
fn counting_refresher(to: String) -> (Refresher, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = calls.clone();
    let refresher: Refresher = std::sync::Arc::new(move || {
        c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let y = to.clone();
        Box::pin(async move { Ok(y) })
    });
    (refresher, calls)
}

/// 404 / 410 mid-track: the url is resolved again and the track completes from the same byte.
#[tokio::test]
async fn gone_url_is_resolved_again() {
    for status in [404u16, 410] {
        let s = server(
            BACK.to_vec(),
            Behaviour {
                expiring: Some(("old", 2)),
                expired_status: status,
                ..Default::default()
            },
        )
        .await;
        let old: hyper::Uri = s.url.replace("audio.webm", "old").parse().unwrap();
        let (refresher, calls) = counting_refresher(s.url.replace("audio.webm", "new"));
        let url = StreamUrl::refreshable(old, refresher);
        let mut k = NetworkSource::open(downloader(), url, Container::Webm, 0, None, None);
        let (_, z, frames) = read(&mut k).await;
        assert_eq!(frames.len(), 301, "{status}");
        assert!(z.windows(2).all(|w| w[1] == w[0] + 20 || w[0] == 0));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{status}"
        );
    }
}

/// A server that keeps failing (500) after the downloader's own retries: the url is resolved
/// again (another server) and the track completes.
#[tokio::test]
async fn failing_server_is_left_for_a_fresh_url() {
    let s = server(
        BACK.to_vec(),
        Behaviour {
            broken: Some(("old", 2)),
            ..Default::default()
        },
    )
    .await;
    let old: hyper::Uri = s.url.replace("audio.webm", "old").parse().unwrap();
    let (refresher, calls) = counting_refresher(s.url.replace("audio.webm", "new"));
    let url = StreamUrl::refreshable(old, refresher);
    let mut k = NetworkSource::open(downloader(), url, Container::Webm, 0, None, None);
    let (_, _, frames) = read(&mut k).await;
    assert_eq!(frames.len(), 301);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let failed = rl_youtube::source::recoveries()
        .iter()
        .find(|(r, _)| r.name() == "failed")
        .unwrap()
        .1;
    assert!(failed >= 1);
}

/// When the fresh url fails too, it stops after two attempts in a row with an error (no loop).
#[tokio::test]
async fn a_url_that_keeps_failing_gives_up() {
    let s = server(
        BACK.to_vec(),
        Behaviour {
            expiring: Some(("old", 2)),
            expired_status: 404,
            ..Default::default()
        },
    )
    .await;
    let old: hyper::Uri = s.url.replace("audio.webm", "old").parse().unwrap();
    // The "new" url is also an "old" one: it is gone too.
    let (refresher, calls) = counting_refresher(s.url.replace("audio.webm", "old-again"));
    let url = StreamUrl::refreshable(old, refresher);
    let mut k = NetworkSource::open(downloader(), url, Container::Webm, 0, None, None);
    loop {
        match k.next_event().await {
            Some(SourceEvent::Error(e)) => {
                assert!(e.contains("404"), "{e}");
                break;
            }
            Some(SourceEvent::Finished) | None => panic!("an error was expected"),
            _ => {}
        }
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
