//! `play_after`: the track is looked up only after the delay (restored players start one after
//! another), and a newer `stop` meanwhile cancels it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_player::{Player, Shared, TrackSource};
use tokio::net::TcpListener;

/// A local HTTP server that only notes when a connection arrives.
async fn server() -> (String, Arc<Mutex<Vec<Instant>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/a.mp3", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            seen.lock().unwrap().push(Instant::now());
            drop(tcp);
        }
    });
    (url, hits)
}

fn player() -> Player {
    let http = rl_youtube::http::Http::new().unwrap();
    let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), 15);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    Player::new(1, 2, shared, tx)
}

#[tokio::test]
async fn a_delayed_track_is_looked_up_after_the_delay() {
    let (url, hits) = server().await;
    let p = player();
    let t = Instant::now();
    p.play_after(
        TrackSource::Url { url, mp4: false },
        0,
        Duration::from_millis(600),
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        hits.lock().unwrap().is_empty(),
        "looked up before the delay"
    );
    tokio::time::sleep(Duration::from_millis(800)).await;
    let first = *hits.lock().unwrap().first().expect("never looked up");
    assert!(first - t >= Duration::from_millis(600));
}

#[tokio::test]
async fn a_stop_during_the_delay_cancels_the_lookup() {
    let (url, hits) = server().await;
    let p = player();
    p.play_after(
        TrackSource::Url { url, mp4: false },
        0,
        Duration::from_millis(300),
    );
    p.stop();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        hits.lock().unwrap().is_empty(),
        "a stopped track was looked up"
    );
}
