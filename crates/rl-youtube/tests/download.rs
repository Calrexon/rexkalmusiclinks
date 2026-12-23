//! Ranged download: tested without internet and Discord against a small local range-capable
//! HTTP server (connection dropping, stalling, range ignoring, always 500).

mod common;

use std::time::Duration;

use common::{Behaviour, data, server};
use rl_youtube::download::{Config, Downloader};

fn config() -> Config {
    Config {
        chunk: 10_000,
        retries: 3,
        idle_timeout: Duration::from_millis(300),
        initial_backoff: Duration::from_millis(10),
        channel: 4,
        ..Default::default()
    }
}

async fn download(url: &str, start: u64, config: Config) -> (Result<Vec<u8>, String>, u64) {
    let d = Downloader::new(config).unwrap();
    let mut stream = d.stream(url.parse().unwrap(), start);
    let mut v = Vec::new();
    while let Some(p) = stream.next_chunk().await {
        match p {
            Ok(b) => v.extend_from_slice(&b),
            Err(e) => return (Err(e.to_string()), stream.request_count()),
        }
    }
    (Ok(v), stream.request_count())
}

#[tokio::test]
async fn whole_file_with_closed_ranges() {
    let v = data(45_678);
    let s = server(v.clone(), Behaviour::default()).await;
    let (result, requests) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    assert_eq!(requests, 5);
    let a = s.ranges.lock().unwrap().clone();
    assert_eq!(a[0], "bytes=0-9999");
    assert_eq!(a[4], "bytes=40000-45677");
}

