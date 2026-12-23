//! HTTP routing, REST endpoints and `/v4/websocket`.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::FutureExt;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::loader::{LoadResult, load_all};
use crate::player::now_ms;
use crate::session::State;
use crate::track;

mod info;
mod loads;
mod players;
mod routeplanner;
mod websocket;

use self::info::{health, info, metrics};
use self::loads::{
    RATE_LIMITED, Unfinished, codes_suffix, counted_load, decode_tracks, load_search, lyrics_reply,
    may_load,
};
pub(crate) use self::players::{apply_update, direct_action, prepare_player};
use self::players::{find_player, update_player, update_session};
use self::routeplanner::{route_free, route_status};
use self::websocket::ws_upgrade;

pub(crate) type Reply = Response<Full<Bytes>>;

/// The version in `/version` and `/v4/info`.
pub const VERSION: &str = concat!("4.0.0-rezaletlink.", env!("CARGO_PKG_VERSION"));

/// Largest REST request body read, far above any Lavalink request (a player PATCH with filters
/// is a few KB): a bigger one is refused as it arrives, not after it is all in memory.
const MAX_BODY: usize = 4 * 1024 * 1024;
/// Most time a request body may take to arrive.
const BODY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn json_reply(status: StatusCode, v: &Value) -> Reply {
    let mut r = Response::new(Full::new(Bytes::from(v.to_string())));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

/// Lavalink v4 error format: `timestamp, status, error, message, path`.
pub(crate) fn error(status: StatusCode, message: &str, path: &str) -> Reply {
    json_reply(
        status,
        &json!({
            "timestamp": now_ms(),
            "status": status.as_u16(),
            "error": status.canonical_reason().unwrap_or(""),
            "message": message,
            "path": path,
        }),
    )
}

fn empty(status: StatusCode) -> Reply {
    let mut r = Response::new(Full::new(Bytes::new()));
    *r.status_mut() = status;
    r
}

/// Query parameter (percent-decoded). Unknown ones like `trace` are ignored.
pub(crate) fn query_param(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|p| p.split_once('=').or(Some((p, ""))))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| rl_youtube::innertube::percent_decode(v))
}

fn request_header<'a, B>(request: &'a Request<B>, name: &str) -> Option<&'a str> {
    request.headers().get(name).and_then(|d| d.to_str().ok())
}

