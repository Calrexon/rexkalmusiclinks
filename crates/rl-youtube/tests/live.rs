//! Live HLS source against a local "live" server: a master playlist with a video+audio variant,
//! a media playlist that moves one segment forward on every read and ends after a while, MPEG-TS
//! segments (the ffmpeg fixture of rl-media), and expiring urls.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, Refresher, SourceEvent, SourceInfo, StreamUrl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../rl-media/tests/data/live/");
/// Segments the stream has in total (then `#EXT-X-ENDLIST`).
const TOTAL: usize = 8;

/// `/v<n>/master.m3u8`, `/v<n>/media.m3u8`, `/v<n>/s<k>.ts`. Requests under `/v1/` get 403 after
/// `v1_limit` requests.
async fn server(v1_limit: usize) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let segments: Arc<Vec<Vec<u8>>> = Arc::new(
        (0..3)
            .map(|i| std::fs::read(format!("{DIR}seg{i}.ts")).unwrap())
            .collect(),
    );
    let reads = Arc::new(AtomicUsize::new(0));
    let v1 = Arc::new(AtomicUsize::new(0));
    let log2 = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let (segments, log, reads, v1) =
                (segments.clone(), log2.clone(), reads.clone(), v1.clone());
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
                    let expired =
                        path.starts_with("/v1/") && v1.fetch_add(1, Ordering::SeqCst) >= v1_limit;
                    log.lock()
                        .unwrap()
                        .push(format!("{}{path}", if expired { "403 " } else { "" }));
                    let name = path.rsplit('/').next().unwrap();
                    let body: Vec<u8> = if expired {
                        Vec::new()
                    } else if name == "master.m3u8" {
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS=\"avc1.4D401F,mp4a.40.2\"\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=90000,RESOLUTION=160x90,CODECS=\"avc1.4D401F,mp4a.40.2\"\nmedia.m3u8\n".to_vec()
                    } else if name == "media.m3u8" {
                        // A 3-segment window that moves one segment per read.
                        let r = reads.fetch_add(1, Ordering::SeqCst);
                        let end = (r + 3).min(TOTAL);
                        let first = end - 3;
                        // `/z…`: Twitch-like, MEDIA-SEQUENCE stays 0 while the window moves.
                        let shown = if path.starts_with("/z") { 0 } else { first };
                        let mut t = format!(
                            "#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:{shown}
"
                        );
                        for k in first..end {
                            t += &format!("#EXTINF:2.000,live\ns{k}.ts\n");
                        }
                        if end == TOTAL {
                            t += "#EXT-X-ENDLIST\n";
                        }
                        t.into_bytes()
                    } else if let Some(k) =
                        name.strip_prefix('s').and_then(|n| n.strip_suffix(".ts"))
                    {
                        segments[k.parse::<usize>().unwrap() % 3].clone()
                    } else {
                        let _ = s
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await;
                        continue;
                    };
                    if expired {
                        let _ = s
                            .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n")
                            .await;
                        continue;
                    }
                    let total = body.len();
                    let range = header.lines().find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .map(str::to_owned)
                    });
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
        match tokio::time::timeout(Duration::from_secs(30), k.next_event())
            .await
            .expect("live source stalled")
            .expect("source closed early")
        {
            SourceEvent::Info(b) => info = Some(*b),
            SourceEvent::Frame { time_ms, .. } => times.push(time_ms),
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
        }
    }
    (info.expect("no info"), times)
}

/// Plays from 3 segments behind the edge to the end: segments 0..8, each 2 s.
#[tokio::test]
async fn follows_the_live_playlist_to_the_end() {
    let (base, log) = server(usize::MAX).await;
    let url = StreamUrl::fixed(format!("{base}/v0/master.m3u8").parse().unwrap());
    let mut k = NetworkSource::open(downloader(), url, Container::Live, 0, None, None);
    let (info, times) = read(&mut k).await;
    let SourceInfo::Live(l) = &info else {
        panic!("{info:?}")
    };
    assert_eq!(l.sample_rate, 48_000);
    assert_eq!(info.duration_ms(), None);
    assert_eq!(times[0], 0);
    assert!(times.windows(2).all(|w| w[1] == w[0] + 20));
    // 8 segments × 2 s = 16 s of audio.
    assert!((780..=820).contains(&times.len()), "{}", times.len());
    let log = log.lock().unwrap().clone();
    assert!(log.iter().any(|l| l == "/v0/master.m3u8"));
    assert!(
        !log.iter().any(|l| l.contains("hi.m3u8")),
        "the lowest variant is read"
    );
    for k in 0..TOTAL {
        assert_eq!(
            log.iter().filter(|l| **l == format!("/v0/s{k}.ts")).count(),
            1,
            "s{k}: {log:?}"
        );
    }
}

/// The urls expire midway: the stream is resolved again and playing continues.
#[tokio::test]
async fn expired_urls_are_resolved_again() {
    let (base, log) = server(6).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let (calls2, base2) = (calls.clone(), base.clone());
    let refresher: Refresher = Arc::new(move || {
        calls2.fetch_add(1, Ordering::SeqCst);
        let u = format!("{base2}/v2/master.m3u8");
        Box::pin(async move { Ok(u) })
    });
    let url = StreamUrl::refreshable(format!("{base}/v1/master.m3u8").parse().unwrap(), refresher);
    let mut k = NetworkSource::open(downloader(), url, Container::Live, 0, None, None);
    let (_, times) = read(&mut k).await;
    assert!(times.windows(2).all(|w| w[1] == w[0] + 20));
    assert!(times.len() >= 600, "{}", times.len());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let log = log.lock().unwrap().clone();
    assert!(log.iter().any(|l| l.starts_with("403 /v1/")), "{log:?}");
    assert!(log.iter().any(|l| l == "/v2/master.m3u8"), "{log:?}");
}

/// MEDIA-SEQUENCE stays 0 while the window moves (seen on Twitch): segments are followed by url.
#[tokio::test]
async fn follows_by_url_when_the_sequence_does_not_move() {
    let (base, log) = server(usize::MAX).await;
    let url = StreamUrl::fixed(format!("{base}/z0/master.m3u8").parse().unwrap());
    let mut k = NetworkSource::open(downloader(), url, Container::Live, 0, None, None);
    let (_, times) = read(&mut k).await;
    assert!((780..=820).contains(&times.len()), "{}", times.len());
    let log = log.lock().unwrap().clone();
    for k in 0..TOTAL {
        assert_eq!(
            log.iter().filter(|l| **l == format!("/z0/s{k}.ts")).count(),
            1,
            "s{k}: {log:?}"
        );
    }
}