#[tokio::test]
async fn a_head_fetched_ahead_starts_the_stream_once() {
    use rl_youtube::download::HEAD;
    let v = data(200_000);
    let s = server(v.clone(), Behaviour::default()).await;
    let d = Downloader::new(config()).unwrap();
    assert!(d.fetch_head(&s.url, Some(v.len() as u64)));
    assert!(!d.fetch_head(&s.url, Some(v.len() as u64)), "once");
    // Wait until it has arrived.
    let waited = std::time::Instant::now();
    while !rl_youtube::download::head_ready(&s.url) {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "head never arrived"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut stream = d.stream_sized(s.url.parse().unwrap(), 0, Some(v.len() as u64));
    let mut got = Vec::new();
    while let Some(p) = stream.next_chunk().await {
        got.extend_from_slice(&p.unwrap());
    }
    assert_eq!(got, v);
    let ranges = s.ranges.lock().unwrap().clone();
    assert_eq!(ranges[0], format!("bytes=0-{}", HEAD - 1));
    assert_eq!(ranges[1], format!("bytes={HEAD}-{}", HEAD + 9_999));
    assert!(!ranges[2..].iter().any(|r| r.starts_with("bytes=0-")));
    // Used once: the next stream asks from the start.
    s.ranges.lock().unwrap().clear();
    let (again, _) = download(&s.url, 0, config()).await;
    assert_eq!(again.unwrap(), v);
    assert_eq!(s.ranges.lock().unwrap()[0], "bytes=0-9999");
}

#[tokio::test]
async fn a_head_still_on_its_way_is_not_waited_for() {
    let v = data(200_000);
    // The head's answer goes silent after its header: it never arrives (until the 3 s limit).
    let s = server(
        v.clone(),
        Behaviour {
            stall: 1,
            ..Default::default()
        },
    )
    .await;
    let d = Downloader::new(config()).unwrap();
    assert!(d.fetch_head(&s.url, Some(v.len() as u64)));
    let t = std::time::Instant::now();
    while s.ranges.lock().unwrap().is_empty() {
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "head request never sent"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Opened now: it asks for the start itself instead of waiting for the head.
    let t = std::time::Instant::now();
    let mut stream = d.stream_sized(s.url.parse().unwrap(), 0, Some(v.len() as u64));
    let mut got = Vec::new();
    while let Some(p) = stream.next_chunk().await {
        got.extend_from_slice(&p.unwrap());
    }
    assert_eq!(got, v);
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    let ranges = s.ranges.lock().unwrap().clone();
    assert_eq!(
        ranges[0],
        format!("bytes=0-{}", rl_youtube::download::HEAD - 1)
    );
    assert_eq!(ranges[1], "bytes=0-9999");
    // The head was stopped: nothing is left to hand to a later stream.
    assert!(!rl_youtube::download::head_ready(&s.url));
}

#[tokio::test]
async fn start_from_middle() {
    let v = data(30_000);
    let s = server(v.clone(), Behaviour::default()).await;
    let (result, _) = download(&s.url, 12_345, config()).await;
    assert_eq!(result.unwrap(), &v[12_345..]);
}

#[tokio::test]
async fn resumes_where_it_dropped() {
    let v = data(40_000);
    let s = server(
        v.clone(),
        Behaviour {
            drop_after_half: 3,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    let a = s.ranges.lock().unwrap().clone();
    // After the first request dropped halfway, it is asked from the byte where it stopped (5000).
    assert_eq!(a[0], "bytes=0-9999");
    assert_eq!(a[1], "bytes=5000-14999");
}

#[tokio::test]
async fn retries_when_stalled() {
    let v = data(15_000);
    let s = server(
        v.clone(),
        Behaviour {
            stall: 1,
            ..Default::default()
        },
    )
    .await;
    let (result, requests) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn server_ignoring_range() {
    let v = data(25_000);
    let s = server(
        v.clone(),
        Behaviour {
            ignore_range: true,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    // When asked from the middle, 200 is not accepted.
    let (result, _) = download(&s.url, 100, config()).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn gives_up_on_constant_errors() {
    let s = server(
        data(1000),
        Behaviour {
            always_error: true,
            ..Default::default()
        },
    )
    .await;
    let (result, requests) = download(&s.url, 0, config()).await;
    let e = result.unwrap_err();
    assert!(e.contains("500"), "{e}");
    assert_eq!(requests, 4);
}

#[tokio::test]
async fn single_range() {
    let v = data(50_000);
    let s = server(v.clone(), Behaviour::default()).await;
    let d = Downloader::new(config()).unwrap();
    let p = d
        .range(s.url.parse().unwrap(), 33_000, 48_999)
        .await
        .unwrap();
    assert_eq!(p, &v[33_000..49_000]);
}

#[tokio::test]
async fn follows_redirects() {
    // googlevideo answers some requests with 302 to another server (seen live 09.11.2026).
    let v = data(25_000);
    let s = server(
        v.clone(),
        Behaviour {
            redirect: 2,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    let a = s.ranges.lock().unwrap().clone();
    // The first chunk is redirected, then asked again at the new place with the same range.
    assert_eq!(a[0], "302 /audio.webm");
    assert_eq!(a[1], "bytes=0-9999");
    assert_eq!(a[2], "302 /audio.webm");
    assert_eq!(a[3], "bytes=10000-19999");
}

#[tokio::test]
async fn endless_redirects_end_in_an_error() {
    let s = server(
        data(5_000),
        Behaviour {
            redirect: usize::MAX,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert!(result.unwrap_err().contains("redirects"));
}

#[tokio::test]
async fn redirect_to_another_server() {
    // googlevideo's usual form: an absolute Location on another host.
    let v = data(25_000);
    let target = server(v.clone(), Behaviour::default()).await;
    let base = target.url.trim_end_matches("/audio.webm").to_owned();
    let s = server(
        v.clone(),
        Behaviour {
            redirect: usize::MAX - 1,
            redirect_base: Some(base),
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    // Every chunk asks the original server first and is sent on; the other server gets the ranges.
    let first = s.ranges.lock().unwrap().clone();
    assert!(first.iter().all(|r| r == "302 /audio.webm"), "{first:?}");
    let second = target.ranges.lock().unwrap().clone();
    assert_eq!(
        second,
        ["bytes=0-9999", "bytes=10000-19999", "bytes=20000-24999"]
    );
}

#[tokio::test]
async fn chain_of_three_redirects() {
    let v = data(15_000);
    let s = server(
        v.clone(),
        Behaviour {
            redirect: 1,
            redirect_depth: 3,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    let a = s.ranges.lock().unwrap().clone();
    assert_eq!(
        &a[..4],
        [
            "302 /audio.webm",
            "302 /moved/audio.webm",
            "302 /moved/moved/audio.webm",
            "bytes=0-9999"
        ]
    );
}

#[tokio::test]
async fn too_many_hops_end_in_an_error() {
    // Five hops are followed; a sixth is one too many.
    let s = server(
        data(5_000),
        Behaviour {
            redirect: usize::MAX - 1,
            redirect_depth: 6,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert!(result.unwrap_err().contains("redirects"));
}

#[tokio::test]
async fn every_redirect_status() {
    for status in [301, 302, 303, 307, 308] {
        let v = data(12_000);
        let s = server(
            v.clone(),
            Behaviour {
                redirect: 1,
                redirect_status: status,
                ..Default::default()
            },
        )
        .await;
        let (result, _) = download(&s.url, 0, config()).await;
        assert_eq!(result.unwrap(), v, "status {status}");
        assert_eq!(s.ranges.lock().unwrap()[0], format!("{status} /audio.webm"));
    }
}

#[tokio::test]
async fn redirect_without_location_is_an_error() {
    let s = server(
        data(5_000),
        Behaviour {
            redirect: 1,
            redirect_without_location: true,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap_err(), "download: HTTP 302 Found");
}

#[tokio::test]
async fn redirect_in_the_middle_of_a_track() {
    // Two chunks play, then googlevideo starts sending the requests elsewhere.
    let v = data(45_000);
    let s = server(
        v.clone(),
        Behaviour {
            redirect: 2,
            redirect_after: 2,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    let a = s.ranges.lock().unwrap().clone();
    assert_eq!(
        &a[..5],
        [
            "bytes=0-9999",
            "bytes=10000-19999",
            "302 /audio.webm",
            "bytes=20000-29999",
            "302 /audio.webm"
        ]
    );
}

#[tokio::test]
async fn redirected_connection_drops_and_resumes() {
    // Request 0 is redirected, request 1 (at the new place) drops halfway: the next request asks
    // the original url again from byte 5000 and is redirected once more.
    let v = data(20_000);
    let s = server(
        v.clone(),
        Behaviour {
            redirect: 2,
            drop_after_half: 2,
            ..Default::default()
        },
    )
    .await;
    let (result, _) = download(&s.url, 0, config()).await;
    assert_eq!(result.unwrap(), v);
    let a = s.ranges.lock().unwrap().clone();
    assert_eq!(
        &a[..4],
        [
            "302 /audio.webm",
            "bytes=0-9999",
            "302 /audio.webm",
            "bytes=5000-14999"
        ]
    );
}

/// Downloads `v` from a server with behaviour `b`: (result, requests, time taken).
async fn timed(v: &[u8], b: Behaviour, config: Config) -> (Result<Vec<u8>, String>, u64, Duration) {
    let s = server(v.to_vec(), b).await;
    let t = std::time::Instant::now();
    let (result, requests) = download(&s.url, 0, config).await;
    (result, requests, t.elapsed())
}

#[tokio::test]
async fn too_many_requests_waits_longer_before_retrying() {
    // Two 429s without Retry-After: each retry waits `busy_backoff` instead of 10/20 ms.
    let v = data(25_000);
    let (result, requests, took) = timed(
        &v,
        Behaviour {
            busy: 2,
            ..Default::default()
        },
        Config {
            busy_backoff: Duration::from_millis(150),
            ..config()
        },
    )
    .await;
    assert_eq!(result.unwrap(), v);
    assert_eq!(requests, 2 + 3);
    assert!(took >= Duration::from_millis(290), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[tokio::test]
async fn retry_after_is_followed_up_to_the_limit() {
    // `Retry-After: 1` asks for a second; the limit is 300 ms.
    let v = data(25_000);
    let (result, requests, took) = timed(
        &v,
        Behaviour {
            busy: 1,
            busy_retry_after: Some(1),
            ..Default::default()
        },
        Config {
            busy_backoff: Duration::from_millis(50),
            busy_backoff_max: Duration::from_millis(300),
            ..config()
        },
    )
    .await;
    assert_eq!(result.unwrap(), v);
    assert_eq!(requests, 1 + 3);
    assert!(took >= Duration::from_millis(290), "{took:?}");
    assert!(took < Duration::from_millis(900), "{took:?}");
}

#[tokio::test]
async fn service_unavailable_waits_longer_too() {
    let v = data(25_000);
    let (result, _, took) = timed(
        &v,
        Behaviour {
            busy: 1,
            busy_status: 503,
            ..Default::default()
        },
        Config {
            busy_backoff: Duration::from_millis(200),
            ..config()
        },
    )
    .await;
    assert_eq!(result.unwrap(), v);
    assert!(took >= Duration::from_millis(190), "{took:?}");
}

#[tokio::test]
async fn too_many_requests_gives_up_with_the_same_error() {
    let (result, requests, _) = timed(
        &data(1000),
        Behaviour {
            busy: usize::MAX,
            ..Default::default()
        },
        Config {
            busy_backoff: Duration::from_millis(20),
            ..config()
        },
    )
    .await;
    let e = result.unwrap_err();
    assert!(
        e.contains("no progress in 4 attempts") && e.contains("429"),
        "{e}"
    );
    assert_eq!(requests, 4);
}

#[tokio::test]
async fn other_failures_keep_the_fast_backoff() {
    // With the default 2 s `busy_backoff`: a 500 and a dropped connection still retry within
    // 10/20/40 ms.
    let (result, requests, took) = timed(
        &data(1000),
        Behaviour {
            always_error: true,
            ..Default::default()
        },
        config(),
    )
    .await;
    assert!(result.unwrap_err().contains("500"));
    assert_eq!(requests, 4);
    assert!(took < Duration::from_millis(1500), "{took:?}");
    let v = data(25_000);
    let (result, _, took) = timed(
        &v,
        Behaviour {
            drop_after_half: 2,
            ..Default::default()
        },
        config(),
    )
    .await;
    assert_eq!(result.unwrap(), v);
    assert!(took < Duration::from_millis(1500), "{took:?}");
}
