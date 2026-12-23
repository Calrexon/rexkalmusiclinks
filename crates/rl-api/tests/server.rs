//! Lavalink v4 server end to end: with the fake engine + fake source, the sequences from
//! `docs/lavalink-trafik.md` §9 using a hyper client and tokio-tungstenite.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rl_api::fake::{FakeFactory, FakeSource};
use rl_api::{Config, Server};
use rl_player::{FrameStats, PlayerEvent};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const PASSWORD: &str = "secret-password";
const GUILD: u64 = 111_222_333_444_555_666;
const A: &str = "dQw4w9WgXcQ";
const B: &str = "9bZkp7q19f0";
const C: &str = "kJQP7kiw5Fk";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Env {
    addr: SocketAddr,
    factory: FakeFactory,
    source: Arc<FakeSource>,
}

fn catalog() -> Vec<rl_youtube::youtube::Track> {
    vec![
        FakeSource::track(A, "Never Gonna Give You Up"),
        FakeSource::track(B, "Gangnam Style"),
        FakeSource::track(C, "Despacito Gonna"),
    ]
}

async fn env_with_intervals(update: Duration, stats: Duration) -> Env {
    setup_env(update, stats, None).await
}

async fn setup_env(
    update: Duration,
    stats: Duration,
    spotify: Option<Arc<rl_sources::Spotify>>,
) -> Env {
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = update;
    config.stats_interval = stats;
    config.spotify = spotify;
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());
    Env {
        addr,
        factory,
        source,
    }
}

/// Long intervals: so the flood of `stats`/`playerUpdate` does not disturb the tests.
async fn env() -> Env {
    env_with_intervals(Duration::from_secs(600), Duration::from_secs(600)).await
}

async fn request_with_password(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
    password: &str,
) -> (u16, String) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let body = body.map(|g| g.to_string()).unwrap_or_default();
    let request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("authorization", password)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let b = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(b.to_vec()).unwrap())
}

async fn request(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (d, text) = request_with_password(addr, method, path, body, PASSWORD).await;
    let v = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (d, v)
}

async fn ws_open_with_headers(addr: SocketAddr, headers: &[(&str, &str)]) -> Result<Ws, String> {
    let mut r = format!("ws://{addr}/v4/websocket?trace=true")
        .into_client_request()
        .unwrap();
    for (name, value) in headers {
        r.headers_mut().insert(
            hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    tokio_tungstenite::connect_async(r)
        .await
        .map(|(ws, _)| ws)
        .map_err(|h| h.to_string())
}

async fn ws_open(addr: SocketAddr, session: Option<&str>) -> Ws {
    let mut b = vec![
        ("Authorization", PASSWORD),
        ("User-Id", "987654321098765432"),
        ("Client-Name", "RezaletBotTest"),
    ];
    if let Some(o) = session {
        b.push(("Session-Id", o));
    }
    ws_open_with_headers(addr, &b).await.unwrap()
}

/// The first JSON message matching the condition (the rest are skipped).
async fn wait_for(ws: &mut Ws, cond: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if cond(&v) {
                        return v;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("WS ended unexpectedly: {other:?}"),
            }
        }
    })
    .await
    .expect("expected message did not arrive")
}

async fn event(ws: &mut Ws, kind: &str) -> Value {
    wait_for(ws, |v| v["op"] == "event" && v["type"] == kind).await
}

/// `true` if no message matching the condition arrives within `duration`.
async fn never_arrives(ws: &mut Ws, duration: Duration, cond: impl Fn(&Value) -> bool) -> bool {
    tokio::time::timeout(duration, wait_for(ws, cond))
        .await
        .is_err()
}

async fn ready(ws: &mut Ws) -> Value {
    wait_for(ws, |v| v["op"] == "ready").await
}

async fn close(mut ws: Ws) {
    let _ = ws.close(None).await;
    while let Some(Ok(_)) = ws.next().await {}
}

fn player_path(session: &str) -> String {
    format!("/v4/sessions/{session}/players/{GUILD}?trace=true")
}

async fn encoded_track(addr: SocketAddr, id: &str) -> Value {
    let (d, v) = request(
        addr,
        "GET",
        &format!(
            "/v4/loadtracks?trace=true&identifier=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}"
        ),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["loadType"], "track", "{v}");
    v["data"].clone()
}

fn voice() -> Value {
    json!({"token": "tok", "endpoint": "c-mxp01.discord.media:2087", "sessionId": "ses1", "channelId": "42"})
}

/// Opens a session, gives the player voice info and plays `id` (until TrackStart arrives).
async fn playing_session(o: &Env, resume: Option<u64>) -> (Ws, String, Value) {
    let mut ws = ws_open(o.addr, None).await;
    let r = ready(&mut ws).await;
    let s = r["sessionId"].as_str().unwrap().to_owned();
    if let Some(t) = resume {
        let (d, v) = request(
            o.addr,
            "PATCH",
            &format!("/v4/sessions/{s}?trace=true"),
            Some(json!({"resuming": true, "timeout": t})),
        )
        .await;
        assert_eq!(d, 200);
        assert_eq!(v, json!({"resuming": true, "timeout": t}));
    }
    let a = encoded_track(o.addr, A).await;
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": a["encoded"], "userData": {"requester": {"id": "7"}}}, "volume": 80, "voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["identifier"], A);
    (ws, s, a)
}

#[tokio::test]
async fn startup_and_rest_endpoints() {
    let o = env().await;
    let mut ws = ws_open(o.addr, None).await;
    let r = ready(&mut ws).await;
    assert_eq!(r["resumed"], false);
    assert_eq!(r["sessionId"].as_str().unwrap().len(), 16);
    // §9: stats right after ready; frameStats is null while nothing plays.
    let s = wait_for(&mut ws, |v| v["op"] == "stats").await;
    assert!(s["frameStats"].is_null());
    assert_eq!(s["players"], 0);
    assert!(s["memory"]["allocated"].as_u64().unwrap() > 0);
    assert!(s["cpu"]["cores"].as_u64().unwrap() >= 1);

    let (d, text) =
        request_with_password(o.addr, "GET", "/version?trace=true", None, PASSWORD).await;
    assert_eq!(d, 200);
    assert!(text.starts_with("4."));

    let (d, v) = request(o.addr, "GET", "/v4/info?trace=true", None).await;
    assert_eq!(d, 200);
    assert_eq!(v["sourceManagers"], json!(["youtube"]));
    assert_eq!(v["version"]["major"], 4);
    assert!(v["jvm"].is_string() && v["lavaplayer"].is_string());
    let names: Vec<&str> = v["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "lavalink-filter-plugin",
            "lavasearch-plugin",
            "lavadspx-plugin"
        ]
    );
    let filters = v["filters"].as_array().unwrap();
    for f in [
        "timescale",
        "lowPass",
        "reverb",
        "echo",
        "highPass",
        "compressor",
    ] {
        assert!(filters.contains(&json!(f)), "{f}");
    }

    let (d, v) = request(o.addr, "GET", "/v4/stats?trace=true", None).await;
    assert_eq!(d, 200);
    assert!(v["frameStats"].is_null());
    for field in ["players", "playingPlayers", "uptime"] {
        assert!(v[field].is_u64(), "{field}");
    }
    assert!(v["cpu"]["lavalinkLoad"].is_number() && v["cpu"]["systemLoad"].is_number());
    assert!(v["memory"]["used"].is_u64());
}

#[tokio::test]
async fn auth_and_errors() {
    let o = env().await;
    let (d, text) = request_with_password(o.addr, "GET", "/v4/info", None, "wrong").await;
    assert_eq!(d, 401);
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["status"], 401);
    assert!(v["timestamp"].is_u64() && v["error"].is_string() && v["message"].is_string());
    assert_eq!(v["path"], "/v4/info");

    let h = ws_open_with_headers(
        o.addr,
        &[
            ("Authorization", "wrong"),
            ("User-Id", "1"),
            ("Client-Name", "x"),
        ],
    )
    .await
    .unwrap_err();
    assert!(h.contains("401"), "{h}");
    let h = ws_open_with_headers(o.addr, &[("Authorization", PASSWORD), ("Client-Name", "x")])
        .await
        .unwrap_err();
    assert!(h.contains("400"), "{h}");

    // Unknown session → 404 Lavalink error JSON (the bot bases its retry on this).
    for (method, path, body) in [
        (
            "PATCH",
            "/v4/sessions/missing?trace=true".to_owned(),
            Some(json!({"resuming": true, "timeout": 180})),
        ),
        ("GET", "/v4/sessions/missing/players".to_owned(), None),
        ("PATCH", player_path("missing"), Some(json!({"volume": 50}))),
        ("DELETE", player_path("missing"), None),
    ] {
        let (d, v) = request(o.addr, method, &path, body).await;
        assert_eq!(d, 404, "{method} {path}");
        assert_eq!(v["status"], 404);
        assert_eq!(v["error"], "Not Found");
        assert!(v["timestamp"].is_u64() && v["message"].is_string() && v["path"].is_string());
    }

    let mut ws = ws_open(o.addr, None).await;
    let s = ready(&mut ws).await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (d, v) = request(o.addr, "GET", &player_path(&s), None).await;
    assert_eq!(d, 404);
    assert_eq!(v["message"], "Player not found");
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"volume": "loud"})),
    )
    .await;
    assert_eq!(d, 400);
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"voice": {"token": "t"}})),
    )
    .await;
    assert_eq!(d, 400);
}

/// A sample's value from the `/metrics` text (`name` with its labels, as written).
fn metric(text: &str, name: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
        .unwrap_or_else(|| {
            panic!(
                "{name} missing in
{text}"
            )
        })
        .parse()
        .unwrap()
}

#[tokio::test]
async fn health_and_metrics() {
    let o = env().await;
    // /health: no password needed (load balancers), any password ignored.
    for password in ["", "wrong"] {
        let (d, text) = request_with_password(o.addr, "GET", "/health", None, password).await;
        assert_eq!(d, 200);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["status"], "UP");
        assert_eq!(v["players"], 0);
        assert!(v["uptime"].is_u64());
    }
    let (d, _) = request_with_password(o.addr, "POST", "/health", None, "").await;
    assert_eq!(d, 405);

    // /metrics: the password, bare or as Prometheus sends it (`Bearer`).
    let (d, _) = request_with_password(o.addr, "GET", "/metrics", None, "").await;
    assert_eq!(d, 401);
    let (d, _) = request_with_password(o.addr, "GET", "/metrics", None, "Bearer wrong").await;
    assert_eq!(d, 401);
    let bearer = format!("Bearer {PASSWORD}");
    let (d, _) = request_with_password(o.addr, "GET", "/metrics", None, &bearer).await;
    assert_eq!(d, 200);
    // `Bearer` is only understood on /metrics.
    let (d, _) = request_with_password(o.addr, "GET", "/v4/info", None, &bearer).await;
    assert_eq!(d, 401);
    let (d, _) = request_with_password(o.addr, "POST", "/metrics", None, PASSWORD).await;
    assert_eq!(d, 405);

    let scrape = || async {
        let (d, text) = request_with_password(o.addr, "GET", "/metrics", None, PASSWORD).await;
        assert_eq!(d, 200);
        text
    };
    let before = scrape().await;
    assert_eq!(metric(&before, "rezaletlink_players"), 0.0);
    assert!(metric(&before, "rezaletlink_memory_used_bytes") > 0.0);

    // A failed search, a playing track, an exception, a stuck track, Discord closing the voice
    // connection: each is counted.
    request(
        o.addr,
        "GET",
        "/v4/loadtracks?identifier=ytsearch%3Anosuchthing",
        None,
    )
    .await;
    let (mut ws, _, _) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    f.event(PlayerEvent::TrackStuck {
        threshold_ms: 10_000,
    });
    event(&mut ws, "TrackStuckEvent").await;
    f.event(PlayerEvent::VoiceClosed {
        code: 4006,
        reason: "Session is no longer valid.".into(),
        by_remote: true,
    });
    event(&mut ws, "WebSocketClosedEvent").await;
    f.fail("download dropped");
    event(&mut ws, "TrackEndEvent").await;

    let after = scrape().await;
    let delta = |name: &str| metric(&after, name) - metric(&before, name);
    assert_eq!(
        delta("rezaletlink_track_loads_total{result=\"empty\"}"),
        1.0
    );
    // `encoded_track` in `playing_session` loads one track.
    assert_eq!(
        delta("rezaletlink_track_loads_total{result=\"track\"}"),
        1.0
    );
    assert_eq!(delta("rezaletlink_tracks_started_total"), 1.0);
    assert_eq!(delta("rezaletlink_tracks_stuck_total"), 1.0);
    assert_eq!(
        delta("rezaletlink_voice_closed_total{by_remote=\"true\"}"),
        1.0
    );
    assert_eq!(
        delta("rezaletlink_voice_closed_total{by_remote=\"false\"}"),
        0.0
    );
    assert_eq!(delta("rezaletlink_track_exceptions_total"), 1.0);
    assert_eq!(delta("rezaletlink_tracks_load_failed_total"), 1.0);
    assert_eq!(metric(&after, "rezaletlink_sessions"), 1.0);
    assert_eq!(metric(&after, "rezaletlink_players"), 1.0);
    close(ws).await;
}

