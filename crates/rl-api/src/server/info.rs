//! `/v4/info`, `/health` and `/metrics`.

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use serde_json::{Value, json};

use crate::auth::Caller;
use crate::session::State;

use super::{Reply, VERSION, error, json_reply};

/// Filter names: Lavalink's, then the effects NodeLink adds under the same names (clients such as
/// lavalink-client only send a filter listed here).
pub(super) const FILTERS: [&str; 19] = [
    "volume",
    "equalizer",
    "karaoke",
    "timescale",
    "tremolo",
    "vibrato",
    "distortion",
    "rotation",
    "channelMix",
    "lowPass",
    "highPass",
    "echo",
    "reverb",
    "chorus",
    "flanger",
    "phaser",
    "compressor",
    // LavaDSPX's names (its `pluginFilters`); lavalink-client checks for them.
    "low-pass",
    "high-pass",
];

/// `sourceManagers` has `spotify` / `soundcloud` only if they are configured (lavalink-client
/// decides whether to send their URLs and searches by looking at it).
pub(super) fn info(state: &State) -> Value {
    let spotify = state.spotify.is_some();
    let soundcloud = state.soundcloud.is_some();
    let bandcamp = state.bandcamp.is_some();
    let twitch = state.twitch.is_some();
    let http = state.http.is_some();
    let deezer = state.deezer.is_some();
    let apple_music = state.apple_music.is_some();
    let lyrics = state.lyrics.is_some();
    let sponsorblock = state.sponsorblock.is_some();
    let plugins = state
        .plugins
        .as_ref()
        .map(|p| p.names())
        .unwrap_or_default();
    let mut sources = vec!["youtube"];
    if spotify {
        sources.push("spotify");
    }
    if deezer {
        sources.push("deezer");
    }
    if apple_music {
        sources.push("applemusic");
    }
    if soundcloud {
        sources.push("soundcloud");
    }
    if bandcamp {
        sources.push("bandcamp");
    }
    if twitch {
        sources.push("twitch");
    }
    if http {
        sources.push("http");
    }
    if state.local.is_some() {
        sources.push("local");
    }
    let mut sources: Vec<String> = sources.into_iter().map(str::to_owned).collect();
    sources.extend(plugins);
    // `pluginFilters["lavalink-filter-plugin"]` echo and reverb are understood; lavalink-client
    // sends them only to a server that lists the plugin.
    let version = env!("CARGO_PKG_VERSION");
    // `/v4/loadsearch` (LavaSearch) and LavaDSPX's filters are answered by RezaletLink itself.
    let mut plugin_names = vec![
        json!({"name": "lavalink-filter-plugin", "version": version}),
        json!({"name": "lavasearch-plugin", "version": version}),
        json!({"name": "lavadspx-plugin", "version": version}),
    ];
    if lyrics {
        plugin_names.push(json!({"name": "lavalyrics-plugin", "version": version}));
    }
    // lavalink-client wants LavaSrc for lyrics and for LavaSearch with LavaSrc's prefixes.
    if lyrics || spotify || deezer || apple_music {
        plugin_names.push(json!({"name": "lavasrc-plugin", "version": version}));
    }
    if sponsorblock {
        plugin_names
            .push(json!({"name": "sponsorblock-plugin", "version": env!("CARGO_PKG_VERSION")}));
    }
    json!({
        "version": {
            "semver": VERSION,
            "major": 4,
            "minor": 0,
            "patch": 0,
            "preRelease": "rezaletlink",
            "build": Value::Null,
        },
        "buildTime": 0,
        "git": {"branch": "main", "commit": "rezaletlink", "commitTime": 0},
        "jvm": "none (RezaletLink, Rust)",
        "lavaplayer": concat!("none (RezaletLink ", env!("CARGO_PKG_VERSION"), ")"),
        "sourceManagers": sources,
        "filters": FILTERS,
        // Client libraries look for these plugin names before calling the lyrics and
        // SponsorBlock endpoints (lavalink-client: a lyrics plugin and a lyrics source, the
        // SponsorBlock plugin); RezaletLink answers those endpoints itself.
        "plugins": plugin_names,
    })
}

/// `GET /health`, without a password: for load balancers and container health checks.
pub(super) fn health(state: &State) -> Reply {
    let s = state.metrics_snapshot();
    json_reply(
        StatusCode::OK,
        &json!({
            "status": "UP",
            "players": s.players,
            "playingPlayers": s.playing,
            "uptime": state.started.elapsed().as_millis() as u64,
        }),
    )
}

/// `GET /metrics` (Prometheus). Only with the server password: with per-user keys every key
/// would see the whole server's numbers.
pub(super) fn metrics(state: &State, caller: &Caller, path: &str) -> Reply {
    if caller.is_some() {
        return error(
            StatusCode::FORBIDDEN,
            "Metrics are only available with the server password",
            path,
        );
    }
    let text = crate::metrics::render(&state.counters, &state.metrics_snapshot());
    let mut r = Response::new(Full::new(Bytes::from(text)));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(crate::metrics::CONTENT_TYPE),
    );
    r
}
