//! HLS network source: fMP4 AAC segments from a local server (the ffmpeg fixture of rl-media),
//! seeking into the middle of a segment, expired segment urls.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, Refresher, SourceEvent, SourceInfo, StreamUrl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../rl-media/tests/data/hls/");

fn files() -> HashMap<String, Vec<u8>> {
    [
        "index.m3u8",
        "init.mp4",
        "data000.m4s",
        "data001.m4s",
        "data002.m4s",
    ]
    .into_iter()
    .map(|f| (f.to_owned(), std::fs::read(format!("{DIR}{f}")).unwrap()))
    .collect()
}

/// Serves the fixture under `/v<n>/`. Requests under `/v1/` get 403 after `v1_limit` requests
/// (expired signed urls); every request path is logged.
async fn server(v1_limit: usize) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let files = Arc::new(files());
    let v1 = Arc::new(AtomicUsize::new(0));
    let log2 = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let (files, log, v1) = (files.clone(), log2.clone(), v1.clone());
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                loop {
                    let header = loop {
                        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            let h = String::from_utf8_lossy(&buffer[..i]).to_string();
                            buffer.drain(..i + 4);
                            break h;
                        }
                        let mut chunk = [0u8; 4096];
                        match s.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let path = header.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let path = path.split('?').next().unwrap().to_owned();
                    let expired =
                        path.starts_with("/v1/") && v1.fetch_add(1, Ordering::SeqCst) >= v1_limit;
                    log.lock()
                        .unwrap()
                        .push(format!("{}{path}", if expired { "403 " } else { "" }));
                    let name = path.rsplit('/').next().unwrap();
                    let body = match files.get(name) {
                        Some(b) if !expired => b,
                        _ => {
                            let status = if expired {
                                "403 Forbidden"
                            } else {
                                "404 Not Found"
                            };
                            let c = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                            let _ = s.write_all(c.as_bytes()).await;
                            continue;
                        }
                    };
                    let range = header.lines().find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .map(str::to_owned)
                    });
                    let total = body.len();
                    let (a, b) = match range.as_deref().and_then(|r| r.split_once('-')) {
                        Some((a, b)) => (
                            a.parse::<usize>().unwrap(),
                            b.parse::<usize>().unwrap().min(total - 1),
                        ),
                        None => (0, total - 1),
                    };
                    let c = format!(
                        "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {a}-{b}/{total}\r\n\r\n",
                        b + 1 - a
                    );
                    if s.write_all(c.as_bytes()).await.is_err()
                        || s.write_all(&body[a..=b]).await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (base, log)
}

fn downloader() -> Downloader {
    Downloader::new(Config {
        // Larger than every fixture file: one request per file, so the request log is readable.
        chunk: 64_000,
        retries: 2,
        idle_timeout: Duration::from_millis(500),
        initial_backoff: Duration::from_millis(10),
        channel: 4,
        ..Default::default()
    })
    .unwrap()
}

async fn read(k: &mut NetworkSource) -> (SourceInfo, Vec<u64>) {
    let mut info = None;
    let mut times = Vec::new();
    loop {
        match k.next_event().await.expect("source closed early") {
            SourceEvent::Info(b) => info = Some(*b),
            SourceEvent::Frame { time_ms, .. } => times.push(time_ms),
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
        }
    }
    (info.expect("no info"), times)
}

#[tokio::test]
async fn start_to_end_and_seek_into_a_segment() {
    let (base, log) = server(usize::MAX).await;
    let url = StreamUrl::fixed(format!("{base}/v0/index.m3u8").parse().unwrap());
    let mut k = NetworkSource::open(downloader(), url.clone(), Container::Hls, 0, None, None);
    let (info, times) = read(&mut k).await;
    let SourceInfo::Hls(h) = &info else {
        panic!("{info:?}")
    };
    assert_eq!(h.segment_ms.len(), 3);
    assert_eq!((h.init.sample_rate, h.init.channels), (44_100, 2));
    assert_eq!(info.duration_ms(), Some(12_023));
    // 12 s of audio (+ the encoder's priming) in 20 ms frames.
    assert!((600..=612).contains(&times.len()), "{}", times.len());
    assert_eq!(times[0], 0);
    assert!(times.windows(2).all(|w| w[1] == w[0] + 20));

    // 7 s is in the middle of the second segment: the playlist is read again, the init is not.
    log.lock().unwrap().clear();
    let mut k = NetworkSource::open(downloader(), url, Container::Hls, 7_000, Some(info), None);
    let (_, times) = read(&mut k).await;
    assert_eq!(times[0], 7_000);
    assert!((250..=262).contains(&times.len()), "{}", times.len());
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log,
        ["/v0/index.m3u8", "/v0/data001.m4s", "/v0/data002.m4s"],
        "{log:?}"
    );
}

/// The segment urls expire after the playlist, init and first segment: the refresher gives a new
/// playlist url and playing continues from the segment that was rejected.
#[tokio::test]
async fn expired_segment_urls_are_refreshed() {
    let (base, log) = server(3).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let (calls2, base2) = (calls.clone(), base.clone());
    let refresher: Refresher = Arc::new(move || {
        calls2.fetch_add(1, Ordering::SeqCst);
        let u = format!("{base2}/v2/index.m3u8");
        Box::pin(async move { Ok(u) })
    });
    let url = StreamUrl::refreshable(format!("{base}/v1/index.m3u8").parse().unwrap(), refresher);
    let mut k = NetworkSource::open(downloader(), url, Container::Hls, 0, None, None);
    let (_, times) = read(&mut k).await;
    assert!((600..=612).contains(&times.len()), "{}", times.len());
    assert!(times.windows(2).all(|w| w[1] == w[0] + 20));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log,
        [
            "/v1/index.m3u8",
            "/v1/init.mp4",
            "/v1/data000.m4s",
            "403 /v1/data001.m4s",
            "/v2/index.m3u8",
            "/v2/data001.m4s",
            "/v2/data002.m4s",
        ],
        "{log:?}"
    );
}

/// Without a refresher a 403 is an error event, not a hang.
#[tokio::test]
async fn expired_without_refresher_is_an_error() {
    let (base, _) = server(2).await;
    let url = StreamUrl::fixed(format!("{base}/v1/index.m3u8").parse().unwrap());
    let mut k = NetworkSource::open(downloader(), url, Container::Hls, 0, None, None);
    let error = loop {
        match k.next_event().await.expect("source closed early") {
            SourceEvent::Error(e) => break e,
            SourceEvent::Finished => panic!("finished despite the 403"),
            _ => {}
        }
    };
    assert!(error.contains("403"), "{error}");
}