#[tokio::test]
async fn loadtracks_types() {
    let o = env().await;
    let load = |t: &str| {
        let path = format!("/v4/loadtracks?trace=true&identifier={t}");
        let addr = o.addr;
        async move { request(addr, "GET", &path, None).await.1 }
    };
    let v = load("ytsearch%3Agonna").await;
    assert_eq!(v["loadType"], "search");
    let d = v["data"].as_array().unwrap();
    assert_eq!(d.len(), 2);
    let i = &d[0]["info"];
    assert_eq!(i["identifier"], A);
    assert_eq!(i["sourceName"], "youtube");
    assert_eq!(i["isSeekable"], true);
    assert_eq!(i["isStream"], false);
    assert_eq!(i["length"], 180_000);
    assert_eq!(i["uri"], format!("https://www.youtube.com/watch?v={A}"));
    assert!(i["artworkUrl"].is_string() && i["isrc"].is_null());
    assert!(d[0]["encoded"].as_str().unwrap().starts_with("RL1"));
    assert_eq!(d[0]["pluginInfo"], json!({}));

    // Spaces as %20 or +.
    assert_eq!(
        load("ytsearch:never%20gonna").await["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        load("ytsearch:gangnam+style").await["data"][0]["info"]["identifier"],
        B
    );
    assert_eq!(load("ytmsearch:despacito").await["loadType"], "search");
    assert_eq!(load("ytsearch:nosuchthing").await["loadType"], "empty");

    let v = load(&format!("https://youtu.be/{B}")).await;
    assert_eq!(v["loadType"], "track");
    assert_eq!(v["data"]["info"]["title"], "Gangnam Style");
    // Copied from a message with punctuation after it: still the video.
    for tail in ["%29", ".", "%29.", "%3E", "!"] {
        let v = load(&format!(
            "https%3A%2F%2Fmusic.youtube.com%2Fwatch%3Fv%3D{B}{tail}"
        ))
        .await;
        assert_eq!(v["data"]["info"]["identifier"], B, "{tail}");
    }

    let v = load("https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLabc").await;
    assert_eq!(v["loadType"], "playlist");
    assert_eq!(v["data"]["info"]["name"], "Playlist PLabc");
    assert_eq!(v["data"]["info"]["selectedTrack"], -1);
    assert_eq!(v["data"]["tracks"].as_array().unwrap().len(), 3);
    assert!(v["data"]["pluginInfo"].is_object());

    // Mix: watch?v=<id>&list=RD<id>
    let v = load(&format!(
        "https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{B}%26list%3DRD{B}"
    ))
    .await;
    assert_eq!(v["loadType"], "playlist");
    assert_eq!(v["data"]["info"]["selectedTrack"], 1);

    // Spotify disabled: search is empty, a URL gives an error with a clear message (the bot does
    // not send these URLs anyway if it does not see `spotify` in `sourceManagers`).
    let v = load("https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fabc").await;
    assert_eq!(v["loadType"], "error");
    assert!(
        v["data"]["message"]
            .as_str()
            .unwrap()
            .contains("spotify_client_id")
    );
    // SoundCloud disabled (the default): its searches and URLs are empty, as before.
    for empty_id in [
        "spsearch:despacito",
        "scsearch:despacito",
        "https%3A%2F%2Fsoundcloud.com%2Fa%2Fb",
        "just%20text",
    ] {
        let v = load(empty_id).await;
        assert_eq!(v["loadType"], "empty", "{empty_id}");
        assert_eq!(v["data"], json!({}));
    }

    let v = load("ytsearch:error").await;
    assert_eq!(v["loadType"], "error");
    for field in ["message", "severity", "cause"] {
        assert!(v["data"][field].is_string(), "{field}");
    }
    let v = load("https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DAAAAAAAAAAA").await;
    assert_eq!(v["loadType"], "error");

    let (d, _) = request(o.addr, "GET", "/v4/loadtracks", None).await;
    assert_eq!(d, 400);
}

/// §9 "Play" and "Skip": track → voice in a separate PATCH → connected:true + TrackStart;
/// encoded:null → TrackEnd stopped; at the same time the next one with noReplace → TrackStart.
#[tokio::test]
async fn play_skip_and_noreplace() {
    let o = env().await;
    let mut ws = ws_open(o.addr, None).await;
    let s = ready(&mut ws).await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (d, v) = request(
        o.addr,
        "PATCH",
        &format!("/v4/sessions/{s}"),
        Some(json!({"resuming": true, "timeout": 180})),
    )
    .await;
    assert_eq!((d, v), (200, json!({"resuming": true, "timeout": 180})));

    let a = encoded_track(o.addr, A).await;
    let data = json!({"requester": {"id": "7", "displayName": "Mustafa"}, "other": [1, 2]});
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": a["encoded"], "userData": data, "extraField": true}, "volume": 80})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(p["guildId"], GUILD.to_string());
    assert_eq!(p["track"]["encoded"], a["encoded"]);
    assert_eq!(p["track"]["userData"], data);
    assert_eq!(p["volume"], 80);
    assert_eq!(p["paused"], false);
    assert_eq!(p["state"]["connected"], false);
    assert!(p["voice"].get("connected").is_none());
    assert_eq!(p["filters"], json!({}));
    // The track does not start while voice is not connected.
    assert!(
        never_arrives(&mut ws, Duration::from_millis(200), |v| v["type"]
            == "TrackStartEvent")
        .await
    );

    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(
        p["voice"],
        json!({"token": "tok", "endpoint": "c-mxp01.discord.media:2087", "sessionId": "ses1"})
    );
    let g = wait_for(&mut ws, |v| v["op"] == "playerUpdate").await;
    assert_eq!(g["guildId"], GUILD.to_string());
    assert_eq!(g["state"]["connected"], true);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["guildId"], GUILD.to_string());
    assert_eq!(start["track"]["encoded"], a["encoded"]);
    assert_eq!(start["track"]["info"]["title"], "Never Gonna Give You Up");
    assert_eq!(start["track"]["userData"], data);
    let f = o.factory.player(GUILD).unwrap();
    assert_eq!(f.user, 987_654_321_098_765_432);
    assert_eq!(
        f.commands()[..2],
        ["volume:80".to_owned(), format!("play:{A}@0")]
    );

    // Skip.
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": null}, "paused": false})),
    )
    .await;
    assert_eq!(d, 200);
    assert!(p["track"].is_null());
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "stopped");
    assert_eq!(end["track"]["encoded"], a["encoded"]);
    assert_eq!(end["track"]["userData"], data);

    let b = encoded_track(o.addr, B).await;
    let (d, p) = request(
        o.addr,
        "PATCH",
        &format!("{}&noReplace=true", player_path(&s)),
        Some(json!({"track": {"encoded": b["encoded"], "userData": {"n": 2}}, "volume": 80, "position": 0})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(p["track"]["info"]["identifier"], B);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["identifier"], B);
    assert_eq!(start["track"]["userData"], json!({"n": 2}));

    // noReplace while playing: not interrupted, position not sought either.
    f.set_position(42_000);
    let c = encoded_track(o.addr, C).await;
    let (d, p) = request(
        o.addr,
        "PATCH",
        &format!("{}&noReplace=true", player_path(&s)),
        Some(json!({"track": {"encoded": c["encoded"]}, "volume": 80, "position": 0})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(p["track"]["info"]["identifier"], B);
    assert_eq!(p["track"]["info"]["position"], 42_000);
    assert_eq!(p["state"]["position"], 42_000);
    assert!(never_arrives(&mut ws, Duration::from_millis(300), |v| v["op"] == "event").await);
    assert!(
        !f.commands()
            .iter()
            .any(|k| k.starts_with(&format!("play:{C}")) || k.starts_with("seek"))
    );

    // Without noReplace: the old track ends with `replaced`, the event carries the old track.
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": c["encoded"]}, "position": 5000})),
    )
    .await;
    assert_eq!(d, 200);
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "replaced");
    assert_eq!(end["track"]["info"]["identifier"], B);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["identifier"], C);
    assert_eq!(start["track"]["userData"], json!({}));
    assert!(f.commands().contains(&format!("play:{C}@5000")));

    // Ended on its own → finished; then track is null.
    f.finish();
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "finished");
    assert_eq!(end["track"]["info"]["identifier"], C);
    let (d, p) = request(o.addr, "GET", &player_path(&s), None).await;
    assert_eq!(d, 200);
    assert!(p["track"].is_null());
    let (_, list) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn pause_volume_seek_filters() {
    let o = env().await;
    let (_ws, s, _) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    let path = player_path(&s);
    let (_, p) = request(o.addr, "PATCH", &path, Some(json!({"paused": true}))).await;
    assert_eq!(p["paused"], true);
    let (_, st) = request(o.addr, "GET", "/v4/stats", None).await;
    assert_eq!(
        (st["players"].clone(), st["playingPlayers"].clone()),
        (json!(1), json!(0))
    );
    let (_, p) = request(
        o.addr,
        "PATCH",
        &path,
        Some(json!({"paused": false, "volume": 5000})),
    )
    .await;
    assert_eq!(
        (p["paused"].clone(), p["volume"].clone()),
        (json!(false), json!(1000))
    );
    let (_, p) = request(o.addr, "PATCH", &path, Some(json!({"position": 0}))).await;
    assert_eq!(p["state"]["position"], 0);
    let (_, p) = request(
        o.addr,
        "PATCH",
        &path,
        Some(json!({"filters": {"timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1}, "equalizer": [null, null, {"band": 10, "gain": 0.1}]}})),
    )
    .await;
    assert_eq!(
        p["filters"]["equalizer"],
        json!([{"band": 10, "gain": 0.1}])
    );
    assert_eq!(p["filters"]["timescale"]["speed"], 1.25);
    // lavalink-client's reverb toggle and a NodeLink-style effect come back as sent.
    let reverb = json!({"delays": [0.037, 0.042, 0.048, 0.053], "gains": [0.84, 0.83, 0.82, 0.81]});
    let (d, p) = request(
        o.addr,
        "PATCH",
        &path,
        Some(
            json!({"filters": {"pluginFilters": {"lavalink-filter-plugin": {"reverb": reverb}},
                                "echo": {"delay": 300, "feedback": 0.3, "mix": 0.3}}}),
        ),
    )
    .await;
    assert_eq!(d, 200, "{p}");
    assert_eq!(
        p["filters"]["pluginFilters"]["lavalink-filter-plugin"]["reverb"],
        reverb
    );
    assert_eq!(p["filters"]["echo"]["delay"], 300);
    // `filters` replaces all of them (§9).
    let (_, p) = request(o.addr, "PATCH", &path, Some(json!({"filters": {}}))).await;
    assert_eq!(p["filters"], json!({}));
    // The same voice info does not rebuild the connection.
    request(o.addr, "PATCH", &path, Some(json!({"voice": voice()}))).await;
    let k = f.commands();
    assert_eq!(k.iter().filter(|k| k.starts_with("voice_info")).count(), 1);
    for expected in [
        "pause:true",
        "pause:false",
        "volume:1000",
        "seek:0",
        "filters:{}",
    ] {
        assert!(k.iter().any(|x| x == expected), "{expected} missing: {k:?}");
    }
}

#[tokio::test]
async fn error_stuck_and_corrupt_code() {
    let o = env().await;
    let (mut ws, s, a) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    f.event(PlayerEvent::TrackStuck {
        threshold_ms: 10_000,
    });
    let t = event(&mut ws, "TrackStuckEvent").await;
    assert_eq!(t["thresholdMs"], 10_000);
    assert_eq!(t["track"]["encoded"], a["encoded"]);

    f.fail("download dropped");
    let h = event(&mut ws, "TrackExceptionEvent").await;
    assert_eq!(h["exception"]["message"], "download dropped");
    assert_eq!(h["exception"]["severity"], "fault");
    assert!(h["exception"]["cause"].is_string());
    assert_eq!(h["track"]["info"]["identifier"], A);
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "loadFailed");

    // Undecodable code: 400 + exception + loadFailed so the bot can advance its queue.
    let (d, v) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": "QAAAjQIAJVJpY2sgQXN0bGV5", "userData": {"u": 1}}})),
    )
    .await;
    assert_eq!(d, 400);
    assert_eq!(v["status"], 400);
    let h = event(&mut ws, "TrackExceptionEvent").await;
    assert_eq!(h["track"]["encoded"], "QAAAjQIAJVJpY2sgQXN0bGV5");
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "loadFailed");
    assert_eq!(end["track"]["userData"], json!({"u": 1}));
    assert!(
        f.commands()
            .iter()
            .filter(|k| k.starts_with("play:"))
            .count()
            == 1
    );
}

#[tokio::test]
async fn code_decodes_after_restart() {
    let o1 = env().await;
    let a = encoded_track(o1.addr, A).await;
    // A separate server (instead of a restart): must decode without outside state.
    let o2 = env().await;
    let k = a["encoded"].as_str().unwrap();
    let (d, v) = request(
        o2.addr,
        "GET",
        &format!("/v4/decodetrack?encodedTrack={k}"),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["info"], a["info"]);
    let (d, _) = request(
        o2.addr,
        "GET",
        "/v4/decodetrack?encodedTrack=RL1broken",
        None,
    )
    .await;
    assert_eq!(d, 400);
}

/// `track_encoding = "lavalink"`: loaded tracks get Lavalink's codes, which decode and play.
#[tokio::test]
async fn lavalink_track_encoding() {
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.track_encoding = rl_api::track::TrackEncoding::Lavalink;
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let o = Env {
        addr: s.addr(),
        factory,
        source,
    };
    tokio::spawn(s.run());

    // loadtracks (a search and a single track): Lavalink's base64 codes, the same for the same
    // track.
    let (d, v) = request(
        o.addr,
        "GET",
        "/v4/loadtracks?identifier=ytsearch%3Agonna",
        None,
    )
    .await;
    assert_eq!(d, 200);
    let code = v["data"][0]["encoded"].as_str().unwrap().to_owned();
    assert!(code.starts_with("QAAA"), "{code}");
    assert_eq!(encoded_track(o.addr, A).await["encoded"], code);

    // decodetrack gives the track back.
    let (d, t) = request(
        o.addr,
        "GET",
        &format!(
            "/v4/decodetrack?encodedTrack={}",
            code.replace('+', "%2B")
                .replace('/', "%2F")
                .replace('=', "%3D")
        ),
        None,
    )
    .await;
    assert_eq!(d, 200, "{t}");
    assert_eq!(t["encoded"], code.as_str());
    assert_eq!(t["info"]["identifier"], A);

    // It plays, and a track given by identifier gets the same code.
    let (ws, session, _) = playing_session(&o, None).await;
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&session),
        Some(json!({"track": {"identifier": format!("https://www.youtube.com/watch?v={A}")}})),
    )
    .await;
    assert_eq!(d, 200, "{p}");
    assert_eq!(p["track"]["encoded"], code.as_str());
    close(ws).await;
}

