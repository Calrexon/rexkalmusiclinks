//! Client WebSocket under stress, over real sockets: a client that stops reading, a connection
//! cut while events are being sent, and resumes one after another. Checks what the client gets
//! against what was sent:
//! - every event arrives, unless counted as dropped (`rezaletlink_ws_events_dropped_total`) or
//!   lost in transit on a connection the client cut (written before the cut, never read: the
//!   protocol has no acknowledgements, so no server can resend those). Lost in transit means
//!   written: there are at most as many as the server wrote (`rezaletlink_ws_sent_total`) and the
//!   client did not read, so an event the server skipped does not pass for one;
//! - each connection gets them in order;
//! - an event arrives twice at most as often as one was put back unconfirmed
//!   (`rezaletlink_ws_requeued_total`).
//!
//! Prints what it measured (`cargo test --test ws_endurance -- --nocapture`).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rl_api::fake::{FakeFactory, FakePlayer, FakeSource};
use rl_api::{Config, Server};
use rl_player::PlayerEvent;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const PASSWORD: &str = "secret-password";
const GUILD: u64 = 111_222_333_444_555_666;
/// Event size: big enough that a client that stops reading fills the socket buffers quickly.
const PAD: usize = 4096;
/// The server's resume limit (`session.rs`).
const MAX_PENDING: usize = 1000;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Env {
    addr: SocketAddr,
    factory: FakeFactory,
    /// Text messages the client read, over every connection of the test.
    received: Arc<AtomicUsize>,
}

/// A client WebSocket that counts the messages it reads ([`Env::received`]).
struct Conn {
    ws: Ws,
    received: Arc<AtomicUsize>,
}

impl Conn {
    async fn next(&mut self) -> Option<Message> {
        let m = self.ws.next().await?.ok()?;
        if m.is_text() {
            self.received.fetch_add(1, Ordering::Relaxed);
        }
        Some(m)
    }
}

async fn env(send_timeout: Duration) -> Env {
    let factory = FakeFactory::new();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap(), PASSWORD);
    config.update_interval = Duration::from_secs(600);
    config.stats_interval = Duration::from_secs(600);
    config.ws_send_timeout = send_timeout;
    let s = Server::start(
        config,
        Arc::new(factory.clone()),
        Arc::new(FakeSource::new(Vec::new())),
    )
    .await
    .unwrap();
    let addr = s.addr();
    tokio::spawn(s.run());
    Env {
        addr,
        factory,
        received: Arc::default(),
    }
}

async fn request(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, String) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .header("authorization", PASSWORD)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        )))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let b = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(b.to_vec()).unwrap())
}

async fn metrics(addr: SocketAddr) -> BTreeMap<String, f64> {
    let (_, text) = request(addr, "GET", "/metrics", None).await;
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let (k, v) = l.rsplit_once(' ')?;
            Some((k.to_owned(), v.parse().ok()?))
        })
        .collect()
}

/// Opens a WS (resuming `session` if given); returns it with its `ready`.
async fn open(o: &Env, session: Option<&str>) -> (Conn, Value) {
    let mut r = format!("ws://{}/v4/websocket", o.addr)
        .into_client_request()
        .unwrap();
    let h = r.headers_mut();
    h.insert("Authorization", PASSWORD.parse().unwrap());
    h.insert("User-Id", "987654321098765432".parse().unwrap());
    h.insert("Client-Name", "EnduranceTest".parse().unwrap());
    if let Some(s) = session {
        h.insert("Session-Id", s.parse().unwrap());
    }
    let (ws, _) = tokio_tungstenite::connect_async(r).await.unwrap();
    let mut c = Conn {
        ws,
        received: o.received.clone(),
    };
    loop {
        if let Some(Message::Text(t)) = c.next().await {
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            if v["op"] == "ready" {
                return (c, v);
            }
        }
    }
}

