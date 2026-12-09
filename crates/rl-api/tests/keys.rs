//! Hosted mode: a key per user, isolation between keys, limits and revocation.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rl_api::fake::{FakeFactory, FakeSource};
use rl_api::{Auth, Config, KeyStore, Limits, Principal, Server};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const USER: &str = "987654321098765432";

struct Store(HashMap<String, Arc<Principal>>);

impl KeyStore for Store {
    fn authorize(&self, key: &str) -> Option<Arc<Principal>> {
        self.0.get(key).filter(|p| !p.is_revoked()).cloned()
    }
}

fn limits(max_players: u32, max_sessions: u32, loads_per_minute: u32) -> Limits {
    Limits {
        max_players,
        max_sessions,
        loads_per_minute,
        max_filtered_players: 0,
    }
}

async fn start(keys: &[(&str, Arc<Principal>)]) -> SocketAddr {
    let store = Store(
        keys.iter()
            .map(|(k, p)| (k.to_string(), p.clone()))
            .collect(),
    );
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), "unused");
    config.auth = Auth::Keys(Arc::new(store));
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.revoke_sweep = Duration::from_millis(100);
    let source = FakeSource::new(vec![FakeSource::track(
        "dQw4w9WgXcQ",
        "Never Gonna Give You Up",
    )]);
    let s = Server::start(config, Arc::new(FakeFactory::new()), Arc::new(source))
        .await
        .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());
    addr
}

async fn request(
    addr: SocketAddr,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> u16 {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("authorization", key)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        )))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let _ = response.into_body().collect().await;
    status
}

async fn ws_open(addr: SocketAddr, key: &str, session: Option<&str>) -> Result<Ws, String> {
    let mut r = format!("ws://{addr}/v4/websocket")
        .into_client_request()
        .unwrap();
    let h = r.headers_mut();
    h.insert("Authorization", key.parse().unwrap());
    h.insert("User-Id", USER.parse().unwrap());
    h.insert("Client-Name", "KeysTest".parse().unwrap());
    if let Some(s) = session {
        h.insert("Session-Id", s.parse().unwrap());
    }
    tokio_tungstenite::connect_async(r)
        .await
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

/// Opens a session and returns it with its id.
async fn session(addr: SocketAddr, key: &str) -> (Ws, String) {
    let mut ws = ws_open(addr, key, None).await.unwrap();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(m.to_text().unwrap()).unwrap();
        if v["op"] == "ready" {
            return (ws, v["sessionId"].as_str().unwrap().to_owned());
        }
    }
}

fn player(s: &str, guild: u64) -> String {
    format!("/v4/sessions/{s}/players/{guild}")
}

/// With per-user keys `/metrics` is closed: every key would see the whole server's numbers.
/// `/health` stays open.
#[tokio::test]
async fn metrics_closed_with_keys() {
    let p = Principal::new(1, 100, limits(5, 2, 60));
    let addr = start(&[("key-a", p)]).await;
    assert_eq!(request(addr, "key-a", "GET", "/metrics", None).await, 403);
    assert_eq!(
        request(addr, "Bearer key-a", "GET", "/metrics", None).await,
        403
    );
    assert_eq!(request(addr, "nope", "GET", "/metrics", None).await, 401);
    assert_eq!(request(addr, "", "GET", "/health", None).await, 200);
}

/// The route planner changes how the whole server connects: not for per-user keys.
#[tokio::test]
async fn route_planner_closed_with_keys() {
    let p = Principal::new(1, 100, limits(5, 2, 60));
    let addr = start(&[("key-a", p)]).await;
    for (method, path) in [
        ("GET", "/v4/routeplanner/status"),
        ("POST", "/v4/routeplanner/free/all"),
        ("POST", "/v4/routeplanner/free/address"),
    ] {
        assert_eq!(
            request(addr, "key-a", method, path, None).await,
            403,
            "{path}"
        );
    }
}