/// With a password: `<password>:lavalink` picks Lavalink's codes per request, and a password that
/// itself ends in a suffix still works.
#[tokio::test]
async fn codes_chosen_by_a_password_suffix() {
    let o = env().await;
    let load = |password: String| {
        let addr = o.addr;
        async move {
            let (d, text) = request_with_password(
                addr,
                "GET",
                "/v4/loadtracks?identifier=ytsearch%3Agonna",
                None,
                &password,
            )
            .await;
            (
                d,
                serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
            )
        }
    };
    let code = |v: &Value| v["data"][0]["encoded"].as_str().unwrap().to_owned();
    let (d, v) = load(format!("{PASSWORD}:lavalink")).await;
    assert_eq!(d, 200);
    assert!(code(&v).starts_with("QAAA"));
    assert!(code(&load(format!("{PASSWORD}:rl1")).await.1).starts_with("RL1"));
    assert_eq!(load("wrong:lavalink".into()).await.0, 401);

    // A password ending in ":rl1" is still that password.
    let factory = FakeFactory::new();
    let config = Config::new("127.0.0.1:0".parse().unwrap(), "secret:rl1");
    let s = Server::start(
        config,
        Arc::new(factory),
        Arc::new(FakeSource::new(catalog())),
    )
    .await
    .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());
    let (d, _) = request_with_password(addr, "GET", "/v4/info", None, "secret:rl1").await;
    assert_eq!(d, 200);
}

/// A server with `state_file` (one per "process"); the saver writes the file on demand.
async fn state_env(path: &std::path::Path) -> (Env, rl_api::StateSaver) {
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.state_file = Some(path.to_owned());
    config.restored_voice_grace = Duration::from_millis(300);
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let addr = s.addr();
    let saver = s.state_saver().unwrap();
    tokio::spawn(s.run());
    (
        Env {
            addr,
            factory,
            source,
        },
        saver,
    )
}

#[tokio::test]
async fn players_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("rl-state-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let _ = std::fs::remove_file(&path);

    // Before: a resuming session plays A at 42 s, paused, volume 70, with a filter.
    let (o1, saver1) = state_env(&path).await;
    let (mut ws, s, _) = playing_session(&o1, Some(120)).await;
    let a = encoded_track(o1.addr, A).await;
    let (d, _) = request(
        o1.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"volume": 70, "paused": true, "filters": {"timescale": {"speed": 1.2}}})),
    )
    .await;
    assert_eq!(d, 200);
    o1.factory.player(GUILD).unwrap().set_position(42_000);
    saver1.save();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["id"], s.as_str());
    assert_eq!(saved["sessions"][0]["players"][0]["position"], 42_000);
    close(ws).await;

    // After: a new server takes the file (and deletes it); the player reconnects and plays on.
    let (o2, _saver2) = state_env(&path).await;
    assert!(!path.exists());
    let f = o2.factory.player(GUILD).unwrap();
    let commands = f.commands();
    assert!(
        commands.contains(&"voice_info:ses1".to_owned()),
        "{commands:?}"
    );
    assert!(
        commands.contains(&format!("play:{A}@42000")),
        "{commands:?}"
    );
    assert!(commands.contains(&"volume:70".to_owned()), "{commands:?}");
    assert!(commands.contains(&"pause:true".to_owned()), "{commands:?}");
    let (d, v) = request(o2.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 200);
    assert_eq!(v[0]["track"]["encoded"], a["encoded"]);
    assert_eq!(v[0]["track"]["userData"]["requester"]["id"], "7");
    assert_eq!(v[0]["filters"]["timescale"]["speed"], 1.2);
    assert_eq!(v[0]["voice"]["sessionId"], "ses1");

    // The client comes back with its Session-Id: resumed, and no second TrackStartEvent.
    ws = ws_open(o2.addr, Some(&s)).await;
    let r = ready(&mut ws).await;
    assert_eq!(r["resumed"], true);
    assert!(
        never_arrives(&mut ws, Duration::from_millis(300), |v| v["type"]
            == "TrackStartEvent")
        .await
    );
    // The next track starts as usual.
    let b = encoded_track(o2.addr, B).await;
    let (d, _) = request(
        o2.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": b["encoded"]}, "paused": false})),
    )
    .await;
    assert_eq!(d, 200);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["identifier"], B);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn restored_player_gives_way_to_a_new_session() {
    let dir = std::env::temp_dir().join(format!("rl-state-orphan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let _ = std::fs::remove_file(&path);
    let (o1, saver1) = state_env(&path).await;
    let (ws, old, _) = playing_session(&o1, Some(120)).await;
    saver1.save();
    close(ws).await;

    // The client does not resume: it opens a new session and makes a player for the same guild.
    let (o2, _saver2) = state_env(&path).await;
    let restored = o2.factory.player(GUILD).unwrap();
    let (_ws, new, _) = playing_session(&o2, None).await;
    assert_ne!(old, new);
    assert!(restored.is_closed(), "the restored player still plays");
    let (d, v) = request(o2.addr, "GET", &format!("/v4/sessions/{old}/players"), None).await;
    assert_eq!(d, 200);
    assert_eq!(v, json!([]));
    let _ = std::fs::remove_dir_all(dir);
}

/// Restores one resuming player in a new server (the old one saved it) and returns that server,
/// the session id and the restored engine.
async fn restored_player(
    path: &std::path::Path,
) -> (
    Env,
    rl_api::StateSaver,
    String,
    Arc<rl_api::fake::FakePlayer>,
) {
    let _ = std::fs::remove_file(path);
    let (o1, saver1) = state_env(path).await;
    let (ws, s, _) = playing_session(&o1, Some(120)).await;
    saver1.save();
    close(ws).await;
    let (o2, saver2) = state_env(path).await;
    let f = o2.factory.player(GUILD).unwrap();
    (o2, saver2, s, f)
}

fn voice_closed(code: u16) -> PlayerEvent {
    PlayerEvent::VoiceClosed {
        code,
        reason: "closed".to_owned(),
        by_remote: true,
    }
}

#[tokio::test]
async fn restored_player_without_a_voice_session_is_removed() {
    let dir = std::env::temp_dir().join(format!("rl-state-stale-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");

    // Discord ends the saved voice session and the bot sends nothing new: removed after the grace.
    let (o, saver, s, f) = restored_player(&path).await;
    f.event(voice_closed(4006));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!f.is_closed(), "removed before the grace ended");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(f.is_closed(), "the silent restored player is kept");
    let (d, v) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 200);
    assert_eq!(v, json!([]));
    // The session waits for its client as before; the player is not saved again.
    saver.save();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["players"], json!([]));

    // The bot sends new voice info in time: kept.
    let (o, _saver, s, f) = restored_player(&path).await;
    f.event(voice_closed(4006));
    let mut renewed = voice();
    renewed["sessionId"] = json!("ses2");
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"voice": renewed})),
    )
    .await;
    assert_eq!(d, 200);
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert!(!f.is_closed(), "a player with new voice info was removed");

    // A close the engine retries by itself (4015): kept.
    let (_o, _saver, _s, f) = restored_player(&path).await;
    f.event(voice_closed(4015));
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert!(
        !f.is_closed(),
        "a player reconnecting by itself was removed"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn restored_tracks_start_one_after_another() {
    let dir = std::env::temp_dir().join(format!("rl-state-stagger-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let _ = std::fs::remove_file(&path);
    let (o1, saver1) = state_env(&path).await;
    let (ws, s, a) = playing_session(&o1, Some(120)).await;
    let guilds = [GUILD, GUILD + 1, GUILD + 2];
    for g in &guilds[1..] {
        let (d, _) = request(
            o1.addr,
            "PATCH",
            &format!("/v4/sessions/{s}/players/{g}"),
            Some(json!({"track": {"encoded": a["encoded"]}, "voice": voice()})),
        )
        .await;
        assert_eq!(d, 200);
    }
    // A player without a track takes no turn.
    let (d, _) = request(
        o1.addr,
        "PATCH",
        &format!("/v4/sessions/{s}/players/{}", GUILD + 3),
        Some(json!({"voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    saver1.save();
    close(ws).await;

    let (o2, _saver2) = state_env(&path).await;
    let mut delays: Vec<String> = guilds
        .iter()
        .map(|g| {
            let c = o2.factory.player(*g).unwrap().commands();
            assert!(c.iter().any(|k| k.starts_with("play:")), "{c:?}");
            c.into_iter()
                .find(|k| k.starts_with("delay:"))
                .unwrap_or_else(|| "none".to_owned())
        })
        .collect();
    delays.sort();
    assert_eq!(delays, ["delay:400", "delay:800", "none"]);
    let idle = o2.factory.player(GUILD + 3).unwrap().commands();
    assert!(!idle.iter().any(|k| k.starts_with("delay:")), "{idle:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn live_player_is_not_removed_after_a_voice_close() {
    // Not restored: a 4006 is the bot's to handle, as in Lavalink.
    let o = env().await;
    let (_ws, _s, _) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    f.event(voice_closed(4006));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!f.is_closed());
}

#[tokio::test]
async fn sessions_without_resuming_are_not_saved() {
    let dir = std::env::temp_dir().join(format!("rl-state-plain-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let (o, saver) = state_env(&path).await;
    let (_ws, _s, _) = playing_session(&o, None).await;
    saver.save();
    assert!(!path.exists(), "nothing to restore, so no file");
    // An old or foreign file is ignored and removed.
    std::fs::write(
        &path,
        json!({"version": 1, "savedAt": 1, "sessions": []}).to_string(),
    )
    .unwrap();
    let (_o2, _) = state_env(&path).await;
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn local_files_load_and_play() {
    let base = std::env::temp_dir().join(format!("rl-local-api-{}", std::process::id()));
    let root = base.join("music");
    std::fs::create_dir_all(&root).unwrap();
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../rl-media/tests/data");
    let song = root.join("My Song.mp3");
    std::fs::copy(data.join("mp3-sine.mp3"), &song).unwrap();
    let outside = base.join("other.mp3");
    std::fs::copy(data.join("mp3-sine.mp3"), &outside).unwrap();

    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.local = Some(rl_youtube::download::Downloader::local(&root).unwrap());
    let s = Server::start(
        config,
        Arc::new(factory.clone()),
        Arc::new(FakeSource::new(catalog())),
    )
    .await
    .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());

    let (_, info) = request(addr, "GET", "/v4/info", None).await;
    assert!(
        info["sourceManagers"]
            .as_array()
            .unwrap()
            .contains(&json!("local"))
    );
    let path = song.to_string_lossy().replace('\\', "/");
    let enc = |p: &str| -> String {
        p.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    let (d, v) = request(
        addr,
        "GET",
        &format!("/v4/loadtracks?identifier={}", enc(&path)),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["loadType"], "track", "{v}");
    let t = &v["data"];
    assert_eq!(t["info"]["sourceName"], "local");
    assert_eq!(t["info"]["identifier"], path.as_str());
    assert_eq!(t["info"]["uri"], path.as_str());
    assert_eq!(t["info"]["title"], "My Song");
    assert_eq!(t["info"]["author"], "Unknown artist");
    assert!(t["info"]["length"].as_u64().unwrap().abs_diff(3056) < 100);
    // Its code decodes, and a player plays the path.
    let (d, back) = request(
        addr,
        "GET",
        &format!(
            "/v4/decodetrack?encodedTrack={}",
            t["encoded"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(back["info"], t["info"]);
    let mut ws = ws_open(addr, None).await;
    let sid = ready(&mut ws).await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (d, _) = request(
        addr,
        "PATCH",
        &player_path(&sid),
        Some(json!({"track": {"encoded": t["encoded"]}, "voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    let commands = factory.player(GUILD).unwrap().commands();
    assert!(commands.contains(&format!("play:{path}@0")), "{commands:?}");

    // Outside the folder: an error, not a track.
    let other = outside.to_string_lossy().replace('\\', "/");
    let (_, v) = request(
        addr,
        "GET",
        &format!("/v4/loadtracks?identifier={}", enc(&other)),
        None,
    )
    .await;
    assert_eq!(v["loadType"], "error", "{v}");
    let _ = std::fs::remove_dir_all(base);
}

/// A code a real Lavalink 4.2.2 gave out (Bandcamp; standard base64 with `/`).
const LAVALINK_CODE: &str = "QAAAqgMABlN3ZWRlbgAEQzQxOAAAAAAAA0nMACZodHRwczovL2M0MTguYmFuZGNhbXAuY29tL3RyYWNrL3N3ZWRlbgABACZodHRwczovL2M0MTguYmFuZGNhbXAuY29tL3RyYWNrL3N3ZWRlbgEAK2h0dHBzOi8vZjQuYmNiaXRzLmNvbS9pbWcvYTMzOTAyNTc5MjdfMS5wbmcAAAhiYW5kY2FtcAAAAAAAAAAA";

#[tokio::test]
async fn lavalink_codes_decode_and_play() {
    let o = env().await;
    let query: String = LAVALINK_CODE
        .chars()
        .map(|c| match c {
            '+' => "%2B".to_owned(),
            '/' => "%2F".to_owned(),
            '=' => "%3D".to_owned(),
            c => c.to_string(),
        })
        .collect();
    let (d, v) = request(
        o.addr,
        "GET",
        &format!("/v4/decodetrack?encodedTrack={query}"),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["encoded"], LAVALINK_CODE);
    assert_eq!(v["info"]["sourceName"], "bandcamp");
    assert_eq!(v["info"]["title"], "Sweden");
    assert_eq!(v["info"]["uri"], "https://c418.bandcamp.com/track/sweden");

    // decodetracks: ours and Lavalink's together, in order; one bad code fails all.
    let a = encoded_track(o.addr, A).await;
    let (d, v) = request(
        o.addr,
        "POST",
        "/v4/decodetracks",
        Some(json!([a["encoded"], LAVALINK_CODE])),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v[0]["info"], a["info"]);
    assert_eq!(v[1]["encoded"], LAVALINK_CODE);
    let (d, v) = request(
        o.addr,
        "POST",
        "/v4/decodetracks",
        Some(json!([LAVALINK_CODE, "RL1broken"])),
    )
    .await;
    assert_eq!(d, 400);
    assert!(v["message"].as_str().unwrap().starts_with("track 1:"));
    let (d, _) = request(o.addr, "POST", "/v4/decodetracks", Some(json!({"a": 1}))).await;
    assert_eq!(d, 400);
    let (d, _) = request(o.addr, "GET", "/v4/decodetracks", None).await;
    assert_eq!(d, 405);

    // A player plays it, and the bot gets its own code back.
    let mut ws = ws_open(o.addr, None).await;
    let s = ready(&mut ws).await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (d, v) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": LAVALINK_CODE}, "voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["track"]["encoded"], LAVALINK_CODE);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["sourceName"], "bandcamp");
}

#[tokio::test]
async fn player_update_and_stats_intervals() {
    let o = env_with_intervals(Duration::from_millis(100), Duration::from_millis(250)).await;
    let (mut ws, _s, _) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    f.set_position(1234);
    let start = std::time::Instant::now();
    for _ in 0..4 {
        let g = wait_for(&mut ws, |v| v["op"] == "playerUpdate").await;
        assert_eq!(g["guildId"], GUILD.to_string());
        assert_eq!(g["state"]["connected"], true);
        assert_eq!(g["state"]["position"], 1234);
        assert_eq!(g["state"]["ping"], 12);
        assert!(g["state"]["time"].as_u64().unwrap() > 1_700_000_000_000);
        // No full minute counted yet: no frameStats.
        assert!(g.get("frameStats").is_none());
    }
    assert!(start.elapsed() < Duration::from_secs(2));
    // frameStats: the playing player's per-minute count (Lavalink: average per player).
    f.set_frame_stats(Some(FrameStats {
        sent: 2996,
        nulled: 1,
        deficit: 3,
    }));
    let s = wait_for(&mut ws, |v| {
        v["op"] == "stats" && !v["frameStats"].is_null()
    })
    .await;
    assert_eq!(
        s["frameStats"],
        json!({"sent": 2996, "nulled": 1, "deficit": 3})
    );
    assert_eq!(s["playingPlayers"], 1);
    // The same count per player in its playerUpdate (not in Lavalink), so a bot can tell which
    // guild lost audio.
    let g = wait_for(&mut ws, |v| {
        v["op"] == "playerUpdate" && v.get("frameStats").is_some()
    })
    .await;
    assert_eq!(
        g["frameStats"],
        json!({"sent": 2996, "nulled": 1, "deficit": 3})
    );
    // Always null on REST.
    let (_, v) = request(o.addr, "GET", "/v4/stats", None).await;
    assert!(v["frameStats"].is_null());
}

#[tokio::test]
async fn ping_pong() {
    let o = env().await;
    let mut ws = ws_open(o.addr, None).await;
    ready(&mut ws).await;
    ws.send(Message::Ping(Bytes::from_static(b"pulse")))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Pong(p))) = ws.next().await {
                return p;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(&pong[..], b"pulse");
}

/// §9 restart: the WS closes with 1000 and comes back with the same Session-Id → resumed:true,
/// the player is alive; the event of a track that ended while disconnected arrives on reconnect;
/// 4006 → WebSocketClosedEvent; new voice → reconnects, the track is not interrupted.
#[tokio::test]
async fn resuming() {
    let o = env().await;
    let (ws, s, a) = playing_session(&o, Some(180)).await;
    let f = o.factory.player(GUILD).unwrap();
    close(ws).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!f.is_closed());
    // The session is alive on REST.
    let (d, v) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 200);
    assert_eq!(v[0]["track"]["info"]["identifier"], A);

    let mut ws = ws_open(o.addr, Some(&s)).await;
    let r = ready(&mut ws).await;
    assert_eq!(r["resumed"], true);
    assert_eq!(r["sessionId"], s);
    let (d, v) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 200);
    assert_eq!(v[0]["guildId"], GUILD.to_string());
    assert_eq!(v[0]["track"]["info"]["title"], "Never Gonna Give You Up");

    f.event(PlayerEvent::VoiceClosed {
        code: 4006,
        reason: "Session is no longer valid.".into(),
        by_remote: true,
    });
    let k = event(&mut ws, "WebSocketClosedEvent").await;
    assert_eq!(k["code"], 4006);
    assert_eq!(k["byRemote"], true);
    assert_eq!(k["reason"], "Session is no longer valid.");
    let mut fresh = voice();
    fresh["sessionId"] = json!("ses2");
    request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"voice": fresh})),
    )
    .await;
    let g = wait_for(&mut ws, |v| v["op"] == "playerUpdate").await;
    assert_eq!(g["state"]["connected"], true);
    assert!(f.commands().contains(&"voice_info:ses2".to_owned()));
    assert!(
        never_arrives(&mut ws, Duration::from_millis(200), |v| v["type"]
            == "TrackEndEvent")
        .await
    );

    // The event of a track that ended while disconnected is held and arrives on resume.
    close(ws).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.finish();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut ws = ws_open(o.addr, Some(&s)).await;
    assert_eq!(ready(&mut ws).await["resumed"], true);
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "finished");
    assert_eq!(end["track"]["encoded"], a["encoded"]);
}

#[tokio::test]
async fn unknown_session_id_new_session() {
    let o = env().await;
    let mut ws = ws_open(o.addr, Some("unknownsessionid")).await;
    let r = ready(&mut ws).await;
    assert_eq!(r["resumed"], false);
    assert_ne!(r["sessionId"], "unknownsessionid");
    // A second connection with the same id while connected cannot take it over either.
    let s = r["sessionId"].as_str().unwrap();
    let mut ws2 = ws_open(o.addr, Some(s)).await;
    let r2 = ready(&mut ws2).await;
    assert_eq!(r2["resumed"], false);
    assert_ne!(r2["sessionId"], r["sessionId"]);
}

#[tokio::test]
async fn players_close_when_resume_timeout_expires() {
    let o = env().await;
    let (ws, s, _) = playing_session(&o, Some(1)).await;
    let f = o.factory.player(GUILD).unwrap();
    close(ws).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!f.is_closed());
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(f.is_closed());
    let (d, _) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 404);
    let mut ws = ws_open(o.addr, Some(&s)).await;
    assert_eq!(ready(&mut ws).await["resumed"], false);
}

#[tokio::test]
async fn players_close_on_close_without_resuming() {
    let o = env().await;
    let (ws, s, _) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    close(ws).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(f.is_closed());
    let (d, _) = request(o.addr, "GET", &format!("/v4/sessions/{s}/players"), None).await;
    assert_eq!(d, 404);
}

/// §9 "Leave": DELETE → 204, WebSocketClosedEvent {1000, byRemote:false, reason:""} on the WS.
#[tokio::test]
async fn player_deletion() {
    let o = env().await;
    let (mut ws, s, a) = playing_session(&o, None).await;
    let f = o.factory.player(GUILD).unwrap();
    let (d, v) = request(o.addr, "DELETE", &player_path(&s), None).await;
    assert_eq!(d, 204);
    assert!(v.is_null());
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "cleanup");
    assert_eq!(end["track"]["encoded"], a["encoded"]);
    let k = event(&mut ws, "WebSocketClosedEvent").await;
    assert_eq!(k["code"], 1000);
    assert_eq!(k["byRemote"], false);
    assert_eq!(k["reason"], "");
    assert_eq!(k["guildId"], GUILD.to_string());
    assert!(f.is_closed());
    let (d, _) = request(o.addr, "GET", &player_path(&s), None).await;
    assert_eq!(d, 404);
    // A new PATCH for a deleted player creates a new player.
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"volume": 30})),
    )
    .await;
    assert_eq!(d, 200);
    assert!(p["track"].is_null());
    assert!(!o.factory.player(GUILD).unwrap().is_closed());
}