pub(crate) async fn handle(state: Arc<State>, request: Request<Incoming>) -> Reply {
    let path = request.uri().path().to_owned();
    if path == "/health" {
        return match *request.method() {
            Method::GET | Method::HEAD => health(&state),
            _ => error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed", &path),
        };
    }
    // The admin dashboard has its own password (`dashboard_password`), not the node password.
    if path == "/" || path == "/dashboard" || path.starts_with("/dashboard/") {
        return crate::dashboard::handle(&state, request, &path);
    }
    let mut authorization = request_header(&request, "authorization");
    if path == "/metrics" {
        // Prometheus sends `Authorization: Bearer <credentials>`; accept the bare password too.
        authorization = authorization.map(|a| a.strip_prefix("Bearer ").unwrap_or(a));
    }
    // `<password or key>:lavalink` (or `:rl1`) picks the track codes for this request.
    let (key, choice) = codes_suffix(authorization);
    let authorized = match state.auth.authorize(key) {
        Some(c) => Some((c, choice)),
        // A password that itself ends in one of the suffixes.
        None if choice.is_some() => state.auth.authorize(authorization).map(|c| (c, None)),
        None => None,
    };
    let Some((caller, choice)) = authorized else {
        warn!(%path, "unauthorized request");
        return error(StatusCode::UNAUTHORIZED, "Unauthorized", &path);
    };
    let encoding = choice.unwrap_or(state.track_encoding);
    if path == "/v4/websocket" {
        return ws_upgrade(state, request, caller);
    }
    let query = request.uri().query().unwrap_or("").to_owned();
    let method = request.method().clone();
    let read = http_body_util::Limited::new(request.into_body(), MAX_BODY).collect();
    let body = match tokio::time::timeout(BODY_WAIT, read).await {
        Ok(Ok(b)) => b.to_bytes(),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => {
            warn!(%path, "request body over {MAX_BODY} bytes refused");
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body too large",
                &path,
            );
        }
        Ok(Err(e)) => {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("could not read body: {e}"),
                &path,
            );
        }
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "Request body too slow", &path),
    };
    debug!(%method, %path, %query, "REST");
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let y = path.as_str();
    match (&method, segments.as_slice()) {
        (&Method::GET, ["version"]) => {
            let mut r = Response::new(Full::new(Bytes::from_static(VERSION.as_bytes())));
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            r
        }
        (&Method::GET, ["v4", "info"]) => json_reply(StatusCode::OK, &info(&state)),
        (&Method::GET, ["v4", "stats"]) => json_reply(StatusCode::OK, &state.stats(None)),
        (&Method::GET, ["metrics"]) => metrics(&state, &caller, y),
        (&Method::GET, ["v4", "routeplanner", "status"]) => route_status(&caller, y),
        (&Method::POST, ["v4", "routeplanner", "free", which]) => {
            route_free(&caller, which, &body, y)
        }
        (&Method::GET, ["v4", "loadtracks"]) => match query_param(&query, "identifier") {
            Some(t) if !t.is_empty() => {
                if !may_load(&caller) {
                    return error(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED, y);
                }
                // If the client stops waiting and closes the connection this future is dropped;
                // leave a trace in the log in that case too.
                let mut tracker = Unfinished::new(&t);
                let (st, key) = (state.clone(), t.clone());
                let (s, cached) = state
                    .load_cache
                    .get_or_load(&t, move || {
                        async move {
                            let r = load_all(st.source.as_ref(), &st.sources(), &key).await;
                            // Part of the load (not of this request): it is done once per load,
                            // also when the request that started it has gone and another one
                            // waiting for the same load gets it. A cached answer was prepared
                            // when it was loaded.
                            if let LoadResult::Playlist(l) = &r {
                                st.prepare_first(l);
                            }
                            r
                        }
                        .boxed()
                    })
                    .await;
                tracker.done = true;
                state.counters.load_from(&t, &s);
                if cached {
                    state.counters.load_cache_hit();
                }
                if let LoadResult::Playlist(l) = &s {
                    state.upnext.remember(&l.tracks);
                }
                info!(
                    identifier = %t,
                    result = s.load_type(),
                    cached,
                    duration_ms = tracker.started.elapsed().as_millis() as u64,
                    "loadtracks"
                );
                json_reply(StatusCode::OK, &s.json(encoding))
            }
            _ => error(StatusCode::BAD_REQUEST, "No identifier provided", y),
        },
        (&Method::GET, ["v4", "decodetrack"]) => {
            match query_param(&query, "encodedTrack").map(|k| (track::decode(&k), k)) {
                Some((Ok(p), k)) => {
                    json_reply(StatusCode::OK, &track::object(&k, &p, &json!({}), 0))
                }
                Some((Err(e), _)) => error(StatusCode::BAD_REQUEST, &e, y),
                None => error(StatusCode::BAD_REQUEST, "No encodedTrack provided", y),
            }
        }
        (&Method::POST, ["v4", "decodetracks"]) => decode_tracks(&body, y),
        (&Method::GET, ["v4", "loadsearch"]) => {
            load_search(&state, &caller, encoding, &query, y).await
        }
        (&Method::GET, ["v4", "lyrics"]) => {
            let Some(client) = state.lyrics.clone() else {
                return error(StatusCode::NOT_FOUND, "Not Found", y);
            };
            // Each call may ask LRCLIB: counted like a track load.
            if !may_load(&caller) {
                return error(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED, y);
            }
            let skip = query_param(&query, "skipTrackSource").as_deref() == Some("true");
            match query_param(&query, "track").map(|k| track::decode(&k)) {
                Some(Ok(t)) => lyrics_reply(&client, &t, skip, y).await,
                Some(Err(e)) => error(StatusCode::BAD_REQUEST, &e, y),
                None => error(StatusCode::BAD_REQUEST, "No track provided", y),
            }
        }
        (&Method::GET, ["v4", "sessions", s, "players", g, "track", "lyrics"]) => {
            let Some(client) = state.lyrics.clone() else {
                return error(StatusCode::NOT_FOUND, "Not Found", y);
            };
            if !may_load(&caller) {
                return error(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED, y);
            }
            let skip = query_param(&query, "skipTrackSource").as_deref() == Some("true");
            match find_player(&state, &caller, s, g) {
                Ok(p) => match p.current_track() {
                    Some(t) => lyrics_reply(&client, &t, skip, y).await,
                    None => error(StatusCode::NOT_FOUND, "Not currently playing anything", y),
                },
                Err(r) => r(y),
            }
        }
        (
            &Method::POST | &Method::DELETE,
            ["v4", "sessions", s, "players", g, "lyrics", "subscribe"],
        ) => {
            let Some(client) = state.lyrics.clone() else {
                return error(StatusCode::NOT_FOUND, "Not Found", y);
            };
            match find_player(&state, &caller, s, g) {
                Ok(p) => {
                    if method == Method::POST {
                        let sub = crate::lyrics::Subscription {
                            finder: client,
                            skip_track_source: query_param(&query, "skipTrackSource").as_deref()
                                == Some("true"),
                        };
                        p.set_lyrics(Some(sub.clone()));
                        // Already playing (started): its lyrics now. A track still loading gets
                        // them after its TrackStartEvent, from the session's event task.
                        if let (Some(t), Some(session)) =
                            (p.started_track(), state.session(s, &caller))
                        {
                            crate::lyrics::follow(Arc::downgrade(&session), p.clone(), sub, t);
                        }
                    } else {
                        p.set_lyrics(None);
                    }
                    empty(StatusCode::NO_CONTENT)
                }
                Err(r) => r(y),
            }
        }
        (
            &Method::GET | &Method::PUT | &Method::DELETE,
            [
                "v4",
                "sessions",
                s,
                "players",
                g,
                "sponsorblock",
                "categories",
            ],
        ) => {
            let Some(client) = state.sponsorblock.clone() else {
                return error(StatusCode::NOT_FOUND, "Not Found", y);
            };
            let p = match find_player(&state, &caller, s, g) {
                Ok(p) => p,
                Err(r) => return r(y),
            };
            match method {
                Method::GET => json_reply(StatusCode::OK, &json!(p.sponsor_categories())),
                Method::PUT => match crate::sponsorblock::parse_categories(&body) {
                    Ok(c) => {
                        p.set_sponsor((!c.is_empty()).then(|| (client.clone(), c)));
                        // Already playing (started): from now on. A track still loading is
                        // followed from its TrackStartEvent, by the session's event task.
                        if let (Some(t), Some(session)) =
                            (p.started_track(), state.session(s, &caller))
                        {
                            crate::sponsorblock::follow(
                                Arc::downgrade(&session),
                                p.clone(),
                                client,
                                t,
                            );
                        }
                        empty(StatusCode::NO_CONTENT)
                    }
                    Err(e) => error(StatusCode::BAD_REQUEST, &e, y),
                },
                _ => {
                    p.set_sponsor(None);
                    empty(StatusCode::NO_CONTENT)
                }
            }
        }
        (&Method::PATCH, ["v4", "sessions", s]) => update_session(&state, &caller, s, &body, y),
        (&Method::GET, ["v4", "sessions", s, "players"]) => match state.session(s, &caller) {
            Some(session) => json_reply(
                StatusCode::OK,
                &Value::Array(session.players().iter().map(|p| p.object()).collect()),
            ),
            None => error(StatusCode::NOT_FOUND, "Session not found", y),
        },
        (&Method::GET, ["v4", "sessions", s, "players", g]) => {
            let Some(session) = state.session(s, &caller) else {
                return error(StatusCode::NOT_FOUND, "Session not found", y);
            };
            match g.parse::<u64>().ok().and_then(|g| session.player(g)) {
                Some(p) => json_reply(StatusCode::OK, &p.object()),
                None => error(StatusCode::NOT_FOUND, "Player not found", y),
            }
        }
        (&Method::PATCH, ["v4", "sessions", s, "players", g]) => {
            update_player(&state, &caller, encoding, s, g, &query, &body, y).await
        }
        (&Method::DELETE, ["v4", "sessions", s, "players", g]) => {
            let Some(session) = state.session(s, &caller) else {
                return error(StatusCode::NOT_FOUND, "Session not found", y);
            };
            let Ok(g) = g.parse::<u64>() else {
                return error(StatusCode::BAD_REQUEST, "Invalid guild id", y);
            };
            session.remove_player(g);
            info!(session = %session.id, guild = g, "player deleted");
            empty(StatusCode::NO_CONTENT)
        }
        (
            _,
            ["version" | "metrics"]
            | [
                "v4",
                "info" | "stats" | "loadtracks" | "loadsearch" | "decodetrack" | "decodetracks"
                | "lyrics",
            ]
            | ["v4", "sessions", _, "players", _, "track", "lyrics"]
            | ["v4", "sessions", _, "players", _, "lyrics", "subscribe"]
            | [
                "v4",
                "sessions",
                _,
                "players",
                _,
                "sponsorblock",
                "categories",
            ]
            | ["v4", "sessions", _]
            | ["v4", "sessions", _, "players"]
            | ["v4", "sessions", _, "players", _]
            | ["v4", "routeplanner", "status"]
            | ["v4", "routeplanner", "free", "address" | "all"],
        ) => error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed", y),
        _ => error(StatusCode::NOT_FOUND, "Not Found", y),
    }
}