#[tokio::test]
async fn keys_are_isolated() {
    let a = Principal::new(1, 100, limits(0, 0, 0));
    let b = Principal::new(2, 200, limits(0, 0, 0));
    let addr = start(&[("key-a", a), ("key-b", b)]).await;

    assert_eq!(request(addr, "wrong", "GET", "/v4/info", None).await, 401);
    assert!(ws_open(addr, "wrong", None).await.is_err());

    let (_ws, s) = session(addr, "key-a").await;
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 1),
            Some(json!({"volume": 50}))
        )
        .await,
        200
    );
    assert_eq!(
        request(
            addr,
            "key-a",
            "GET",
            &format!("/v4/sessions/{s}/players"),
            None
        )
        .await,
        200
    );
    // Another key cannot see or touch the session: it does not exist for it.
    assert_eq!(
        request(
            addr,
            "key-b",
            "GET",
            &format!("/v4/sessions/{s}/players"),
            None
        )
        .await,
        404
    );
    assert_eq!(
        request(
            addr,
            "key-b",
            "PATCH",
            &player(&s, 2),
            Some(json!({"volume": 50}))
        )
        .await,
        404
    );
    assert_eq!(
        request(addr, "key-b", "DELETE", &player(&s, 1), None).await,
        404
    );
    assert_eq!(
        request(
            addr,
            "key-b",
            "PATCH",
            &format!("/v4/sessions/{s}"),
            Some(json!({"resuming": true}))
        )
        .await,
        404
    );
}

#[tokio::test]
async fn resume_needs_the_same_key() {
    let a = Principal::new(1, 100, limits(0, 0, 0));
    let b = Principal::new(2, 200, limits(0, 0, 0));
    let addr = start(&[("key-a", a), ("key-b", b)]).await;
    let (ws, s) = session(addr, "key-a").await;
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &format!("/v4/sessions/{s}"),
            Some(json!({"resuming": true, "timeout": 60}))
        )
        .await,
        200
    );
    drop(ws);
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Same bot user id, other key: gets a new session, not the held one.
    let (_wb, sb) = session(addr, "key-b").await;
    assert_ne!(sb, s);
    // The owner takes it back.
    let mut wa = ws_open(addr, "key-a", Some(&s)).await.unwrap();
    let m = tokio::time::timeout(Duration::from_secs(5), wa.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(m.to_text().unwrap()).unwrap();
    assert_eq!(v["resumed"], true);
    assert_eq!(v["sessionId"], s.as_str());
}

#[tokio::test]
async fn player_and_session_limits() {
    let p = Principal::new(1, 100, limits(2, 1, 0));
    let addr = start(&[("key", p.clone())]).await;
    let (_ws, s) = session(addr, "key").await;
    // Second session over the limit.
    assert!(ws_open(addr, "key", None).await.is_err());

    let body = || Some(json!({"volume": 50}));
    assert_eq!(
        request(addr, "key", "PATCH", &player(&s, 1), body()).await,
        200
    );
    assert_eq!(
        request(addr, "key", "PATCH", &player(&s, 2), body()).await,
        200
    );
    assert_eq!(
        request(addr, "key", "PATCH", &player(&s, 3), body()).await,
        403
    );
    // Updating an existing player is not a new one.
    assert_eq!(
        request(addr, "key", "PATCH", &player(&s, 2), body()).await,
        200
    );
    assert_eq!(p.player_count(), 2);
    assert_eq!(
        request(addr, "key", "DELETE", &player(&s, 1), None).await,
        204
    );
    assert_eq!(p.player_count(), 1);
    assert_eq!(
        request(addr, "key", "PATCH", &player(&s, 3), body()).await,
        200
    );
}

#[tokio::test]
async fn closing_a_session_frees_its_slots() {
    let p = Principal::new(1, 100, limits(5, 1, 0));
    let addr = start(&[("key", p.clone())]).await;
    let (ws, s) = session(addr, "key").await;
    assert_eq!(
        request(
            addr,
            "key",
            "PATCH",
            &player(&s, 1),
            Some(json!({"volume": 50}))
        )
        .await,
        200
    );
    assert_eq!((p.session_count(), p.player_count()), (1, 1));
    drop(ws); // resuming off: the session is destroyed
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((p.session_count(), p.player_count()), (0, 0));
    let (_ws, _) = session(addr, "key").await;
}