// ---------------------------------------------------------------------------------------------
// Spotify (M10): fake transport + `rl-sources/tests/data` samples.

mod sp {
    pub const TOKEN: &str = include_str!("../../rl-sources/tests/data/token.json");
    pub const TRACK: &str = include_str!("../../rl-sources/tests/data/track.json");
    pub const SEARCH: &str = include_str!("../../rl-sources/tests/data/search.json");
    pub const ALBUM: &str = include_str!("../../rl-sources/tests/data/album.json");
    pub const ALBUM2: &str = include_str!("../../rl-sources/tests/data/album_page2.json");
    pub const SEVERAL: &str = include_str!("../../rl-sources/tests/data/several_tracks.json");
    pub const PLAYLIST: &str = include_str!("../../rl-sources/tests/data/playlist.json");
    pub const PLAYLIST2: &str = include_str!("../../rl-sources/tests/data/playlist_page2.json");
    pub const ARTIST: &str = include_str!("../../rl-sources/tests/data/artist.json");
    pub const TOP_TRACKS: &str = include_str!("../../rl-sources/tests/data/artist_top_tracks.json");
    pub const TRACK_ID: &str = "4PTG3Z6ehGkBFwjybzWkR8";
    pub const ALBUM_ID: &str = "6eUW0wxWtzkFdaEFsTJto6";
    pub const PLAYLIST_ID: &str = "3cEYpjA9oz9GiPac4AsH4n";
    pub const ARTIST_ID: &str = "0gxyHStUsqpMadRV0Di1Qt";
    pub const EDITORIAL_ID: &str = "37i9dQZF1DXcBWIGoYBM5M";
}

async fn spotify_env() -> Env {
    spotify_env_with(Duration::from_secs(600)).await
}

async fn spotify_env_with(update: Duration) -> Env {
    use rl_sources::spotify::{API, TOKEN_URL};
    let t = Arc::new(rl_sources::fake::FakeTransport::new());
    t.add(TOKEN_URL, 200, sp::TOKEN);
    t.add(&format!("{API}/search?"), 200, sp::SEARCH);
    t.add(&format!("{API}/tracks/{}", sp::TRACK_ID), 200, sp::TRACK);
    t.add(&format!("{API}/albums/{}", sp::ALBUM_ID), 200, sp::ALBUM);
    t.add(
        &format!("{API}/albums/{}/tracks?offset=2", sp::ALBUM_ID),
        200,
        sp::ALBUM2,
    );
    t.add(&format!("{API}/tracks?ids="), 200, sp::SEVERAL);
    t.add(
        &format!("{API}/playlists/{}", sp::PLAYLIST_ID),
        200,
        sp::PLAYLIST,
    );
    t.add(
        &format!("{API}/playlists/{}/tracks?offset=4", sp::PLAYLIST_ID),
        200,
        sp::PLAYLIST2,
    );
    t.add(&format!("{API}/artists/{}", sp::ARTIST_ID), 200, sp::ARTIST);
    t.add(
        &format!("{API}/artists/{}/top-tracks", sp::ARTIST_ID),
        200,
        sp::TOP_TRACKS,
    );
    let s = rl_sources::Spotify::new(t, "client", "secret", "TR");
    setup_env(update, Duration::from_secs(600), Some(Arc::new(s))).await
}

async fn load_result(o: &Env, identifier: &str) -> Value {
    let path = format!("/v4/loadtracks?trace=true&identifier={identifier}");
    let (d, v) = request(o.addr, "GET", &path, None).await;
    assert_eq!(d, 200);
    v
}

