//! `/v4/websocket`: the upgrade and the connection's loop.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{self};
use hyper::upgrade::Upgraded;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tracing::{debug, info, warn};

use crate::auth::Caller;
use crate::metrics::WsCount;
use crate::player::Outgoing;
use crate::session::{Connection, NextOutgoing, SOCKET_QUEUE, State};

use super::{Reply, error, request_header};

/// Wait for the close handshake once the connection is over.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

type Ws = WebSocketStream<TokioIo<Upgraded>>;

/// A send (or flush) that takes longer than [`State::ws_send_timeout`] ends the connection: a
/// client whose network is gone without a close (a half-open TCP connection) would otherwise
/// hold the loop for minutes, and its session could not be resumed meanwhile.
async fn timed<F: std::future::Future<Output = Result<(), E>>, E>(state: &State, f: F) -> bool {
    match tokio::time::timeout(state.ws_send_timeout, f).await {
        Ok(r) => r.is_ok(),
        Err(_) => {
            debug!("WS send timed out");
            state.counters.ws(WsCount::SendTimeout, 1);
            false
        }
    }
}

/// Sends `text`; false if the socket failed or did not take it in time.
async fn send(state: &State, ws: &mut Ws, text: String) -> bool {
    let sent = timed(state, ws.send(Message::text(text))).await;
    if sent {
        state.counters.ws(WsCount::Sent, 1);
    }
    sent
}

async fn flush(state: &State, ws: &mut Ws) -> bool {
    timed(state, ws.flush()).await
}

pub(super) fn ws_upgrade(
    state: Arc<State>,
    mut request: Request<Incoming>,
    caller: Caller,
) -> Reply {
    let path = "/v4/websocket";
    let upgrade =
        request_header(&request, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    let Some(key) = request.headers().get(header::SEC_WEBSOCKET_KEY).cloned() else {
        return error(StatusCode::BAD_REQUEST, "WebSocket expected", path);
    };
    if !upgrade {
        return error(StatusCode::BAD_REQUEST, "WebSocket expected", path);
    }
    let Some(user) = request_header(&request, "user-id").and_then(|u| u.trim().parse::<u64>().ok())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "Missing or invalid User-Id header",
            path,
        );
    };
    let client = request_header(&request, "client-name")
        .unwrap_or("")
        .to_owned();
    let requested = request_header(&request, "session-id").map(str::to_owned);
    let c = match state.connect(requested.as_deref(), user, &caller, &client) {
        Ok(c) => c,
        Err(e) => {
            warn!(user, "WS refused: {e}");
            return error(StatusCode::FORBIDDEN, e, path);
        }
    };
    info!(
        session = %c.session.id,
        resumed = c.resumed,
        user,
        client,
        "WS connected"
    );
    let reply = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(
            header::SEC_WEBSOCKET_ACCEPT,
            derive_accept_key(key.as_bytes()),
        )
        .header("Session-Resumed", if c.resumed { "true" } else { "false" })
        .body(Full::new(Bytes::new()));
    let reply = match reply {
        Ok(r) => r,
        Err(e) => {
            state.disconnected(&c.session, c.generation, c.initial);
            return error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string(), path);
        }
    };
    tokio::spawn(async move {
        match hyper::upgrade::on(&mut request).await {
            Ok(u) => {
                let ws =
                    WebSocketStream::from_raw_socket(TokioIo::new(u), Role::Server, None).await;
                ws_loop(state, c, ws).await;
            }
            Err(e) => {
                warn!("WebSocket upgrade failed: {e}");
                state.disconnected(&c.session, c.generation, c.initial);
            }
        }
    });
    reply
}

pub(super) async fn ws_loop(state: Arc<State>, c: Connection, mut ws: Ws) {
    let Connection {
        session,
        generation,
        initial,
        wake,
        ..
    } = c;
    let mut open = true;
    // Messages that could not be sent (while the connection drops) are put back for resuming.
    let mut unsent: Vec<Outgoing> = Vec::new();
    let mut initial = initial.into_iter();
    for (m, event) in initial.by_ref() {
        if !send(&state, &mut ws, m.clone()).await {
            unsent.push((m, event));
            open = false;
            break;
        }
    }
    unsent.extend(initial);
    // A resumed session's held events, right after `ready` (before the first `stats`), through
    // the queue so the session keeps any not sent. At most one queue's worth here; anything
    // queued meanwhile goes in the loop below.
    for _ in 0..SOCKET_QUEUE {
        if !open {
            break;
        }
        match session.next_outgoing(generation) {
            NextOutgoing::Send {
                message: (m, _), ..
            } => {
                if send(&state, &mut ws, m).await {
                    session.sent(generation);
                } else {
                    open = false;
                }
            }
            NextOutgoing::Wait => break,
            NextOutgoing::Stop => open = false,
        }
    }
    // First `stats` at once (§9: ready → stats), then every interval.
    let mut stats = tokio::time::interval(state.stats_interval);
    let a = state.update_interval;
    let mut update = tokio::time::interval_at(tokio::time::Instant::now() + a, a);
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    update.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Whether the next track of a playlist is due to be prepared (`upnext`): often enough that
    // one is ready ~1 s after `EARLY_MS` (the player update interval is 5 s by default).
    let p = a.min(std::time::Duration::from_secs(1));
    let mut prepare = tokio::time::interval_at(tokio::time::Instant::now() + p, p);
    prepare.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Not `biased`: with messages always queued, pings, `stats` and player updates still get
    // their turn (one queued message per turn).
    while open {
        tokio::select! {
            () = wake.notified() => match session.next_outgoing(generation) {
                NextOutgoing::Send { message: (m, _), more } => {
                    if more {
                        // The next one on a later turn.
                        wake.notify_one();
                    }
                    // Not sent: the session still has it as in flight, and puts it back ahead of
                    // the queue (also if the session was taken over meanwhile).
                    if send(&state, &mut ws, m).await {
                        session.sent(generation);
                    } else {
                        open = false;
                    }
                }
                NextOutgoing::Wait => {}
                NextOutgoing::Stop => open = false,
            },
            incoming = ws.next() => match incoming {
                // tungstenite queues the Pong; send it right away.
                Some(Ok(Message::Ping(_))) => open = flush(&state, &mut ws).await,
                Some(Ok(Message::Text(t))) => debug!(session = %session.id, "text from client: {t}"),
                Some(Ok(Message::Close(c))) => {
                    debug!(session = %session.id, ?c, "client closed");
                    open = false;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    debug!(session = %session.id, "WS error: {e}");
                    open = false;
                }
                None => open = false,
            },
            _ = stats.tick() => {
                let mut s = state.stats(Some(&session));
                s["op"] = json!("stats");
                open = send(&state, &mut ws, s.to_string()).await;
            }
            _ = prepare.tick() => {
                for p in session.players() {
                    if let Some(t) = p.next_due() {
                        state.prepare_next(&t);
                    }
                }
            }
            _ = update.tick() => {
                for p in session.players() {
                    if !send(&state, &mut ws, p.player_update()).await {
                        open = false;
                        break;
                    }
                }
            }
        }
    }
    // The session first (so it can be resumed at once), then a short wait for the close
    // handshake: after a send that timed out it would only wait again.
    state.disconnected(&session, generation, unsent);
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, ws.close(None)).await;
    info!(session = %session.id, "WS closed");
}
