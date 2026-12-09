//! HLS playlists as HTTP audio (the `http` source): a finished (on-demand) playlist of MPEG-TS
//! segments that seeks by segment, packed AAC segments with an ID3 tag in front (as many radio
//! stations send), and the guard on private addresses.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rl_youtube::direct::probe;
use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, SourceEvent, StreamUrl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../rl-media/tests/data/");

fn downloader(public_only: bool) -> Downloader {
    Downloader::new(Config {
        retries: 2,
        idle_timeout: Duration::from_millis(500),
        initial_backoff: Duration::from_millis(10),
        public_only,
        ..Default::default()
    })
    .unwrap()
}

/// A static server: path → body.
async fn server(files: HashMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files = Arc::new(files);
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let files = files.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let header = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break String::from_utf8_lossy(&buf[..i]).to_string();
                    }
                    let mut c = [0u8; 4096];
                    match s.read(&mut c).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&c[..n]),
                    }
                };
                let path = header.split_whitespace().nth(1).unwrap_or("").to_owned();
                let reply = match files.get(&path) {
                    Some(b) => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            b.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(b);
                        r
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = s.write_all(&reply).await;
            });
        }
    });
    base
}

/// Frame times until the end.
async fn times(mut k: NetworkSource) -> Vec<u64> {
    let mut t = Vec::new();
    while let Some(e) = tokio::time::timeout(Duration::from_secs(10), k.next_event())
        .await
        .expect("source stalled")
    {
        match e {
            SourceEvent::Frame { time_ms, .. } => t.push(time_ms),
            SourceEvent::Finished => break,
            SourceEvent::Error(e) => panic!("{e}"),
            SourceEvent::Info(_) => {}
        }
    }
    t
}

/// ADTS frames of `aac` split into two halves at a frame boundary.
fn adts_halves(aac: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 7 <= aac.len() {
        starts.push(i);
        let len = (usize::from(aac[i + 3] & 3) << 11)
            | (usize::from(aac[i + 4]) << 3)
            | usize::from(aac[i + 5] >> 5);
        i += len.max(7);
    }
    let mid = starts[starts.len() / 2];
    (aac[..mid].to_vec(), aac[mid..].to_vec())
}

/// An ID3v2 tag like the HLS packed-audio timestamp (PRIV frame), in front of a segment.
fn id3(body: &[u8]) -> Vec<u8> {
    let frame_data = b"com.apple.streaming.transportStreamTimestamp\0\0\0\0\0\0\0\0\0";
    let mut f = b"PRIV".to_vec();
    f.extend_from_slice(&(frame_data.len() as u32).to_be_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(frame_data);
    let n = f.len();
    let mut t = b"ID3\x04\x00\x00".to_vec();
    t.extend_from_slice(&[
        (n >> 21) as u8 & 0x7F,
        (n >> 14) as u8 & 0x7F,
        (n >> 7) as u8 & 0x7F,
        n as u8 & 0x7F,
    ]);
    t.extend_from_slice(&f);
    t.extend_from_slice(body);
    t
}

fn files() -> HashMap<String, Vec<u8>> {
    let mut m = HashMap::new();
    let mut vod =
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n".to_owned();
    for k in 0..3 {
        vod += &format!("#EXTINF:2.000,\ns{k}.ts\n");
        m.insert(
            format!("/ts/s{k}.ts"),
            std::fs::read(format!("{DIR}live/seg{k}.ts")).unwrap(),
        );
    }
    vod += "#EXT-X-ENDLIST\n";
    m.insert("/ts/vod.m3u8".into(), vod.into_bytes());
    let (a, b) = adts_halves(&std::fs::read(format!("{DIR}aac-sine.aac")).unwrap());
    m.insert("/aac/0.aac".into(), id3(&a));
    m.insert("/aac/1.aac".into(), id3(&b));
    m.insert(
        "/aac/vod.m3u8".into(),
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\n0.aac\n#EXTINF:1.0,\n1.aac\n#EXT-X-ENDLIST\n"
            .to_vec(),
    );
    m.insert(
        "/master.m3u8".into(),
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\naac/vod.m3u8\n".to_vec(),
    );
    m.insert(
        "/enc.m3u8".into(),
        b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:2,\nts/s0.ts\n#EXT-X-ENDLIST\n"
            .to_vec(),
    );
    m
}

#[tokio::test]
async fn finished_ts_playlist_plays_and_seeks() {
    let base = server(files()).await;
    let d = downloader(false);
    let p = probe(&d, &format!("{base}/ts/vod.m3u8")).await.unwrap();
    assert_eq!(p.container, Container::Live);
    assert!(!p.live);
    assert_eq!(p.duration_ms, Some(6_000));
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(
        d.clone(),
        url.clone(),
        Container::Live,
        0,
        None,
        None,
    ))
    .await;
    assert!((290..=302).contains(&all.len()), "{}", all.len());
    assert_eq!(all[0], 0);
    let from = times(NetworkSource::open(
        d,
        url,
        Container::Live,
        4_500,
        None,
        None,
    ))
    .await;
    assert_eq!(from.first(), Some(&4_500));
    assert!((70..=78).contains(&from.len()), "{}", from.len());
}

#[tokio::test]
async fn packed_aac_segments_through_a_master_playlist() {
    let base = server(files()).await;
    let d = downloader(false);
    let p = probe(&d, &format!("{base}/master.m3u8")).await.unwrap();
    assert!(!p.live);
    assert_eq!(p.duration_ms, Some(2_000));
    let url = StreamUrl::fixed(p.url.parse().unwrap());
    let all = times(NetworkSource::open(d, url, Container::Live, 0, None, None)).await;
    // 2 s, plus the AAC encoder delay (1024 samples).
    assert!((96..=104).contains(&all.len()), "{}", all.len());
}

#[tokio::test]
async fn refused_hls() {
    let base = server(files()).await;
    let e = probe(&downloader(false), &format!("{base}/enc.m3u8"))
        .await
        .unwrap_err();
    assert!(e.contains("encrypted"), "{e}");
    // Guarded: the playlist on a private address is not even read.
    let e = probe(&downloader(true), &format!("{base}/ts/vod.m3u8"))
        .await
        .unwrap_err();
    assert!(e.contains("not allowed") || e.contains("private"), "{e}");
}