#[tokio::test]
async fn lavasearch_sorts_an_album_link_into_albums() {
    let o = spotify_env().await;
    let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
    let names: Vec<&str> = info["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(names.contains(&"lavasrc-plugin"), "{names:?}");
    let (d, v) = request(
        o.addr,
        "GET",
        &format!(
            "/v4/loadsearch?query=https%3A%2F%2Fopen.spotify.com%2Falbum%2F{}",
            sp::ALBUM_ID
        ),
        None,
    )
    .await;
    assert_eq!(d, 200, "{v}");
    assert_eq!(v["tracks"], json!([]));
    assert_eq!(v["albums"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["albums"][0]["info"]["name"], "Whenever You Need Somebody");
    assert_eq!(v["albums"][0]["pluginInfo"]["type"], "album");
    assert!(!v["albums"][0]["tracks"].as_array().unwrap().is_empty());
    assert_eq!(v["playlists"], json!([]));
}

#[tokio::test]
async fn spotify_loadtracks() {
    let o = spotify_env().await;
    let (_, v) = request(o.addr, "GET", "/v4/info", None).await;
    assert_eq!(v["sourceManagers"], json!(["youtube", "spotify"]));

    // spsearch → search (LavaSrc fields).
    let v = load_result(&o, "spsearch%3Atarkan%20%C5%9F%C4%B1mar%C4%B1k").await;
    assert_eq!(v["loadType"], "search");
    let d = v["data"].as_array().unwrap();
    assert_eq!(d.len(), 2);
    let i = &d[0]["info"];
    assert_eq!(i["sourceName"], "spotify");
    assert_eq!(i["identifier"], "1lCRw5FEZ1gPDNPzy1K4zW");
    assert_eq!(i["title"], "Şımarık");
    assert_eq!(i["author"], "Tarkan");
    assert_eq!(i["length"], 228_000);
    assert_eq!(i["isrc"], "TRA019700001");
    assert_eq!(i["artworkUrl"], "https://i.scdn.co/image/olurum640");
    assert_eq!(
        i["uri"],
        "https://open.spotify.com/track/1lCRw5FEZ1gPDNPzy1K4zW"
    );
    assert_eq!(i["isSeekable"], true);
    assert_eq!(i["isStream"], false);
    assert_eq!(d[1]["info"]["author"], "Tarkan, Sezen Aksu");
    assert!(d[1]["info"]["isrc"].is_null());
    assert_eq!(load_result(&o, "spsearch%3A%20").await["loadType"], "empty");

    // Track URL (language prefix + ?si=) → track; decoding the code gives the same info.
    let v = load_result(
        &o,
        &format!(
            "https%3A%2F%2Fopen.spotify.com%2Fintl-tr%2Ftrack%2F{}%3Fsi%3Dabc123",
            sp::TRACK_ID
        ),
    )
    .await;
    assert_eq!(v["loadType"], "track", "{v}");
    assert_eq!(v["data"]["info"]["identifier"], sp::TRACK_ID);
    assert_eq!(v["data"]["info"]["author"], "Rick Astley, Konuk");
    let code = v["data"]["encoded"].as_str().unwrap().to_owned();
    let (d, c) = request(
        o.addr,
        "GET",
        &format!("/v4/decodetrack?encodedTrack={code}"),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(c["info"], v["data"]["info"]);

    // Album → playlist + pluginInfo.
    let v = load_result(
        &o,
        &format!("https%3A%2F%2Fopen.spotify.com%2Falbum%2F{}", sp::ALBUM_ID),
    )
    .await;
    assert_eq!(v["loadType"], "playlist");
    assert_eq!(v["data"]["info"]["name"], "Whenever You Need Somebody");
    assert_eq!(v["data"]["info"]["selectedTrack"], -1);
    assert_eq!(
        v["data"]["pluginInfo"],
        json!({
            "type": "album",
            "url": format!("https://open.spotify.com/album/{}", sp::ALBUM_ID),
            "artworkUrl": "https://i.scdn.co/image/album640",
            "author": "Rick Astley",
            "totalTracks": 3,
        })
    );
    let t = v["data"]["tracks"].as_array().unwrap();
    assert_eq!(t.len(), 3);
    assert_eq!(t[0]["info"]["isrc"], "GBARL9300135");

    // Playlist.
    let v = load_result(
        &o,
        &format!(
            "https%3A%2F%2Fopen.spotify.com%2Fplaylist%2F{}%3Fsi%3Dx",
            sp::PLAYLIST_ID
        ),
    )
    .await;
    assert_eq!(v["loadType"], "playlist");
    assert_eq!(v["data"]["info"]["name"], "Yol Şarkıları");
    assert_eq!(v["data"]["pluginInfo"]["type"], "playlist");
    assert_eq!(v["data"]["pluginInfo"]["author"], "Mustafa");
    assert_eq!(v["data"]["pluginInfo"]["totalTracks"], 5);
    assert_eq!(v["data"]["tracks"].as_array().unwrap().len(), 2);

    // Artist → top tracks.
    let v = load_result(
        &o,
        &format!(
            "https%3A%2F%2Fopen.spotify.com%2Fartist%2F{}",
            sp::ARTIST_ID
        ),
    )
    .await;
    assert_eq!(v["loadType"], "playlist");
    assert_eq!(v["data"]["info"]["name"], "Rick Astley's Top Tracks");
    assert_eq!(v["data"]["pluginInfo"]["type"], "artist");

    // Editorial playlist (Spotify 404) → error, the bot looks for "generated playlists".
    let v = load_result(
        &o,
        &format!(
            "https%3A%2F%2Fopen.spotify.com%2Fplaylist%2F{}",
            sp::EDITORIAL_ID
        ),
    )
    .await;
    assert_eq!(v["loadType"], "error");
    assert!(
        v["data"]["message"]
            .as_str()
            .unwrap()
            .contains("generated playlists")
    );
    assert_eq!(v["data"]["severity"], "common");
    // Missing track → empty; episode (unsupported) → empty.
    assert_eq!(
        load_result(&o, "https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fnosuch").await["loadType"],
        "empty"
    );
    assert_eq!(
        load_result(&o, "https%3A%2F%2Fopen.spotify.com%2Fepisode%2Fabc").await["loadType"],
        "empty"
    );
    // The YouTube path is unaffected.
    assert_eq!(
        load_result(&o, "ytsearch%3Agonna").await["loadType"],
        "search"
    );
}

/// Play a Spotify track: the engine gets a `Spotify` source, events carry the Spotify info;
/// if matching fails, the usual TrackException + TrackEnd(loadFailed).
#[tokio::test]
async fn spotify_track_plays_and_load_failed_if_unmatched() {
    let o = spotify_env().await;
    let mut ws = ws_open(o.addr, None).await;
    let s = ready(&mut ws).await["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let v = load_result(
        &o,
        &format!("https%3A%2F%2Fopen.spotify.com%2Ftrack%2F{}", sp::TRACK_ID),
    )
    .await;
    let code = v["data"]["encoded"].clone();
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": code, "userData": {"requester": {"id": "7"}}}, "voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(p["track"]["info"]["sourceName"], "spotify");
    assert_eq!(p["track"]["info"]["identifier"], sp::TRACK_ID);
    let start = event(&mut ws, "TrackStartEvent").await;
    assert_eq!(start["track"]["info"]["sourceName"], "spotify");
    assert_eq!(start["track"]["info"]["isrc"], "GBARL9300135");
    assert_eq!(start["track"]["userData"]["requester"]["id"], "7");
    let f = o.factory.player(GUILD).unwrap();
    assert!(
        f.commands()
            .contains(&format!("play:spotify:{}@0", sp::TRACK_ID)),
        "{:?}",
        f.commands()
    );

    // The engine could not match (in the real engine a failed resolve → TrackException + LoadFailed).
    f.fail("could not match Spotify track to YouTube: not found");
    let h = event(&mut ws, "TrackExceptionEvent").await;
    assert!(
        h["exception"]["message"]
            .as_str()
            .unwrap()
            .contains("could not match")
    );
    assert_eq!(h["track"]["info"]["sourceName"], "spotify");
    let end = event(&mut ws, "TrackEndEvent").await;
    assert_eq!(end["reason"], "loadFailed");
    assert_eq!(end["track"]["info"]["identifier"], sp::TRACK_ID);

    // A Spotify URL given directly with `track.identifier` is played too.
    let (d, p) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"identifier": format!("https://open.spotify.com/track/{}", sp::TRACK_ID)}})),
    )
    .await;
    assert_eq!(d, 200, "{p}");
    assert_eq!(p["track"]["info"]["sourceName"], "spotify");
}

mod soundcloud {
    //! SoundCloud through the API: `sourceManagers`, `loadtracks` (search, track, set, an
    //! unplayable track) and playing a loaded track (the engine gets its permalink).
    use super::*;
    use rl_sources::fake::FakeTransport;
    use rl_sources::soundcloud::API;

    const ID: &str = "abcdefghijABCDEFGHIJ0123456789xy";

    fn track(id: u64, policy: &str) -> Value {
        let (preset, mime) = if policy == "SNIP" {
            ("mp3_1_0", "audio/mpeg")
        } else {
            ("aac_160k", "audio/mp4; codecs=\"mp4a.40.2\"")
        };
        json!({
            "kind": "track", "id": id, "title": format!("Song {id}"), "duration": 200_000,
            "permalink_url": format!("https://soundcloud.com/artist/song-{id}"),
            "artwork_url": null, "user": {"username": "Artist", "avatar_url": null},
            "policy": policy, "streamable": true,
            "media": {"transcodings": [{
                "url": format!("{API}/media/soundcloud:tracks:{id}/x/stream/hls"),
                "preset": preset, "snipped": policy == "SNIP",
                "format": {"protocol": "hls", "mime_type": mime},
            }]},
        })
    }

    async fn sc_env() -> Env {
        let t = Arc::new(FakeTransport::new());
        t.add(
            "https://soundcloud.com/",
            200,
            "<script src=\"https://a-v2.sndcdn.com/assets/1-a.js\"></script>",
        );
        t.add(
            "https://a-v2.sndcdn.com/assets/1-a.js",
            200,
            &format!("{{client_id:\"{ID}\"}}"),
        );
        t.add(
            &format!("{API}/search/tracks"),
            200,
            &json!({"collection": [track(1, "ALLOW"), track(2, "SNIP"), track(3, "ALLOW")]})
                .to_string(),
        );
        let resolve =
            |path: &str| format!("{API}/resolve?url=https%3A%2F%2Fsoundcloud.com%2F{path}&");
        t.add(
            &resolve("artist%2Fsong-1"),
            200,
            &track(1, "ALLOW").to_string(),
        );
        t.add(
            &resolve("artist%2Fsong-2"),
            200,
            &track(2, "SNIP").to_string(),
        );
        t.add(
            &resolve("artist%2Fsets%2Fs"),
            200,
            &json!({"kind": "playlist", "title": "Set", "track_count": 3,
                    "permalink_url": "https://soundcloud.com/artist/sets/s",
                    "user": {"username": "Artist"},
                    "tracks": [track(3, "ALLOW"), {"id": 1, "kind": "track"}, track(2, "SNIP")]})
            .to_string(),
        );
        t.add(
            &format!("{API}/tracks?ids="),
            200,
            &Value::from(vec![track(1, "ALLOW")]).to_string(),
        );
        let factory = FakeFactory::new();
        let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
        config.update_interval = Duration::from_secs(600);
        config.stats_interval = Duration::from_secs(600);
        config.soundcloud = Some(Arc::new(rl_sources::SoundCloud::new(t, None)));
        let source = Arc::new(FakeSource::new(catalog()));
        let s = Server::start(config, Arc::new(factory.clone()), source.clone())
            .await
            .unwrap();
        let addr = s.addr();
        tokio::spawn(s.run());
        Env {
            addr,
            factory,
            source,
        }
    }

    #[tokio::test]
    async fn loadtracks_and_play() {
        let o = sc_env().await;
        let (_, v) = request(o.addr, "GET", "/v4/info", None).await;
        assert_eq!(v["sourceManagers"], json!(["youtube", "soundcloud"]));

        let v = load_result(&o, "scsearch%3Alofi%20beats").await;
        assert_eq!(v["loadType"], "search");
        let d = v["data"].as_array().unwrap();
        assert_eq!(d.len(), 2, "the Go+ preview is left out");
        let i = &d[0]["info"];
        assert_eq!(i["sourceName"], "soundcloud");
        assert_eq!(i["identifier"], "1");
        assert_eq!(i["uri"], "https://soundcloud.com/artist/song-1");
        assert_eq!(i["length"], 200_000);
        assert_eq!(i["isSeekable"], true);

        let v = load_result(
            &o,
            "https%3A%2F%2Fsoundcloud.com%2Fartist%2Fsong-1%3Fsi%3Dx",
        )
        .await;
        assert_eq!(v["loadType"], "track", "{v}");
        let code = v["data"]["encoded"].clone();
        let (d, c) = request(
            o.addr,
            "GET",
            &format!("/v4/decodetrack?encodedTrack={}", code.as_str().unwrap()),
            None,
        )
        .await;
        assert_eq!(d, 200);
        assert_eq!(c["info"], v["data"]["info"]);

        let v = load_result(&o, "https%3A%2F%2Fsoundcloud.com%2Fartist%2Fsets%2Fs").await;
        assert_eq!(v["loadType"], "playlist");
        assert_eq!(v["data"]["info"]["name"], "Set");
        let ids: Vec<&str> = v["data"]["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["info"]["identifier"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["3", "1"],
            "set order kept, the stub fetched, Go+ left out"
        );

        let v = load_result(&o, "https%3A%2F%2Fsoundcloud.com%2Fartist%2Fsong-2").await;
        assert_eq!(v["loadType"], "error");
        assert!(v["data"]["message"].as_str().unwrap().contains("Go+"));

        // Playing: the engine gets the permalink.
        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let (d, p) = request(
            o.addr,
            "PATCH",
            &player_path(&s),
            Some(json!({"track": {"encoded": code}, "voice": voice()})),
        )
        .await;
        assert_eq!(d, 200, "{p}");
        assert_eq!(p["track"]["info"]["sourceName"], "soundcloud");
        let start = event(&mut ws, "TrackStartEvent").await;
        assert_eq!(
            start["track"]["info"]["uri"],
            "https://soundcloud.com/artist/song-1"
        );
        let f = o.factory.player(GUILD).unwrap();
        assert!(
            f.commands()
                .contains(&"play:https://soundcloud.com/artist/song-1@0".to_owned()),
            "{:?}",
            f.commands()
        );
    }
}