#[tokio::test]
async fn load_rate() {
    let p = Principal::new(1, 100, limits(0, 0, 2));
    let addr = start(&[("key", p)]).await;
    let load = "/v4/loadtracks?identifier=dQw4w9WgXcQ";
    assert_eq!(request(addr, "key", "GET", load, None).await, 200);
    assert_eq!(request(addr, "key", "GET", load, None).await, 200);
    assert_eq!(request(addr, "key", "GET", load, None).await, 429);
    // Other endpoints are not rate limited.
    assert_eq!(request(addr, "key", "GET", "/v4/info", None).await, 200);
}

#[tokio::test]
async fn revoked_key_loses_its_sessions() {
    let p = Principal::new(1, 100, limits(0, 0, 0));
    let addr = start(&[("key", p.clone())]).await;
    let (mut ws, s) = session(addr, "key").await;
    assert_eq!(
        request(
            addr,
            "key",
            "PATCH",
            &player(&s, 1),
            Some(json!({"volume": 50}))
        )
        .await,
        200
    );
    p.revoke();
    // The socket closes after the sweep.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    assert!(closed.is_ok(), "session was not closed");
    assert_eq!(request(addr, "key", "GET", "/v4/info", None).await, 401);
    assert_eq!(p.player_count(), 0);
}

/// Players with filters on are limited per key: turning filters on over the limit is refused
/// with 400 (nothing in that PATCH is applied), turning them off or removing the player frees the
/// slot, and another key has its own slots.
#[tokio::test]
async fn filtered_players_are_limited() {
    let mut l = limits(5, 2, 60);
    l.max_filtered_players = 1;
    let p = Principal::new(1, 100, l);
    let q = Principal::new(2, 200, l);
    let addr = start(&[("key-a", p.clone()), ("key-b", q)]).await;
    let (_ws, s) = session(addr, "key-a").await;
    let nightcore = json!({"filters": {"timescale": {"speed": 1.25, "pitch": 1.25}}});
    let off = json!({"filters": {}});

    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 1),
            Some(nightcore.clone())
        )
        .await,
        200
    );
    assert_eq!(p.filtered_count(), 1);
    // The same player changing its filters keeps its slot.
    let bass = json!({"filters": {"equalizer": [{"band": 0, "gain": 0.2}]}});
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 1), Some(bass)).await,
        200
    );
    // A second filtered player: refused. Volume alone is not a filter.
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 2),
            Some(nightcore.clone())
        )
        .await,
        400
    );
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 2),
            Some(json!({"volume": 50}))
        )
        .await,
        200
    );
    // Defaults are not filters (they change nothing).
    let idle = json!({"filters": {"tremolo": {"depth": 0}, "lowPass": {"smoothing": 1}}});
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 2), Some(idle)).await,
        200
    );
    assert_eq!(p.filtered_count(), 1);

    // Another key is not affected.
    let (_wb, sb) = session(addr, "key-b").await;
    assert_eq!(
        request(
            addr,
            "key-b",
            "PATCH",
            &player(&sb, 3),
            Some(nightcore.clone())
        )
        .await,
        200
    );

    // Filters off on player 1: player 2 may have them.
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 1), Some(off)).await,
        200
    );
    assert_eq!(p.filtered_count(), 0);
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 2),
            Some(nightcore.clone())
        )
        .await,
        200
    );
    // Removing the player frees the slot.
    assert_eq!(
        request(addr, "key-a", "DELETE", &player(&s, 2), None).await,
        204
    );
    assert_eq!(p.filtered_count(), 0);
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 1), Some(nightcore)).await,
        200
    );
    assert_eq!(p.filtered_count(), 1);
}

/// A PATCH refused after its filters were looked at (here a track code that does not decode)
/// applies nothing, so the filter slot stays as it was: no slot freed for a player that keeps its
/// filters, none held for a player that never got them.
#[tokio::test]
async fn a_refused_patch_leaves_the_filter_slot() {
    let mut l = limits(5, 2, 60);
    l.max_filtered_players = 1;
    let p = Principal::new(1, 100, l);
    let addr = start(&[("key-a", p.clone())]).await;
    let (_ws, s) = session(addr, "key-a").await;
    let nightcore = json!({"filters": {"timescale": {"speed": 1.25, "pitch": 1.25}}});
    let bad_track = json!({"encoded": "not a track"});

    // Filters on with a bad track: 400, no slot kept.
    let mut on_bad = nightcore.clone();
    on_bad["track"] = bad_track.clone();
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 1), Some(on_bad)).await,
        400
    );
    assert_eq!(p.filtered_count(), 0);

    // Player 1 has filters; turning them off with a bad track is refused and keeps its slot, so
    // player 2 still cannot have filters.
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 1),
            Some(nightcore.clone())
        )
        .await,
        200
    );
    assert_eq!(
        request(
            addr,
            "key-a",
            "PATCH",
            &player(&s, 1),
            Some(json!({"filters": {}, "track": bad_track}))
        )
        .await,
        400
    );
    assert_eq!(p.filtered_count(), 1);
    assert_eq!(
        request(addr, "key-a", "PATCH", &player(&s, 2), Some(nightcore)).await,
        400
    );
}