/// Resumes `session`; a socket the server has not seen close yet is not free, so it tries
/// again (a new session it got meanwhile is closed). Returns the WS and how long it took.
async fn resume(o: &Env, session: &str) -> (Conn, Duration) {
    let t = Instant::now();
    loop {
        let (mut c, r) = open(o, Some(session)).await;
        if r["resumed"] == true {
            assert_eq!(r["sessionId"], session);
            return (c, t.elapsed());
        }
        let _ = c.ws.close(None).await;
        assert!(t.elapsed() < Duration::from_secs(10), "never resumed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A resuming session with a player; returns the WS, the session id and the fake player.
async fn session(o: &Env) -> (Conn, String, Arc<FakePlayer>) {
    let (ws, r) = open(o, None).await;
    let s = r["sessionId"].as_str().unwrap().to_owned();
    let (d, _) = request(
        o.addr,
        "PATCH",
        &format!("/v4/sessions/{s}"),
        Some(json!({"resuming": true, "timeout": 60})),
    )
    .await;
    assert_eq!(d, 200);
    let voice = json!({"token": "t", "endpoint": "e.discord.media:443", "sessionId": "v", "channelId": "42"});
    let (d, _) = request(
        o.addr,
        "PATCH",
        &format!("/v4/sessions/{s}/players/{GUILD}"),
        Some(json!({"voice": voice})),
    )
    .await;
    assert_eq!(d, 200);
    let p = o.factory.player(GUILD).unwrap();
    (ws, s, p)
}

/// Event `i` (a `WebSocketClosedEvent` whose reason carries the number).
fn emit(p: &FakePlayer, i: usize) {
    p.event(PlayerEvent::VoiceClosed {
        code: 4000,
        reason: format!("{i:07}-{}", "x".repeat(PAD)),
        by_remote: false,
    });
}

/// The number of an event message; `None` for anything else.
fn number(m: &Message) -> Option<usize> {
    let Message::Text(t) = m else { return None };
    let v: Value = serde_json::from_str(t.as_str()).ok()?;
    if v["type"] != "WebSocketClosedEvent" {
        return None;
    }
    v["reason"].as_str()?.get(..7)?.parse().ok()
}

/// Reads event numbers until `last` arrives or the socket ends.
async fn read_until(ws: &mut Conn, last: usize, limit: Duration) -> Vec<usize> {
    let mut got = Vec::new();
    let _ = tokio::time::timeout(limit, async {
        while let Some(m) = ws.next().await {
            if let Some(i) = number(&m) {
                got.push(i);
                if i == last {
                    break;
                }
            }
        }
    })
    .await;
    got
}

/// Reads what the socket still has buffered (until it ends or is quiet for a while).
async fn read_rest(ws: &mut Conn) -> Vec<usize> {
    let mut got = Vec::new();
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(300), ws.next()).await {
        got.extend(number(&m));
    }
    got
}

/// Most events one cut may lose in transit: written by the server before the cut, so into the
/// socket buffers or the client's read buffer, never read. The server cannot know about these
/// (the protocol has no acknowledgements); with `PAD`-sized events the buffers hold a few dozen.
const IN_TRANSIT: usize = 64;

/// A gap after a cut that the server did not write (the client read everything it wrote) is
/// not "lost in transit": the check must refuse it.
#[test]
fn a_gap_the_server_did_not_write_is_refused() {
    for gap in [1, IN_TRANSIT] {
        let sent = gap + 2;
        let connections = [vec![0], vec![sent - 1]];
        // The server wrote the two events the client read, and nothing else.
        let m = BTreeMap::from([("rezaletlink_ws_sent_total".to_owned(), 2.0)]);
        let refused = std::panic::catch_unwind(|| {
            check("skipped", sent, &connections, &[true, false], 2, &m);
        });
        assert!(refused.is_err(), "a gap of {gap} passed");
        // Written but not read: accepted.
        let m = BTreeMap::from([("rezaletlink_ws_sent_total".to_owned(), (2 + gap) as f64)]);
        check("in transit", sent, &connections, &[true, false], 2, &m);
    }
}

/// Large messages block the real TCP writer without filling the message-count queue.
/// Unlike the 4000-event test, this must disconnect through SendTimeout, not QueueFull.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_send_times_out_without_queue_overflow() {
    let o = env(Duration::from_millis(250)).await;
    let (mut old, s, p) = session(&o).await;
    let sent = 48;
    for i in 0..sent {
        p.event(PlayerEvent::VoiceClosed {
            code: 4000,
            reason: format!("{i:07}-{}", "x".repeat(256 * 1024)),
            by_remote: false,
        });
    }
    let started = Instant::now();
    let peak = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = metrics(o.addr).await;
            assert_eq!(m["rezaletlink_ws_queue_full_total"], 0.0);
            if m["rezaletlink_ws_send_timeouts_total"] > 0.0 {
                break m;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("blocked TCP writer must time out");
    let elapsed = started.elapsed();
    assert_eq!(peak["rezaletlink_ws_send_timeouts_total"], 1.0);
    let (mut new, took) = tokio::time::timeout(Duration::from_secs(5), resume(&o, &s))
        .await
        .expect("session must become resumable");
    let (got_old, got_new) = tokio::join!(
        read_rest(&mut old),
        read_until(&mut new, sent - 1, Duration::from_secs(10))
    );
    assert_eq!(got_new.last(), Some(&(sent - 1)));
    let m = metrics(o.addr).await;
    assert_eq!(m["rezaletlink_ws_queue_full_total"], 0.0);
    assert_eq!(m["rezaletlink_ws_events_dropped_total"], 0.0);
    assert_eq!(m["rezaletlink_ws_send_timeouts_total"], 1.0);
    assert!(m["rezaletlink_ws_requeued_total"] >= 1.0);
    check(
        "send timeout without overflow",
        sent,
        &[got_old, got_new],
        &[false, false],
        o.received.load(Ordering::Relaxed),
        &m,
    );
    assert_eq!(m["rezaletlink_ws_queued"], 0.0);
    assert_eq!(m["rezaletlink_ws_held_events"], 0.0);
    println!("timeout without overflow: observed after {elapsed:?}, resume {took:?}");
}

/// Checks the invariants over everything received, per connection; prints a summary.
/// `cut` tells which connections the client cut (without reading what was still coming);
/// `received`: every text message the client read (events and the rest, all connections).
fn check(
    name: &str,
    sent: usize,
    connections: &[Vec<usize>],
    cut: &[bool],
    received: usize,
    m: &BTreeMap<String, f64>,
) {
    let get = |k: &str| m.get(k).copied().unwrap_or(0.0) as usize;
    let dropped = get("rezaletlink_ws_events_dropped_total");
    let requeued = get("rezaletlink_ws_requeued_total");
    let written = get("rezaletlink_ws_sent_total");
    for (k, c) in connections.iter().enumerate() {
        assert!(
            c.windows(2).all(|w| w[0] < w[1]),
            "{name}: connection {k} out of order"
        );
    }
    let mut seen = vec![0usize; sent];
    for &i in connections.iter().flatten() {
        seen[i] += 1;
    }
    // A missing run right after the last event of a cut connection was in transit.
    let mut in_transit = vec![false; sent];
    let mut longest = 0;
    for (c, _) in connections.iter().zip(cut).filter(|(_, cut)| **cut) {
        let Some(&last) = c.last() else { continue };
        let run = (last + 1..sent).take_while(|&i| seen[i] == 0).count();
        assert!(run <= IN_TRANSIT, "{name}: {run} lost after {last}");
        longest = longest.max(run);
        in_transit[last + 1..last + 1 + run].fill(true);
    }
    let lost = in_transit.iter().filter(|&&t| t).count();
    let missing: Vec<usize> = (0..sent)
        .filter(|&i| seen[i] == 0 && !in_transit[i])
        .collect();
    let twice = seen.iter().filter(|&&n| n > 1).count();
    // Written by the server and never read by the client. A message can also arrive although its
    // send did not finish (so it was not counted); it is then put back and arrives a second time,
    // so those are at most `twice`.
    let unread = (written + twice).saturating_sub(received);
    println!(
        "{name}: sent {sent}, received {} over {} connections; missing {} (dropped {dropped}), \
         lost in transit {lost} (longest run {longest}; written, unread {unread}), \
         twice {twice} (requeued {requeued}), queue full {}, send timeouts {}",
        connections.iter().map(Vec::len).sum::<usize>(),
        connections.len(),
        missing.len(),
        get("rezaletlink_ws_queue_full_total"),
        get("rezaletlink_ws_send_timeouts_total"),
    );
    assert!(
        lost <= unread,
        "{name}: {lost} lost in transit, but only {unread} messages were written and not read"
    );
    // Every other missing event was counted as dropped. A requeued event can be both delivered
    // (the old socket did send it) and dropped from the front of the held events.
    assert!(missing.len() <= dropped, "{name}: missing {missing:?}");
    assert!(
        dropped <= missing.len() + requeued,
        "{name}: dropped {dropped}"
    );
    assert!(
        seen.iter().all(|&n| n <= 2),
        "{name}: an event came 3 times"
    );
    assert!(
        twice <= requeued,
        "{name}: {twice} twice, {requeued} requeued"
    );
}

/// The client stops reading: the socket buffers fill, sends stall, the queue fills and the socket
/// is let go. Resumed, the client gets the rest in order; only the oldest past the resume limit
/// are dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_stops_reading() {
    let o = env(Duration::from_secs(1)).await;
    let (mut old, s, p) = session(&o).await;
    let sent = 4000;
    for i in 0..sent {
        emit(&p, i);
    }
    // Nobody reads `old`: wait until the server let it go.
    let t = Instant::now();
    loop {
        let m = metrics(o.addr).await;
        let gone = m["rezaletlink_ws_queue_full_total"] + m["rezaletlink_ws_send_timeouts_total"];
        if gone > 0.0 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "socket never let go");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let let_go = t.elapsed();
    let peak = metrics(o.addr).await;
    let (mut new, took) = resume(&o, &s).await;
    let t = Instant::now();
    let got_new = read_until(&mut new, sent - 1, Duration::from_secs(10)).await;
    let recovered = t.elapsed();
    // What the old socket had already taken in (its buffers) counts as received.
    let got_old = read_rest(&mut old).await;
    let m = metrics(o.addr).await;
    println!(
        "stops reading: let go after {let_go:?}, resumed in {took:?}, rest received in \
         {recovered:?}; held at let-go {}, memory {:.1} MB",
        peak["rezaletlink_ws_held_events"],
        m["rezaletlink_memory_used_bytes"] / 1e6
    );
    check(
        "stops reading",
        sent,
        &[got_old, got_new],
        &[false, false],
        o.received.load(Ordering::Relaxed),
        &m,
    );
    // Only what is past the resume limit is dropped, and those are the oldest.
    let dropped = m["rezaletlink_ws_events_dropped_total"] as usize;
    assert!(dropped > 0 && dropped < sent - MAX_PENDING);
    assert!(peak["rezaletlink_ws_held_events"] as usize <= MAX_PENDING);
    assert_eq!(m["rezaletlink_ws_queued"], 0.0);
    assert_eq!(m["rezaletlink_ws_held_events"], 0.0);
}

/// The connection is cut (no close frame) while events are being sent, then resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_cut_while_sending() {
    let o = env(Duration::from_secs(1)).await;
    let (mut old, s, p) = session(&o).await;
    let sent = 600;
    let producer = {
        let p = p.clone();
        tokio::spawn(async move {
            for i in 0..sent {
                emit(&p, i);
                if i % 20 == 0 {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        })
    };
    let got_old = read_until(&mut old, sent / 3, Duration::from_secs(10)).await;
    drop(old); // cut: no close frame
    let (mut new, took) = resume(&o, &s).await;
    producer.await.unwrap();
    let got_new = read_until(&mut new, sent - 1, Duration::from_secs(10)).await;
    let m = metrics(o.addr).await;
    println!("cut while sending: resumed in {took:?}");
    check(
        "cut while sending",
        sent,
        &[got_old, got_new],
        &[true, false],
        o.received.load(Ordering::Relaxed),
        &m,
    );
}

/// A few resumes in a row while events keep coming; each connection is cut after a few.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_one_after_another() {
    let o = env(Duration::from_secs(1)).await;
    let (mut ws, s, p) = session(&o).await;
    let sent = 300;
    let producer = {
        let p = p.clone();
        tokio::spawn(async move {
            for i in 0..sent {
                emit(&p, i);
                if i % 5 == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        })
    };
    let mut connections = Vec::new();
    let mut resume_times = Vec::new();
    for round in 0..3 {
        let mut got = Vec::new();
        // Read a small batch, then cut.
        while got.len() < 30 + round * 10 {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Ok(Some(m)) => got.extend(number(&m)),
                _ => break,
            }
        }
        connections.push(got);
        drop(ws);
        let (next, took) = resume(&o, &s).await;
        resume_times.push(took);
        ws = next;
    }
    producer.await.unwrap();
    connections.push(read_until(&mut ws, sent - 1, Duration::from_secs(10)).await);
    let m = metrics(o.addr).await;
    let slowest = resume_times.iter().max().copied().unwrap_or(Duration::ZERO);
    println!(
        "one after another: {} resumes, slowest {slowest:?}, memory {:.1} MB",
        resume_times.len(),
        m["rezaletlink_memory_used_bytes"] / 1e6
    );
    let mut cut = vec![true; connections.len()];
    *cut.last_mut().unwrap() = false;
    check(
        "one after another",
        sent,
        &connections,
        &cut,
        o.received.load(Ordering::Relaxed),
        &m,
    );
}