mod bandcamp {
    //! Bandcamp through the API: `sourceManagers`, a track, an album and playing a loaded track.
    use super::*;
    use rl_sources::fake::FakeTransport;

    fn page(trackinfo: Value) -> String {
        let t = json!({"artist": "Bad Brains", "current": {"title": "Are You Ready"}, "trackinfo": trackinfo});
        let escaped = t.to_string().replace('&', "&amp;").replace('"', "&quot;");
        format!("<div data-tralbum=\"{escaped}\"></div>")
    }

    fn entry(id: u64, slug: &str, streamable: bool) -> Value {
        json!({"track_id": id, "title": format!("Song {id}"), "duration": 100.0,
               "title_link": format!("/track/{slug}"),
               "file": if streamable { json!({"mp3-128": "https://t4.bcbits.com/stream/x"}) } else { Value::Null }})
    }

    #[tokio::test]
    async fn loadtracks_and_play() {
        let t = Arc::new(FakeTransport::new());
        t.add(
            "https://badbrains.bandcamp.com/album/ready",
            200,
            &page(json!([
                entry(1, "one", true),
                entry(2, "two", false),
                entry(3, "three", true)
            ])),
        );
        t.add(
            "https://badbrains.bandcamp.com/track/three",
            200,
            &page(json!([entry(3, "three", true)])),
        );
        let factory = FakeFactory::new();
        let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
        config.update_interval = Duration::from_secs(600);
        config.stats_interval = Duration::from_secs(600);
        config.bandcamp = Some(Arc::new(rl_sources::Bandcamp::new(t)));
        let source = Arc::new(FakeSource::new(catalog()));
        let s = Server::start(config, Arc::new(factory.clone()), source.clone())
            .await
            .unwrap();
        let o = Env {
            addr: s.addr(),
            factory,
            source,
        };
        tokio::spawn(s.run());

        let (_, v) = request(o.addr, "GET", "/v4/info", None).await;
        assert_eq!(v["sourceManagers"], json!(["youtube", "bandcamp"]));
        let v = load_result(&o, "https%3A%2F%2Fbadbrains.bandcamp.com%2Falbum%2Fready").await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        let ids: Vec<&str> = v["data"]["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["info"]["identifier"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["1", "3"]);
        assert_eq!(load_result(&o, "bcsearch%3Ax").await["loadType"], "empty");
        let v = load_result(&o, "https%3A%2F%2Fbadbrains.bandcamp.com%2Ftrack%2Fthree").await;
        assert_eq!(v["loadType"], "track");
        assert_eq!(v["data"]["info"]["sourceName"], "bandcamp");
        assert_eq!(
            v["data"]["info"]["uri"],
            "https://badbrains.bandcamp.com/track/three"
        );

        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let (d, p) = request(
            o.addr,
            "PATCH",
            &player_path(&s),
            Some(json!({"track": {"encoded": v["data"]["encoded"]}, "voice": voice()})),
        )
        .await;
        assert_eq!(d, 200, "{p}");
        event(&mut ws, "TrackStartEvent").await;
        let f = o.factory.player(GUILD).unwrap();
        assert!(
            f.commands()
                .contains(&"play:https://badbrains.bandcamp.com/track/three@0".to_owned()),
            "{:?}",
            f.commands()
        );
    }
}

/// Preparing the track after the current one in a loaded playlist (`upnext`).
mod upnext {
    use super::*;

    const FAST: Duration = Duration::from_millis(100);

    async fn wait_prefetched(source: &FakeSource, want: &[&str]) {
        for _ in 0..50 {
            if *source.prefetched.lock().unwrap() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "prefetched {:?}, want {want:?}",
            source.prefetched.lock().unwrap()
        );
    }

    fn prefetched(o: &Env) -> Vec<String> {
        o.source.prefetched.lock().unwrap().clone()
    }

    /// Opens a session; returns it and a function that plays an encoded track.
    async fn session(o: &Env) -> (Ws, String) {
        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        (ws, s)
    }

    async fn play(o: &Env, ws: &mut Ws, s: &str, encoded: &Value) {
        let body = json!({"track": {"encoded": encoded}, "voice": voice()});
        assert_eq!(
            request(o.addr, "PATCH", &player_path(s), Some(body))
                .await
                .0,
            200
        );
        event(ws, "TrackStartEvent").await;
    }

    #[tokio::test]
    async fn next_track_of_a_playlist_is_prepared_once_the_track_plays() {
        let o = env_with_intervals(FAST, Duration::from_secs(600)).await;
        // A playlist of A, B, C (the fake catalog, 3 minutes each).
        let v = load_result(
            &o,
            "https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLrAXtmErZgOeiKm4sgNOknGvNjby9efdf",
        )
        .await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        let tracks = v["data"]["tracks"].as_array().unwrap().clone();
        assert_eq!(tracks[1]["info"]["identifier"], B);

        let (mut ws, s) = session(&o).await;
        play(&o, &mut ws, &s, &tracks[0]["encoded"]).await;
        let f = o.factory.player(GUILD).unwrap();
        o.source.prefetched.lock().unwrap().clear();
        o.source.prepared.lock().unwrap().clear();

        // Just started: nothing yet (a track skipped at once costs no lookup).
        f.set_position(1_000);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(prefetched(&o).is_empty());

        // Played 2 s: B is prepared, so a skip finds it ready.
        f.set_position(2_000);
        wait_prefetched(&o.source, &[B]).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(prefetched(&o), [B]);
        // For later: the first seconds of its audio too.
        assert_eq!(*o.source.prepared.lock().unwrap(), [B]);

        // 20 s left: asked once more (the real cache keeps a still fresh entry, and replaces
        // one that would expire before B plays).
        f.set_position(160_000);
        wait_prefetched(&o.source, &[B, B]).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(prefetched(&o), [B, B]);

        // The last track of the list has no successor.
        play(&o, &mut ws, &s, &tracks[2]["encoded"]).await;
        f.set_position(170_000);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(prefetched(&o), [B, B]);

        // Paused near the end: prepared only once it plays again.
        play(&o, &mut ws, &s, &tracks[1]["encoded"]).await;
        let path = player_path(&s);
        assert_eq!(
            request(o.addr, "PATCH", &path, Some(json!({"paused": true})))
                .await
                .0,
            200
        );
        f.set_position(170_000);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(prefetched(&o), [B, B]);
        assert_eq!(
            request(o.addr, "PATCH", &path, Some(json!({"paused": false})))
                .await
                .0,
            200
        );
        // Near the end at once: prepared once, not twice.
        wait_prefetched(&o.source, &[B, B, C]).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(prefetched(&o), [B, B, C]);
        close(ws).await;
    }

    #[tokio::test]
    async fn with_nightcore_the_next_track_is_prepared_by_the_source_time_left() {
        let o = env_with_intervals(FAST, Duration::from_secs(600)).await;
        let v = load_result(
            &o,
            "https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLrAXtmErZgOeiKm4sgNOknGvNjby9efdf",
        )
        .await;
        let tracks = v["data"]["tracks"].as_array().unwrap().clone();
        let (mut ws, s) = session(&o).await;
        play(&o, &mut ws, &s, &tracks[0]["encoded"]).await;
        let f = o.factory.player(GUILD).unwrap();
        o.source.prefetched.lock().unwrap().clear();
        f.set_position(2_000);
        wait_prefetched(&o.source, &[B]).await;
        // At 1.25× the position counts the audio given out: 140 s of a 3 minute track is 175 s
        // of its source, 5 s left. Prepared again although the position is 40 s from the end.
        f.set_position(140_000);
        f.set_source_position(175_000);
        wait_prefetched(&o.source, &[B, B]).await;
        close(ws).await;
    }

    #[tokio::test]
    async fn a_playlist_loaded_after_the_start_is_prepared_near_the_end() {
        let o = env_with_intervals(FAST, Duration::from_secs(600)).await;
        // A alone first: no successor known when it has played 2 s.
        let v = load_result(
            &o,
            &format!("https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{A}"),
        )
        .await;
        assert_eq!(v["loadType"], "track", "{v}");
        let (mut ws, s) = session(&o).await;
        play(&o, &mut ws, &s, &v["data"]["encoded"]).await;
        let f = o.factory.player(GUILD).unwrap();
        f.set_position(2_000);
        tokio::time::sleep(Duration::from_millis(400)).await;
        o.source.prefetched.lock().unwrap().clear();
        // Then a playlist with A, B, C (a bot's autoplay, say): B is prepared near A's end.
        let list =
            "https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLrAXtmErZgOeiKm4sgNOknGvNjby9efdf";
        assert_eq!(load_result(&o, list).await["loadType"], "playlist");
        wait_prefetched(&o.source, &[A]).await;
        f.set_position(160_000);
        wait_prefetched(&o.source, &[A, B]).await;
        close(ws).await;
    }

    #[tokio::test]
    async fn the_track_a_playlist_opens_at_is_prepared_on_load() {
        let o = env_with_intervals(FAST, Duration::from_secs(600)).await;
        let list =
            "https%3A%2F%2Fwww.youtube.com%2Fplaylist%3Flist%3DPLrAXtmErZgOeiKm4sgNOknGvNjby9efdf";
        assert_eq!(load_result(&o, list).await["loadType"], "playlist");
        wait_prefetched(&o.source, &[A]).await;
        // Opened at a video (`v=`): that one.
        o.source.prefetched.lock().unwrap().clear();
        let at_b = format!(
            "https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{B}%26list%3DPLrAXtmErZgOeiKm4sgNOknGvNjby9efdf"
        );
        let v = load_result(&o, &at_b).await;
        assert_eq!(v["data"]["info"]["selectedTrack"], 1, "{v}");
        wait_prefetched(&o.source, &[B]).await;
        // About to play: only its url, not the first seconds of audio.
        assert!(o.source.prepared.lock().unwrap().is_empty());
        // The same playlist again, answered from the load cache: not prepared again.
        o.source.prefetched.lock().unwrap().clear();
        assert_eq!(load_result(&o, list).await["loadType"], "playlist");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(prefetched(&o).is_empty());
    }

    #[tokio::test]
    async fn searches_are_not_remembered() {
        let o = env_with_intervals(FAST, Duration::from_secs(600)).await;
        // "Gonna" finds A and C: a search, not a queue order.
        let v = load_result(&o, "ytsearch%3AGonna").await;
        assert_eq!(v["loadType"], "search", "{v}");
        let (mut ws, s) = session(&o).await;
        play(&o, &mut ws, &s, &v["data"][0]["encoded"]).await;
        o.source.prefetched.lock().unwrap().clear();
        o.factory.player(GUILD).unwrap().set_position(170_000);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(prefetched(&o).is_empty());
        close(ws).await;
    }

    #[tokio::test]
    async fn spotify_playlist_successor_is_matched_ahead() {
        let o = spotify_env_with(FAST).await;
        let v = load_result(
            &o,
            &format!(
                "https%3A%2F%2Fopen.spotify.com%2Fplaylist%2F{}",
                sp::PLAYLIST_ID
            ),
        )
        .await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        let tracks = v["data"]["tracks"].as_array().unwrap().clone();
        let next = tracks[1]["info"]["identifier"].as_str().unwrap().to_owned();
        let length = tracks[0]["info"]["length"].as_u64().unwrap();
        let (mut ws, s) = session(&o).await;
        play(&o, &mut ws, &s, &tracks[0]["encoded"]).await;
        o.source.prefetched.lock().unwrap().clear();
        o.factory
            .player(GUILD)
            .unwrap()
            .set_position(length - 10_000);
        wait_prefetched(&o.source, &[&format!("spotify:{next}")]).await;
        close(ws).await;
    }
}

/// The short-lived load cache: a repeated identifier is answered without asking the source again.
mod load_cache {
    use super::*;

    async fn metric(o: &Env, name: &str) -> u64 {
        let (d, text) = request_with_password(o.addr, "GET", "/metrics", None, PASSWORD).await;
        assert_eq!(d, 200);
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} missing"))
            .parse()
            .unwrap()
    }

    #[tokio::test]
    async fn repeated_loads_come_from_the_cache() {
        let o = env().await;
        let link = format!("https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{A}");
        let first = load_result(&o, &link).await;
        let second = load_result(&o, &link).await;
        assert_eq!(first, second);
        // The single-track prefetch ran once, for the real load.
        assert_eq!(*o.source.prefetched.lock().unwrap(), [A]);
        assert_eq!(metric(&o, "rezaletlink_load_cache_hits_total").await, 1);
        // Both are still counted as loads.
        let (_, m) = request_with_password(o.addr, "GET", "/metrics", None, PASSWORD).await;
        assert!(
            m.contains("rezaletlink_track_loads_total{result=\"track\"} 2"),
            "{m}"
        );

        // A failed search is not kept: asked again.
        load_result(&o, "ytsearch%3Aerror").await;
        load_result(&o, "ytsearch%3Aerror").await;
        assert_eq!(metric(&o, "rezaletlink_load_cache_hits_total").await, 1);
    }
}