/// `<key>:lavalink` picks Lavalink's track codes for that request; `:rl1` or no suffix gives RL1.
/// The key itself (sessions, players, limits) is the same with or without the suffix.
#[tokio::test]
async fn codes_chosen_by_a_key_suffix() {
    let a = Principal::new(1, 1, limits(0, 0, 0));
    let addr = start(&[("rl_a", a.clone())]).await;
    let send = |key: String, method: &'static str, path: String, body: Option<Value>| async move {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
        tokio::spawn(connection);
        let request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", addr.to_string())
            .header("authorization", key)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                body.map(|b| b.to_string()).unwrap_or_default(),
            )))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
        )
    };
    let load = |key: &'static str| {
        send(
            key.into(),
            "GET",
            "/v4/loadtracks?identifier=dQw4w9WgXcQ".into(),
            None,
        )
    };
    let code = |v: &Value| v["data"]["encoded"].as_str().unwrap().to_owned();
    assert!(code(&load("rl_a:lavalink").await.1).starts_with("QAAA"));
    assert!(code(&load("rl_a:rl1").await.1).starts_with("RL1"));
    assert!(code(&load("rl_a").await.1).starts_with("RL1"));
    // An unknown key stays unknown with a suffix.
    assert_eq!(load("rl_x:lavalink").await.0, 401);

    // The same key with a suffix opens a session and plays by identifier with Lavalink's code.
    let (_ws, s) = session(addr, "rl_a:lavalink").await;
    let (status, p) = send(
        "rl_a:lavalink".into(),
        "PATCH",
        player(&s, 1),
        Some(json!({"track": {"identifier": "dQw4w9WgXcQ"}})),
    )
    .await;
    assert_eq!(status, 200, "{p}");
    assert!(p["track"]["encoded"].as_str().unwrap().starts_with("QAAA"));
    // The session belongs to the key: the bare key reaches it too.
    assert_eq!(send("rl_a".into(), "GET", player(&s, 1), None).await.0, 200);
    assert_eq!(a.player_count(), 1);
}

/// The hosted report's key usage: which bot (user id, Client-Name) uses each key, its players.
#[tokio::test]
async fn key_usage_for_the_admin_panel() {
    let a = Principal::new(7, 1, limits(0, 0, 0));
    let store = Store([("rl_a".to_string(), a.clone())].into_iter().collect());
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), "unused");
    config.auth = Auth::Keys(Arc::new(store));
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    let source = FakeSource::new(vec![FakeSource::track(
        "dQw4w9WgXcQ",
        "Never Gonna Give You Up",
    )]);
    let s = Server::start(config, Arc::new(FakeFactory::new()), Arc::new(source))
        .await
        .unwrap();
    let addr = s.addr();
    let observer = s.observer();
    tokio::spawn(s.run());

    assert_eq!(observer.key_usage(), Vec::<Value>::new());
    let (_ws, session_id) = session(addr, "rl_a").await;
    assert_eq!(
        request(
            addr,
            "rl_a",
            "PATCH",
            &player(&session_id, 5),
            Some(json!({"volume": 50}))
        )
        .await,
        200
    );
    let u = observer.key_usage();
    assert_eq!(u.len(), 1);
    assert_eq!(u[0]["id"], 7);
    assert_eq!(u[0]["players"], 1);
    assert_eq!(u[0]["playing"], 0);
    assert_eq!(
        u[0]["sessions"],
        json!([{"bot": USER, "client": "KeysTest", "connected": true}])
    );
}
