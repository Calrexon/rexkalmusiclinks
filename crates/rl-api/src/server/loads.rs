//! Track loading endpoints (`/v4/loadsearch`, `/v4/decodetracks`, lyrics, the interrupted
//! `/v4/loadtracks` warning) and the per-key load rate.

use hyper::StatusCode;
use serde_json::{Value, json};
use tracing::warn;

use crate::auth::Caller;
use crate::loader::{LoadResult, load_all};
use crate::session::State;
use crate::track;

use super::{Reply, empty, error, json_reply, query_param};

/// `GET /v4/loadsearch?query=…&types=track,album,artist,playlist,text` (LavaSearch): the load's
/// result sorted by kind. A search fills `tracks`; a link to an album, artist or playlist fills
/// that list (by its `pluginInfo.type`, as LavaSrc gives it). RezaletLink has no text results.
/// Nothing found: 204, as in LavaSearch.
pub(super) async fn load_search(
    state: &State,
    caller: &Caller,
    encoding: track::TrackEncoding,
    query: &str,
    y: &str,
) -> Reply {
    const KINDS: [&str; 5] = ["track", "album", "artist", "playlist", "text"];
    let Some(q) = query_param(query, "query").filter(|q| !q.trim().is_empty()) else {
        return error(StatusCode::BAD_REQUEST, "No query provided", y);
    };
    let types: Vec<String> = match query_param(query, "types").filter(|t| !t.is_empty()) {
        None => KINDS.iter().map(|k| (*k).to_owned()).collect(),
        Some(t) => t
            .split(',')
            .map(|k| k.trim().to_ascii_lowercase())
            .collect(),
    };
    if let Some(bad) = types.iter().find(|t| !KINDS.contains(&t.as_str())) {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("unknown type {bad:?} (track, album, artist, playlist, text)"),
            y,
        );
    }
    if !may_load(caller) {
        return error(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED, y);
    }
    let wants = |k: &str| types.iter().any(|t| t == k);
    let (mut tracks, mut albums, mut artists, mut playlists) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    match counted_load(state, &q).await {
        LoadResult::Search(list) => {
            tracks = list
                .iter()
                .map(|t| track::load_object(t, encoding))
                .collect()
        }
        LoadResult::Track(t) => tracks.push(track::load_object(&t, encoding)),
        r @ LoadResult::Playlist(_) => {
            let data = r.json(encoding)["data"].clone();
            match data["pluginInfo"]["type"].as_str() {
                Some("album") => albums.push(data),
                Some("artist") => artists.push(data),
                _ => playlists.push(data),
            }
        }
        LoadResult::Empty => {}
        LoadResult::Error(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e, y),
    }
    let keep = |k: &str, v: Vec<Value>| if wants(k) { v } else { Vec::new() };
    let (tracks, albums, artists, playlists) = (
        keep("track", tracks),
        keep("album", albums),
        keep("artist", artists),
        keep("playlist", playlists),
    );
    if tracks.is_empty() && albums.is_empty() && artists.is_empty() && playlists.is_empty() {
        return empty(StatusCode::NO_CONTENT);
    }
    json_reply(
        StatusCode::OK,
        &json!({
            "tracks": tracks,
            "albums": albums,
            "artists": artists,
            "playlists": playlists,
            "texts": [],
            "plugin": {},
        }),
    )
}

/// Splits a `:lavalink` or `:rl1` suffix off the password: the client's choice of track codes,
/// set in its node config without any library support (every client sends the password as it is).
pub(super) fn codes_suffix(
    authorization: Option<&str>,
) -> (Option<&str>, Option<track::TrackEncoding>) {
    let Some(a) = authorization else {
        return (None, None);
    };
    for (suffix, e) in [
        (":lavalink", track::TrackEncoding::Lavalink),
        (":rl1", track::TrackEncoding::Rl1),
    ] {
        if let Some(key) = a.strip_suffix(suffix) {
            return (Some(key), Some(e));
        }
    }
    (Some(a), None)
}

/// `POST /v4/decodetracks`: a JSON array of codes → their tracks, in order. One code that does not
/// decode fails the whole request, as in Lavalink (which answers 500; we say 400 and why).
pub(super) fn decode_tracks(body: &[u8], y: &str) -> Reply {
    let Ok(codes) = serde_json::from_slice::<Vec<String>>(body) else {
        return error(
            StatusCode::BAD_REQUEST,
            "body must be a JSON array of encoded tracks",
            y,
        );
    };
    let mut tracks = Vec::with_capacity(codes.len());
    for (i, code) in codes.iter().enumerate() {
        match track::decode(code) {
            Ok(p) => tracks.push(track::object(code, &p, &json!({}), 0)),
            Err(e) => return error(StatusCode::BAD_REQUEST, &format!("track {i}: {e}"), y),
        }
    }
    json_reply(StatusCode::OK, &Value::Array(tracks))
}

/// Logs a warning if `loadtracks` is dropped before finishing (the client closed the connection).
pub(super) struct Unfinished {
    identifier: String,
    pub(super) started: std::time::Instant,
    pub(super) done: bool,
}

impl Unfinished {
    pub(super) fn new(identifier: &str) -> Self {
        Unfinished {
            identifier: identifier.to_owned(),
            started: std::time::Instant::now(),
            done: false,
        }
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.done {
            warn!(
                identifier = %self.identifier,
                duration_ms = self.started.elapsed().as_millis() as u64,
                "loadtracks interrupted: the client did not wait for the reply"
            );
        }
    }
}

/// LavaLyrics: 200 with the lyrics, 204 when there are none.
pub(super) async fn lyrics_reply(
    finder: &crate::lyrics::Finder,
    t: &crate::track::Track,
    skip_track_source: bool,
    y: &str,
) -> Reply {
    match finder.find(t, skip_track_source).await {
        Ok(Some(l)) => json_reply(StatusCode::OK, &crate::lyrics::object(&l)),
        Ok(None) => empty(StatusCode::NO_CONTENT),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e, y),
    }
}

/// A track load for a player update, counted like `/v4/loadtracks`.
pub(super) async fn counted_load(state: &State, identifier: &str) -> LoadResult {
    let r = load_all(state.source.as_ref(), &state.sources(), identifier).await;
    state.counters.load_from(identifier, &r);
    r
}

/// Error message when a key is over its load rate.
pub(super) const RATE_LIMITED: &str = "Too many track loads for this key; try again in a moment";

/// Takes one load from the key's rate (always allowed with a password).
pub(super) fn may_load(caller: &Caller) -> bool {
    caller.as_ref().is_none_or(|p| p.take_load())
}