/// The HTTP source is off by default: a plain link loads as empty and `http` is not listed.
#[tokio::test]
async fn http_source_off_by_default() {
    let o = env().await;
    let v = load_result(&o, "https%3A%2F%2Fradio.example%2Flive.mp3").await;
    assert_eq!(v["loadType"], "empty", "{v}");
    let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
    assert!(
        !info["sourceManagers"]
            .as_array()
            .unwrap()
            .contains(&json!("http"))
    );
    // A YouTube link is still YouTube.
    let v = load_result(
        &o,
        &format!("https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{A}"),
    )
    .await;
    assert_eq!(v["loadType"], "track");
}

/// Deezer: metadata from the public API (fake), played as a YouTube match.
mod deezer {
    use super::*;
    use rl_sources::deezer::API;
    use rl_sources::fake::FakeTransport;

    fn track(id: u64, isrc: Option<&str>) -> Value {
        json!({"id": id, "type": "track", "title": format!("Song {id}"), "duration": 180,
               "isrc": isrc, "artist": {"name": "Artist"},
               "album": {"cover_xl": "https://cdn-images.dzcdn.net/x.jpg"}})
    }

    async fn dz_env() -> Env {
        dz_env_with(Duration::from_secs(600)).await
    }

    async fn dz_env_with(update: Duration) -> Env {
        let t = Arc::new(FakeTransport::new());
        t.add(
            &format!("{API}/search?q=song"),
            200,
            &json!({"data": [track(1, Some("GBARL9300135")), track(2, None)]}).to_string(),
        );
        t.add(
            &format!("{API}/track/1"),
            200,
            &track(1, Some("GBARL9300135")).to_string(),
        );
        t.add(
            &format!("{API}/track/7"),
            200,
            &track(7, Some("TR1290601394")).to_string(),
        );
        t.add(
            &format!("{API}/album/5"),
            200,
            &json!({"id": 5, "title": "Album", "link": "https://www.deezer.com/album/5",
                    "cover_xl": "https://cdn/a.jpg", "artist": {"name": "Artist"}, "nb_tracks": 2,
                    "tracks": {"data": []}})
            .to_string(),
        );
        // The tracks page; here without ISRCs (as in an older track code) to see them read.
        t.add(
            &format!("{API}/album/5/tracks?index=0&"),
            200,
            &json!({"total": 2, "data": [
                {"id": 7, "type": "track", "title": "Song 7", "duration": 180, "artist": {"name": "Artist"}},
                {"id": 8, "type": "track", "title": "Song 8", "duration": 180, "artist": {"name": "Artist"}}
            ]})
            .to_string(),
        );
        t.add(
            &format!("{API}/track/8"),
            200,
            &track(8, Some("ISRC8")).to_string(),
        );
        let factory = FakeFactory::new();
        let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
        config.update_interval = update;
        config.stats_interval = Duration::from_secs(600);
        config.deezer = Some(Arc::new(rl_sources::Deezer::new(t)));
        let source = Arc::new(FakeSource::new(catalog()));
        let s = Server::start(config, Arc::new(factory.clone()), source.clone())
            .await
            .unwrap();
        let addr = s.addr();
        tokio::spawn(s.run());
        Env {
            addr,
            factory,
            source,
        }
    }

    #[tokio::test]
    async fn deezer_loads_and_plays() {
        let o = dz_env().await;
        let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
        assert!(
            info["sourceManagers"]
                .as_array()
                .unwrap()
                .contains(&json!("deezer"))
        );

        let v = load_result(&o, "dzsearch%3Asong").await;
        assert_eq!(v["loadType"], "search", "{v}");
        assert_eq!(v["data"][0]["info"]["sourceName"], "deezer");
        assert_eq!(v["data"][0]["info"]["isrc"], "GBARL9300135");
        assert_eq!(
            v["data"][0]["info"]["uri"],
            "https://www.deezer.com/track/1"
        );

        let v = load_result(&o, "https%3A%2F%2Fwww.deezer.com%2Ftr%2Ftrack%2F1").await;
        assert_eq!(v["loadType"], "track", "{v}");
        assert_eq!(v["data"]["info"]["length"], 180_000);
        // A single track is matched ahead under its own key.
        assert!(
            o.source
                .prefetched
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "spotify:deezer:1")
        );

        let v = load_result(&o, "https%3A%2F%2Fwww.deezer.com%2Falbum%2F5").await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        assert_eq!(v["data"]["pluginInfo"]["type"], "album");
        assert_eq!(v["data"]["tracks"].as_array().unwrap().len(), 2);
        // Album tracks come without an ISRC.
        assert!(v["data"]["tracks"][0]["info"]["isrc"].is_null());

        // Playing one hands the engine a Deezer source.
        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let body =
            json!({"track": {"encoded": v["data"]["tracks"][0]["encoded"]}, "voice": voice()});
        assert_eq!(
            request(o.addr, "PATCH", &player_path(&s), Some(body))
                .await
                .0,
            200
        );
        event(&mut ws, "TrackStartEvent").await;
        let f = o.factory.player(GUILD).unwrap();
        assert!(
            f.commands().iter().any(|c| c == "play:deezer:7@0"),
            "{:?}",
            f.commands()
        );
        close(ws).await;

        // Off: the same identifiers load as empty.
        let off = env().await;
        let v = load_result(&off, "dzsearch%3Asong").await;
        assert_eq!(v["loadType"], "empty");
    }

    /// Preparing the next track of an album: a track without an ISRC gets it from Deezer
    /// first, so the match cached ahead of time is the ISRC one, not a title-only one.
    #[tokio::test]
    async fn next_track_gets_its_isrc_before_it_is_prepared() {
        let o = dz_env_with(Duration::from_millis(100)).await;
        let v = load_result(&o, "https%3A%2F%2Fwww.deezer.com%2Falbum%2F5").await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let body =
            json!({"track": {"encoded": v["data"]["tracks"][0]["encoded"]}, "voice": voice()});
        assert_eq!(
            request(o.addr, "PATCH", &player_path(&s), Some(body))
                .await
                .0,
            200
        );
        event(&mut ws, "TrackStartEvent").await;
        o.factory.player(GUILD).unwrap().set_position(170_000);
        let mut found = None;
        for _ in 0..50 {
            found = o
                .source
                .prefetched_queries
                .lock()
                .unwrap()
                .iter()
                .find(|q| q.id == "deezer:8")
                .cloned();
            if found.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let q = found.expect("track 8 was not prepared");
        assert_eq!(q.isrc.as_deref(), Some("ISRC8"));
        close(ws).await;
    }
}

/// LavaLyrics-compatible lyrics: the endpoints, the plugin names in `/v4/info`, and the events
/// of a subscribed player (found, then lines as the position passes them; a jump marks the
/// lines in between as skipped).
#[tokio::test]
async fn lyrics_endpoints_and_events() {
    let lrc = json!({"plainLyrics": "one\ntwo\nthree", "instrumental": false,
        "syncedLyrics": "[00:10.00]one\n[00:20.00]two\n[00:30.00]three"});
    let transport = Arc::new(rl_sources::fake::FakeTransport::new());
    transport.add("https://lrclib.net/api/get", 200, &lrc.to_string());
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.lyrics = Some(Arc::new(rl_sources::LyricsClient::new(transport.clone())));
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let o = Env {
        addr: s.addr(),
        factory,
        source,
    };
    tokio::spawn(s.run());

    let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
    let names: Vec<&str> = info["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"lavalyrics-plugin"), "{names:?}");

    let (mut ws, s, a) = playing_session(&o, None).await;
    let enc = a["encoded"].as_str().unwrap();
    let (d, v) = request(o.addr, "GET", &format!("/v4/lyrics?track={enc}"), None).await;
    assert_eq!(d, 200, "{v}");
    assert_eq!(v["provider"], "LRCLIB");
    assert_eq!(v["lines"][1]["timestamp"], 20_000);
    assert_eq!(v["lines"][1]["duration"], 10_000);
    assert_eq!(v["text"], "one\ntwo\nthree");
    let (d, v) = request(
        o.addr,
        "GET",
        &format!("/v4/sessions/{s}/players/{GUILD}/track/lyrics"),
        None,
    )
    .await;
    assert_eq!(d, 200);
    assert_eq!(v["lines"].as_array().unwrap().len(), 3);

    let f = o.factory.player(GUILD).unwrap();
    f.set_position(1_000);
    let (d, _) = request(
        o.addr,
        "POST",
        &format!("/v4/sessions/{s}/players/{GUILD}/lyrics/subscribe"),
        None,
    )
    .await;
    assert_eq!(d, 204);
    let found = event(&mut ws, "LyricsFoundEvent").await;
    assert_eq!(found["guildId"], GUILD.to_string());
    assert_eq!(found["lyrics"]["lines"][0]["line"], "one");
    f.set_position(10_500);
    let line = event(&mut ws, "LyricsLineEvent").await;
    assert_eq!(line["lineIndex"], 0);
    assert_eq!(line["skipped"], false);
    assert_eq!(line["line"]["line"], "one");
    // A seek past the second line: it is announced as skipped, then the third.
    f.set_position(31_000);
    let skipped = event(&mut ws, "LyricsLineEvent").await;
    assert_eq!(skipped["lineIndex"], 1);
    assert_eq!(skipped["skipped"], true);
    let third = event(&mut ws, "LyricsLineEvent").await;
    assert_eq!(third["lineIndex"], 2);
    assert_eq!(third["skipped"], false);

    // Unsubscribed: the next track sends nothing.
    let (d, _) = request(
        o.addr,
        "DELETE",
        &format!("/v4/sessions/{s}/players/{GUILD}/lyrics/subscribe"),
        None,
    )
    .await;
    assert_eq!(d, 204);
    let b = encoded_track(o.addr, B).await;
    request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": b["encoded"]}})),
    )
    .await;
    event(&mut ws, "TrackStartEvent").await;
    assert!(
        never_arrives(&mut ws, Duration::from_millis(500), |v| v["type"]
            .as_str()
            .is_some_and(|t| t.starts_with("Lyrics")))
        .await
    );
    // No lyrics: 204.
    transport.add("https://lrclib.net/api/get", 404, "{}");
    transport.add("https://lrclib.net/api/search", 200, "[]");
    let c = encoded_track(o.addr, C).await;
    let (d, _) = request(
        o.addr,
        "GET",
        &format!("/v4/lyrics?track={}", c["encoded"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(d, 204);
    close(ws).await;
}

/// A plugin that finds lyrics (interface 1.1): it records the `skip` it was given.
struct LyricsPlugin {
    skips: std::sync::Mutex<Vec<Option<String>>>,
}

impl rl_api::PluginSource for LyricsPlugin {
    fn names(&self) -> Vec<String> {
        vec!["lyricsplugin".into()]
    }
    fn claims(&self, _identifier: &str) -> bool {
        false
    }
    fn load<'a>(
        &'a self,
        _identifier: &'a str,
    ) -> rl_api::loader::BoxFuture<'a, rl_api::PluginAnswer> {
        Box::pin(async { rl_api::PluginAnswer::Loaded(rl_api::LoadResult::Empty) })
    }
    fn has_lyrics(&self) -> bool {
        true
    }
    fn lyrics<'a>(
        &'a self,
        track: &'a rl_api::track::Track,
        skip: Option<&'a str>,
    ) -> rl_api::loader::BoxFuture<'a, Option<rl_api::lyrics::Found>> {
        self.skips.lock().unwrap().push(skip.map(str::to_owned));
        let found = (skip != Some(track.source_name())).then(|| rl_api::lyrics::Found {
            source_name: "lyricsplugin".into(),
            provider: "Plugin Lyrics".into(),
            lyrics: rl_sources::Lyrics {
                text: Some(format!("words of {}", track.title)),
                lines: vec![rl_sources::LyricsLine {
                    timestamp_ms: 500,
                    duration_ms: None,
                    line: "first".into(),
                }],
            },
        });
        Box::pin(async move { found })
    }
}

/// Lyrics from a plugin alone (`lyrics` off): the endpoints are there, the plugin's name and
/// provider are in the answer, and `skipTrackSource` reaches it as the track's source.
#[tokio::test]
async fn lyrics_from_a_plugin() {
    let plugin = Arc::new(LyricsPlugin {
        skips: Default::default(),
    });
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.plugins = Some(plugin.clone());
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());

    let (_, info) = request(addr, "GET", "/v4/info", None).await;
    assert!(
        info["plugins"].to_string().contains("lavalyrics-plugin"),
        "{info}"
    );
    let a = encoded_track(addr, A).await;
    let enc = a["encoded"].as_str().unwrap();
    let (d, v) = request(addr, "GET", &format!("/v4/lyrics?track={enc}"), None).await;
    assert_eq!(d, 200, "{v}");
    assert_eq!(v["sourceName"], "lyricsplugin");
    assert_eq!(v["provider"], "Plugin Lyrics");
    assert_eq!(v["lines"][0]["line"], "first");
    assert_eq!(v["lines"][0]["timestamp"], 500);
    let (d, _) = request(
        addr,
        "GET",
        &format!("/v4/lyrics?track={enc}&skipTrackSource=true"),
        None,
    )
    .await;
    // The plugin was skipped and there is no LRCLIB: none.
    assert_eq!(d, 204);
    assert_eq!(
        *plugin.skips.lock().unwrap(),
        [None, Some("youtube".to_owned())]
    );
}

