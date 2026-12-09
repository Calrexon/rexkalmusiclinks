//! Live statistics: a started track shows up in the observer, with no player or user details.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rl_api::fake::{FakeFactory, FakeSource};
use rl_api::{Config, Server};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const PASSWORD: &str = "pw";

async fn request(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> Value {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let req = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("authorization", PASSWORD)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        )))
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    let b = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&b).unwrap_or(Value::Null)
}

#[tokio::test]
async fn started_tracks_are_observed() {
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    let source = FakeSource::new(vec![FakeSource::track(
        "dQw4w9WgXcQ",
        "Never Gonna Give You Up",
    )]);
    let server = Server::start(config, Arc::new(FakeFactory::new()), Arc::new(source))
        .await
        .unwrap();
    let addr = server.addr();
    let observer = server.observer();
    tokio::spawn(server.run());

    assert!(observer.take_started().is_empty());
    assert_eq!(observer.stats()["players"], 0);

    let mut r = format!("ws://{addr}/v4/websocket")
        .into_client_request()
        .unwrap();
    r.headers_mut()
        .insert("Authorization", PASSWORD.parse().unwrap());
    r.headers_mut()
        .insert("User-Id", "987654321098765432".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(r).await.unwrap();
    let ready: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    let session = ready["sessionId"].as_str().unwrap().to_owned();

    let loaded = request(addr, "GET", "/v4/loadtracks?identifier=dQw4w9WgXcQ", None).await;
    let encoded = loaded["data"]["encoded"].clone();
    request(
        addr,
        "PATCH",
        &format!("/v4/sessions/{session}/players/777000111222333444"),
        Some(json!({"track": {"encoded": encoded}, "voice": {"token": "t", "endpoint": "e:1", "sessionId": "s"}})),
    )
    .await;

    // Wait for TrackStartEvent on the socket, then the observer has it.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(m)) = ws.next().await {
            if m.to_text().unwrap_or("").contains("TrackStartEvent") {
                break;
            }
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = observer.take_started();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].title, "Never Gonna Give You Up");
    assert_eq!(started[0].source, "youtube");
    assert!(started[0].at_ms > 0);
    // Only public track metadata: no guild, user or session.
    let j = started[0].json().to_string();
    assert!(
        !j.contains("777000111222333444")
            && !j.contains("987654321098765432")
            && !j.contains(&session),
        "{j}"
    );
    // Read once.
    assert!(observer.take_started().is_empty());
    assert_eq!(observer.started_total(), 1);
    assert_eq!(observer.stats()["players"], 1);

    // The node report: counters, frames, voice ping and DAVE state, nothing about who plays.
    let m = observer.node_metrics();
    assert_eq!(m["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(m["loads"]["track"], 1);
    assert_eq!(m["loads"]["error"], 0);
    assert_eq!(m["tracksStarted"], 1);
    assert_eq!(m["tracksLoadFailed"], 0);
    assert_eq!(m["voiceClosed"], json!({"local": 0, "remote": 0}));
    assert_eq!(m["sessions"], 1);
    assert!(m["frames"]["sent"].is_u64() && m["ping"]["players"].is_u64());
    let dave = &m["dave"];
    let connected = dave["encrypted"].as_u64().unwrap()
        + dave["pending"].as_u64().unwrap()
        + dave["off"].as_u64().unwrap();
    assert_eq!(
        connected,
        m["ping"]["players"].as_u64().unwrap().max(connected)
    );
    let j = m.to_string();
    assert!(
        !j.contains("777000111222333444")
            && !j.contains("987654321098765432")
            && !j.contains(&session),
        "{j}"
    );
}

/// The report's CPU share is measured on its own: a `stats` (a WS session's tick) just before it
/// does not shrink its window to nothing.
#[tokio::test]
async fn process_load_is_not_reset_by_stats() {
    let config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    let source = FakeSource::new(vec![]);
    let server = Server::start(config, Arc::new(FakeFactory::new()), Arc::new(source))
        .await
        .unwrap();
    let observer = server.observer();
    let _ = observer.process_load();
    // A second of work, then `stats` takes its measurement and the process sits idle.
    let t = std::time::Instant::now();
    let mut x = 0u64;
    while t.elapsed() < Duration::from_millis(1100) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
    }
    std::hint::black_box(x);
    let _ = observer.stats();
    std::thread::sleep(Duration::from_millis(1100));
    let _ = observer.stats();
    // The report's window still holds the busy second.
    #[cfg(any(windows, target_os = "linux"))]
    assert!(observer.process_load() > 0.0);
}
