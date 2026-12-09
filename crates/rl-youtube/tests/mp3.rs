//! MP3 network source: a LAME file from the local server, from the start and after a seek, with a
//! dropped connection.

mod common;

use std::time::Duration;

use common::{Behaviour, server};
use rl_youtube::download::{Config, Downloader};
use rl_youtube::source::{Container, NetworkSource, SourceEvent, SourceInfo, StreamUrl};

const SINE: &[u8] = include_bytes!("../../rl-media/tests/data/mp3-sine.mp3");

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
async fn start_to_end_and_seek() {
    for behaviour in [
        Behaviour::default(),
        Behaviour {
            drop_after_half: 2,
            ..Default::default()
        },
    ] {
        let s = server(SINE.to_vec(), behaviour).await;
        let url = StreamUrl::fixed(s.url.parse().unwrap());
        let mut k = NetworkSource::open(downloader(), url.clone(), Container::Mp3, 0, None, None);
        let (info, times) = read(&mut k).await;
        let SourceInfo::Mp3(m) = &info else {
            panic!("{info:?}")
        };
        assert_eq!((m.sample_rate, m.bitrate), (44_100, 128_000));
        assert!(m.xing.is_some(), "LAME's Info frame is recognised");
        let d = info.duration_ms().unwrap();
        assert!((3_000..3_150).contains(&d), "{d}");
        // 3 s + the encoder delay, in 20 ms frames.
        assert!((150..=160).contains(&times.len()), "{}", times.len());
        assert_eq!(times[0], 0);
        assert!(times.windows(2).all(|w| w[1] == w[0] + 20));

        let mut k = NetworkSource::open(downloader(), url, Container::Mp3, 1_500, Some(info), None);
        let (_, times) = read(&mut k).await;
        assert_eq!(times[0], 1_500);
        assert!((75..=85).contains(&times.len()), "{}", times.len());
    }
}