/// A plugin track (resolved at play time) decodes with the plugin's name as its source, whether
/// or not that plugin is loaded.
#[tokio::test]
async fn plugin_tracks_decode() {
    let o = env().await;
    let t = rl_api::track::Track {
        source: rl_api::track::SourceName::Plugin,
        id: "mixcloud:https://www.mixcloud.com/someone/set/".into(),
        title: "Set".into(),
        author: "Someone".into(),
        duration_ms: 1000,
        live: false,
        artwork_url: None,
        isrc: None,
        uri: None,
        container: None,
    };
    let enc = rl_api::track::encode(&t);
    let (d, v) = request(
        o.addr,
        "GET",
        &format!("/v4/decodetrack?encodedTrack={enc}"),
        None,
    )
    .await;
    assert_eq!(d, 200, "{v}");
    assert_eq!(v["info"]["sourceName"], "mixcloud");
    assert_eq!(v["info"]["uri"], "https://www.mixcloud.com/someone/set/");
}

/// Without `lyrics` the endpoints are not there, as on a Lavalink without the plugin.
#[tokio::test]
async fn lyrics_off_is_not_found() {
    let o = env().await;
    let a = encoded_track(o.addr, A).await;
    let (d, _) = request(
        o.addr,
        "GET",
        &format!("/v4/lyrics?track={}", a["encoded"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(d, 404);
    let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
    let names: Vec<&str> = info["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "lavalink-filter-plugin",
            "lavasearch-plugin",
            "lavadspx-plugin"
        ],
        "no lyrics plugins listed"
    );
}

#[tokio::test]
async fn lavasearch_sorts_results_by_kind() {
    let o = env().await;
    let (d, v) = request(o.addr, "GET", "/v4/loadsearch?query=ytsearch%3Agonna", None).await;
    assert_eq!(d, 200);
    assert_eq!(v["tracks"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["albums"], json!([]));
    assert_eq!(v["texts"], json!([]));
    // A code from a LavaSearch result plays like any other.
    assert!(
        v["tracks"][0]["encoded"]
            .as_str()
            .unwrap()
            .starts_with("RL1")
    );
    // Only the kinds asked for.
    let (d, _) = request(
        o.addr,
        "GET",
        "/v4/loadsearch?query=ytsearch%3Agonna&types=album,playlist",
        None,
    )
    .await;
    assert_eq!(d, 204);
    let (d, _) = request(
        o.addr,
        "GET",
        "/v4/loadsearch?query=ytsearch%3Anothing-here",
        None,
    )
    .await;
    assert_eq!(d, 204);
    let (d, _) = request(o.addr, "GET", "/v4/loadsearch?query=x&types=song", None).await;
    assert_eq!(d, 400);
    let (d, _) = request(o.addr, "GET", "/v4/loadsearch", None).await;
    assert_eq!(d, 400);
    let (d, _) = request(o.addr, "POST", "/v4/loadsearch?query=x", None).await;
    assert_eq!(d, 405);
}

/// SponsorBlock plugin API: categories per player, segments loaded and skipped as the position
/// reaches them (a seek to the segment's end), chapters announced.
#[tokio::test]
async fn sponsorblock_categories_and_skips() {
    let answer = json!([{"videoID": A, "segments": [
        {"category": "sponsor", "actionType": "skip", "segment": [10.0, 20.0]},
        {"category": "intro", "actionType": "skip", "segment": [0.0, 3.0]},
        {"category": "chapter", "actionType": "chapter", "segment": [0.0, 90.0], "description": "Part one"}
    ]}, {"videoID": "other", "segments": []}]);
    let transport = Arc::new(rl_sources::fake::FakeTransport::new());
    transport.add(
        "https://sponsor.ajay.app/api/skipSegments/",
        200,
        &answer.to_string(),
    );
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.sponsorblock = Some(Arc::new(rl_sources::SponsorBlock::new(transport.clone())));
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let o = Env {
        addr: s.addr(),
        factory,
        source,
    };
    tokio::spawn(s.run());
    let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
    assert!(info["plugins"].to_string().contains("sponsorblock-plugin"));

    let (mut ws, s, _a) = playing_session(&o, None).await;
    let path = format!("/v4/sessions/{s}/players/{GUILD}/sponsorblock/categories");
    let (d, v) = request(o.addr, "GET", &path, None).await;
    assert_eq!((d, v), (200, json!([])));
    let (d, _) = request(o.addr, "PUT", &path, Some(json!(["nonsense"]))).await;
    assert_eq!(d, 400);
    let f = o.factory.player(GUILD).unwrap();
    f.set_position(5_000);
    let (d, _) = request(o.addr, "PUT", &path, Some(json!(["Sponsor"]))).await;
    assert_eq!(d, 204);
    let (_, v) = request(o.addr, "GET", &path, None).await;
    assert_eq!(v, json!(["sponsor"]));
    // Only the chosen category; chapters always.
    let loaded = event(&mut ws, "SegmentsLoaded").await;
    assert_eq!(
        loaded["segments"],
        json!([{"category": "sponsor", "start": 10_000, "end": 20_000}])
    );
    let chapters = event(&mut ws, "ChaptersLoaded").await;
    assert_eq!(chapters["chapters"][0]["name"], "Part one");
    event(&mut ws, "ChapterStarted").await;
    f.set_position(12_000);
    let skipped = event(&mut ws, "SegmentSkipped").await;
    assert_eq!(skipped["segment"]["category"], "sponsor");
    assert!(
        f.commands().contains(&"seek:20000".to_owned()),
        "{:?}",
        f.commands()
    );
    // The position reported late inside the segment (the seek not landed yet): not skipped again.
    f.set_position(13_000);
    assert!(
        never_arrives(&mut ws, Duration::from_millis(600), |v| v["type"]
            == "SegmentSkipped")
        .await
    );
    let seeks = f
        .commands()
        .iter()
        .filter(|c| c.starts_with("seek:"))
        .count();
    assert_eq!(seeks, 1, "{:?}", f.commands());
    // A seek back before the segment arms it again.
    f.set_position(9_000);
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.set_position(11_000);
    event(&mut ws, "SegmentSkipped").await;
    // Off: no more skipping.
    let (d, _) = request(o.addr, "DELETE", &path, None).await;
    assert_eq!(d, 204);
    f.set_position(12_000);
    assert!(
        never_arrives(&mut ws, Duration::from_millis(600), |v| v["type"]
            == "SegmentSkipped")
        .await
    );
    close(ws).await;
}

/// A cached lookup answers at once: its events still come after the TrackStartEvent of the
/// track they are about.
/// Subscribing while a track loads (it has not started): its lyrics come once, after its
/// TrackStartEvent, even though the lookup answers at once (cached).
#[tokio::test]
async fn lyrics_events_follow_the_track_start() {
    let lrc = json!({"plainLyrics": "one", "syncedLyrics": "[00:01.00]one"});
    let transport = Arc::new(rl_sources::fake::FakeTransport::new());
    transport.add("https://lrclib.net/api/get", 200, &lrc.to_string());
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.lyrics = Some(Arc::new(rl_sources::LyricsClient::new(transport.clone())));
    let source = Arc::new(FakeSource::new(catalog()));
    let s = Server::start(config, Arc::new(factory.clone()), source.clone())
        .await
        .unwrap();
    let o = Env {
        addr: s.addr(),
        factory,
        source,
    };
    tokio::spawn(s.run());
    let mut ws = ws_open(o.addr, None).await;
    let r = ready(&mut ws).await;
    let s = r["sessionId"].as_str().unwrap().to_owned();
    let b = encoded_track(o.addr, B).await;
    let (d, _) = request(
        o.addr,
        "GET",
        &format!("/v4/lyrics?track={}", b["encoded"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(d, 200);
    // The track without voice: it waits for the connection, not started.
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"track": {"encoded": b["encoded"]}})),
    )
    .await;
    assert_eq!(d, 200);
    let (d, _) = request(
        o.addr,
        "POST",
        &format!("/v4/sessions/{s}/players/{GUILD}/lyrics/subscribe"),
        None,
    )
    .await;
    assert_eq!(d, 204);
    assert!(
        never_arrives(&mut ws, Duration::from_millis(300), |v| v["type"]
            == "LyricsFoundEvent")
        .await
    );
    // Voice: the track starts, then its lyrics come, once.
    let (d, _) = request(
        o.addr,
        "PATCH",
        &player_path(&s),
        Some(json!({"voice": voice()})),
    )
    .await;
    assert_eq!(d, 200);
    let first = wait_for(&mut ws, |v| {
        v["type"] == "TrackStartEvent" || v["type"] == "LyricsFoundEvent"
    })
    .await;
    assert_eq!(first["type"], "TrackStartEvent");
    event(&mut ws, "LyricsFoundEvent").await;
    assert!(
        never_arrives(&mut ws, Duration::from_millis(300), |v| v["type"]
            == "LyricsFoundEvent")
        .await
    );
    close(ws).await;
}

/// A request body over the limit is refused (413) while it arrives; the session still works.
#[tokio::test]
async fn oversized_bodies_are_refused() {
    let o = env().await;
    let big = json!({"filters": "a".repeat(5 * 1024 * 1024)});
    let (d, v) = request(o.addr, "POST", "/v4/info", Some(big)).await;
    assert_eq!(d, 413, "{v}");
    let (d, _) = request(o.addr, "GET", "/v4/info", None).await;
    assert_eq!(d, 200);
}

/// Apple Music: `amsearch:`, song / album links (iTunes API), a playlist link's clear error, and
/// playing one hands the engine an Apple Music source.
mod apple_music {
    use super::*;
    use rl_sources::applemusic::API;
    use rl_sources::fake::FakeTransport;

    fn song(id: u64) -> Value {
        json!({"wrapperType": "track", "kind": "song", "trackId": id,
               "trackName": format!("Song {id}"), "artistName": "Artist",
               "trackTimeMillis": 180_000, "artworkUrl100": "https://x/c.jpg/100x100bb.jpg"})
    }

    async fn am_env() -> Env {
        let t = Arc::new(FakeTransport::new());
        t.add(
            &format!("{API}/search?term=song"),
            200,
            &json!({"results": [song(1), song(2)]}).to_string(),
        );
        t.add(
            &format!("{API}/lookup?id=1&country=tr"),
            200,
            &json!({"results": [song(1)]}).to_string(),
        );
        t.add(
            &format!("{API}/lookup?id=5&entity=song"),
            200,
            &json!({"results": [{"wrapperType": "collection", "collectionName": "Album",
                "artistName": "Artist", "trackCount": 2}, song(7), song(8)]})
            .to_string(),
        );
        let factory = FakeFactory::new();
        let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
        config.stats_interval = Duration::from_secs(600);
        config.apple_music = Some(Arc::new(rl_sources::AppleMusic::new(t)));
        let source = Arc::new(FakeSource::new(catalog()));
        let s = Server::start(config, Arc::new(factory.clone()), source.clone())
            .await
            .unwrap();
        let addr = s.addr();
        tokio::spawn(s.run());
        Env {
            addr,
            factory,
            source,
        }
    }

    #[tokio::test]
    async fn apple_music_loads_and_plays() {
        let o = am_env().await;
        let (_, info) = request(o.addr, "GET", "/v4/info", None).await;
        assert!(
            info["sourceManagers"]
                .as_array()
                .unwrap()
                .contains(&json!("applemusic"))
        );

        let v = load_result(&o, "amsearch%3Asong").await;
        assert_eq!(v["loadType"], "search", "{v}");
        assert_eq!(v["data"][0]["info"]["sourceName"], "applemusic");
        assert_eq!(
            v["data"][0]["info"]["uri"],
            "https://music.apple.com/song/1"
        );

        let v = load_result(
            &o,
            "https%3A%2F%2Fmusic.apple.com%2Ftr%2Falbum%2Fx%2F5%3Fi%3D1",
        )
        .await;
        assert_eq!(v["loadType"], "track", "{v}");
        assert_eq!(v["data"]["info"]["length"], 180_000);
        assert!(
            o.source
                .prefetched
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "spotify:applemusic:1")
        );

        let v = load_result(&o, "https%3A%2F%2Fmusic.apple.com%2Ftr%2Falbum%2Falbum%2F5").await;
        assert_eq!(v["loadType"], "playlist", "{v}");
        assert_eq!(v["data"]["pluginInfo"]["type"], "album");
        assert_eq!(v["data"]["tracks"].as_array().unwrap().len(), 2);

        let v = load_result(
            &o,
            "https%3A%2F%2Fmusic.apple.com%2Ftr%2Fplaylist%2Fx%2Fpl.abc",
        )
        .await;
        assert_eq!(v["loadType"], "error", "{v}");
        assert!(
            v["data"]["message"]
                .as_str()
                .unwrap()
                .contains("playlists cannot be opened")
        );

        let mut ws = ws_open(o.addr, None).await;
        let s = ready(&mut ws).await["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let body = json!({"track": {"encoded": v_track_encoded(&o).await}, "voice": voice()});
        assert_eq!(
            request(o.addr, "PATCH", &player_path(&s), Some(body))
                .await
                .0,
            200
        );
        event(&mut ws, "TrackStartEvent").await;
        let f = o.factory.player(GUILD).unwrap();
        assert!(
            f.commands().iter().any(|c| c == "play:applemusic:7@0"),
            "{:?}",
            f.commands()
        );
        close(ws).await;

        // Off: the same identifiers load as empty.
        let off = env().await;
        let v = load_result(&off, "amsearch%3Asong").await;
        assert_eq!(v["loadType"], "empty");
    }

    /// The first album track's code.
    async fn v_track_encoded(o: &Env) -> Value {
        let v = load_result(o, "https%3A%2F%2Fmusic.apple.com%2Ftr%2Falbum%2Falbum%2F5").await;
        v["data"]["tracks"][0]["encoded"].clone()
    }
}
