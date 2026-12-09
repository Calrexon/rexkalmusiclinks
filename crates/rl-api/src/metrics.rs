//! `GET /metrics` (Prometheus text format) and the counters behind it.
//!
//! Gauges (players, memory, last-minute frames) are read when scraped; counters (`_total`) are
//! counted where things happen: track loads in `server.rs`, player events in `session.rs`.
//! The text format is written by hand (no Prometheus crate): `# HELP`, `# TYPE`, `name value`.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use rl_player::{EndReason, PlayerEvent};

use crate::loader::LoadResult;

/// `Content-Type` of the Prometheus text format.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// `loadType` values, in the order they are written.
const LOAD_TYPES: [&str; 5] = ["track", "playlist", "search", "empty", "error"];

/// Sources a load can go to (`sourceName` values), in the order they are written.
pub(crate) const SOURCES: [&str; 8] = [
    "youtube",
    "spotify",
    "deezer",
    "applemusic",
    "soundcloud",
    "bandcamp",
    "twitch",
    "http",
];

/// Counters since the server started. Shared by the server and every session.
#[derive(Default)]
pub(crate) struct Counters {
    /// Track loads (`/v4/loadtracks` and `identifier` in a player update), by `LOAD_TYPES`.
    loads: [AtomicU64; 5],
    /// The same loads by the source they went to, by `SOURCES`.
    source_loads: [AtomicU64; SOURCES.len()],
    tracks_started: AtomicU64,
    /// Tracks that ended with `loadFailed` (no playable audio URL, the stream never started).
    tracks_load_failed: AtomicU64,
    track_exceptions: AtomicU64,
    tracks_stuck: AtomicU64,
    /// Voice connections that closed: `[by us, by Discord]`.
    voice_closed: [AtomicU64; 2],
    /// `/v4/loadtracks` answered from the short-lived load cache.
    load_cache_hits: AtomicU64,
    /// Client WebSocket queues, by [`WsCount`].
    ws: [AtomicU64; 5],
}

/// What happened to a client WebSocket's messages ([`Counters::ws`]).
#[derive(Clone, Copy)]
pub(crate) enum WsCount {
    /// A socket's queue filled up (the client did not keep up) and it was let go.
    QueueFull = 0,
    /// A send did not finish within the send timeout; the connection ended.
    SendTimeout = 1,
    /// Held events dropped, oldest first, past the resume limit.
    EventsDropped = 2,
    /// Messages put back for the next connection because their send was not confirmed (the
    /// client may see these twice).
    Requeued = 3,
    /// Messages a client WebSocket took (the send finished; the client may still not have read
    /// them if its connection is cut).
    Sent = 4,
}

const WS_COUNTS: [(&str, &str); 5] = [
    (
        "rezaletlink_ws_queue_full_total",
        "Client WebSockets let go because their queue filled up (the client did not keep up).",
    ),
    (
        "rezaletlink_ws_send_timeouts_total",
        "Client WebSocket sends that did not finish within the send timeout (the connection ended).",
    ),
    (
        "rezaletlink_ws_events_dropped_total",
        "Events held for resuming that were dropped, oldest first, past the limit.",
    ),
    (
        "rezaletlink_ws_requeued_total",
        "Messages put back for the next connection because their send was not confirmed (may arrive twice).",
    ),
    (
        "rezaletlink_ws_sent_total",
        "Messages written to client WebSockets (the send finished).",
    ),
];

impl Counters {
    /// A load of `identifier` (its source from [`crate::loader::source_of`]).
    pub fn load_from(&self, identifier: &str, result: &LoadResult) {
        let source = crate::loader::source_of(identifier);
        if let Some(i) = SOURCES.iter().position(|s| *s == source) {
            self.source_loads[i].fetch_add(1, Ordering::Relaxed);
        }
        self.load(result);
    }

    pub fn ws(&self, what: WsCount, n: u64) {
        if n > 0 {
            self.ws[what as usize].fetch_add(n, Ordering::Relaxed);
        }
    }

    pub fn load_cache_hit(&self) {
        self.load_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn load(&self, result: &LoadResult) {
        let i = match result {
            LoadResult::Track(_) => 0,
            LoadResult::Playlist(_) => 1,
            LoadResult::Search(_) => 2,
            LoadResult::Empty => 3,
            LoadResult::Error(_) => 4,
        };
        self.loads[i].fetch_add(1, Ordering::Relaxed);
    }

    pub fn event(&self, event: &PlayerEvent) {
        let counter = match event {
            PlayerEvent::TrackStarted => &self.tracks_started,
            PlayerEvent::TrackEnded(EndReason::LoadFailed) => &self.tracks_load_failed,
            PlayerEvent::TrackException { .. } => &self.track_exceptions,
            PlayerEvent::TrackStuck { .. } => &self.tracks_stuck,
            PlayerEvent::VoiceClosed { by_remote, .. } => &self.voice_closed[*by_remote as usize],
            PlayerEvent::TrackEnded(_) | PlayerEvent::Connected => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl Counters {
    /// For the hosted service's node report (cumulative since the server started).
    pub fn json(&self) -> serde_json::Value {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let loads: serde_json::Map<String, serde_json::Value> = LOAD_TYPES
            .iter()
            .zip(&self.loads)
            .map(|(k, n)| ((*k).to_owned(), get(n).into()))
            .collect();
        serde_json::json!({
            "loads": loads,
            "sourceLoads": SOURCES
                .iter()
                .zip(&self.source_loads)
                .map(|(k, n)| ((*k).to_owned(), get(n).into()))
                .collect::<serde_json::Map<String, serde_json::Value>>(),
            "loadCacheHits": get(&self.load_cache_hits),
            "sourceRecoveries": rl_youtube::source::recoveries()
                .iter()
                .map(|(r, n)| (r.name().to_owned(), (*n).into()))
                .collect::<serde_json::Map<String, serde_json::Value>>(),
            "tracksStarted": get(&self.tracks_started),
            "tracksLoadFailed": get(&self.tracks_load_failed),
            "trackExceptions": get(&self.track_exceptions),
            "tracksStuck": get(&self.tracks_stuck),
            "voiceClosed": {"local": get(&self.voice_closed[0]), "remote": get(&self.voice_closed[1])},
            "ws": {
                "queueFull": get(&self.ws[0]),
                "sendTimeouts": get(&self.ws[1]),
                "eventsDropped": get(&self.ws[2]),
                "requeued": get(&self.ws[3]),
                "sent": get(&self.ws[4]),
            },
        })
    }
}

/// Values read at scrape time.
pub(crate) struct Snapshot {
    pub sessions: usize,
    pub players: usize,
    pub playing: usize,
    pub uptime_s: f64,
    /// Working set / resident memory, bytes.
    pub memory_used: u64,
    /// Committed private memory, bytes.
    pub memory_allocated: u64,
    /// CPU time of the process since it started; `None` where it cannot be read.
    pub cpu_seconds: Option<f64>,
    /// Sums over playing players of the last full minute: `(sent, nulled, deficit)`.
    pub frames: (u64, u64, i64),
    /// Client WebSocket messages now: queued on connected sockets (total, the longest queue),
    /// and events held for sessions waiting to be resumed.
    pub ws_queued: (usize, usize),
    pub ws_held: usize,
}

struct Out(String);

impl Out {
    fn head(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    fn value(&mut self, name: &str, labels: &str, v: impl std::fmt::Display) {
        let _ = writeln!(self.0, "{name}{labels} {v}");
    }

    fn one(&mut self, name: &str, kind: &str, help: &str, v: impl std::fmt::Display) {
        self.head(name, kind, help);
        self.value(name, "", v);
    }
}

pub(crate) fn render(c: &Counters, s: &Snapshot) -> String {
    let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let mut o = Out(String::with_capacity(4096));
    o.head("rezaletlink_info", "gauge", "RezaletLink version.");
    o.value(
        "rezaletlink_info",
        &format!("{{version=\"{}\"}}", env!("CARGO_PKG_VERSION")),
        1,
    );
    o.one(
        "rezaletlink_uptime_seconds",
        "gauge",
        "Seconds since the server started.",
        format!("{:.3}", s.uptime_s),
    );
    o.one(
        "rezaletlink_sessions",
        "gauge",
        "Client sessions (WebSocket connections, resumable ones included).",
        s.sessions,
    );
    o.one("rezaletlink_players", "gauge", "Players.", s.players);
    o.one(
        "rezaletlink_playing_players",
        "gauge",
        "Players that are playing a track (not paused).",
        s.playing,
    );
    o.one(
        "rezaletlink_memory_used_bytes",
        "gauge",
        "Memory in use by the process (working set / resident).",
        s.memory_used,
    );
    o.one(
        "rezaletlink_memory_allocated_bytes",
        "gauge",
        "Memory committed by the process.",
        s.memory_allocated,
    );
    if let Some(cpu) = s.cpu_seconds {
        o.one(
            "process_cpu_seconds_total",
            "counter",
            "Total user and system CPU time spent in seconds.",
            format!("{cpu:.3}"),
        );
    }
    o.head(
        "rezaletlink_track_loads_total",
        "counter",
        "Track loads (loadtracks and identifier in a player update), by loadType.",
    );
    for (name, n) in LOAD_TYPES.iter().zip(&c.loads) {
        o.value(
            "rezaletlink_track_loads_total",
            &format!("{{result=\"{name}\"}}"),
            get(n),
        );
    }
    o.head(
        "rezaletlink_source_loads_total",
        "counter",
        "Track loads by the source they went to (youtube also counts unrecognized identifiers).",
    );
    for (name, n) in SOURCES.iter().zip(&c.source_loads) {
        o.value(
            "rezaletlink_source_loads_total",
            &format!("{{source=\"{name}\"}}"),
            get(n),
        );
    }
    o.head(
        "rezaletlink_source_recoveries_total",
        "counter",
        "Audio urls resolved again mid-track so the download could go on, by reason (expired: 403, gone: 404/410, failed: still failing after the download retries).",
    );
    for (r, n) in rl_youtube::source::recoveries() {
        o.value(
            "rezaletlink_source_recoveries_total",
            &format!("{{reason=\"{}\"}}", r.name()),
            n,
        );
    }
    o.one(
        "rezaletlink_load_cache_hits_total",
        "counter",
        "loadtracks answered from the short-lived load cache (or an identical load already running).",
        get(&c.load_cache_hits),
    );
    o.one(
        "rezaletlink_tracks_started_total",
        "counter",
        "Tracks that started playing.",
        get(&c.tracks_started),
    );
    o.one(
        "rezaletlink_tracks_load_failed_total",
        "counter",
        "Tracks that ended with loadFailed: no playable audio, or the stream never started.",
        get(&c.tracks_load_failed),
    );
    o.one(
        "rezaletlink_track_exceptions_total",
        "counter",
        "TrackExceptionEvents: a track failed while playing.",
        get(&c.track_exceptions),
    );
    o.one(
        "rezaletlink_tracks_stuck_total",
        "counter",
        "TrackStuckEvents: no audio for the stuck threshold.",
        get(&c.tracks_stuck),
    );
    o.head(
        "rezaletlink_voice_closed_total",
        "counter",
        "Discord voice connections that closed (WebSocketClosedEvent); by_remote=\"true\": closed by Discord.",
    );
    for (remote, n) in ["false", "true"].iter().zip(&c.voice_closed) {
        o.value(
            "rezaletlink_voice_closed_total",
            &format!("{{by_remote=\"{remote}\"}}"),
            get(n),
        );
    }
    let (sent, nulled, deficit) = s.frames;
    o.one(
        "rezaletlink_frames_sent",
        "gauge",
        "Audio frames sent in the last full minute, summed over playing players (frameStats).",
        sent,
    );
    o.one(
        "rezaletlink_frames_nulled",
        "gauge",
        "Silence frames sent in place of audio in the last full minute, summed over playing players.",
        nulled,
    );
    o.one(
        "rezaletlink_frames_deficit",
        "gauge",
        "Frames missing in the last full minute (expected minus sent and nulled), summed over playing players.",
        deficit,
    );
    o.one(
        "rezaletlink_ws_queued",
        "gauge",
        "Messages waiting in connected client WebSockets' queues.",
        s.ws_queued.0,
    );
    o.one(
        "rezaletlink_ws_queue_longest",
        "gauge",
        "The longest client WebSocket queue now.",
        s.ws_queued.1,
    );
    o.one(
        "rezaletlink_ws_held_events",
        "gauge",
        "Events held for sessions waiting to be resumed.",
        s.ws_held,
    );
    for ((name, help), n) in WS_COUNTS.iter().zip(&c.ws) {
        o.one(name, "counter", help, get(n));
    }
    o.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            sessions: 1,
            players: 2,
            playing: 1,
            uptime_s: 12.5,
            memory_used: 1000,
            memory_allocated: 2000,
            cpu_seconds: Some(0.25),
            frames: (3000, 0, 0),
            ws_queued: (7, 5),
            ws_held: 3,
        }
    }

    #[test]
    fn counts_and_format() {
        let c = Counters::default();
        c.load(&LoadResult::Error("x".into()));
        c.load_from("scsearch:lofi", &LoadResult::Empty);
        c.event(&PlayerEvent::TrackStarted);
        c.event(&PlayerEvent::TrackEnded(EndReason::LoadFailed));
        c.event(&PlayerEvent::TrackEnded(EndReason::Finished));
        c.event(&PlayerEvent::VoiceClosed {
            code: 4014,
            reason: String::new(),
            by_remote: true,
        });
        c.ws(WsCount::QueueFull, 1);
        c.ws(WsCount::EventsDropped, 4);
        c.ws(WsCount::Sent, 9);
        let t = render(&c, &snapshot());
        for line in [
            "rezaletlink_players 2",
            "rezaletlink_playing_players 1",
            "rezaletlink_track_loads_total{result=\"error\"} 1",
            "rezaletlink_track_loads_total{result=\"empty\"} 1",
            "rezaletlink_track_loads_total{result=\"track\"} 0",
            "rezaletlink_source_loads_total{source=\"soundcloud\"} 1",
            "rezaletlink_source_loads_total{source=\"twitch\"} 0",
            "rezaletlink_tracks_started_total 1",
            "rezaletlink_tracks_load_failed_total 1",
            "rezaletlink_voice_closed_total{by_remote=\"true\"} 1",
            "rezaletlink_voice_closed_total{by_remote=\"false\"} 0",
            "rezaletlink_frames_sent 3000",
            "process_cpu_seconds_total 0.250",
            "rezaletlink_ws_queued 7",
            "rezaletlink_ws_queue_longest 5",
            "rezaletlink_ws_held_events 3",
            "rezaletlink_ws_queue_full_total 1",
            "rezaletlink_ws_send_timeouts_total 0",
            "rezaletlink_ws_events_dropped_total 4",
            "rezaletlink_ws_requeued_total 0",
            "rezaletlink_ws_sent_total 9",
        ] {
            assert!(t.lines().any(|l| l == line), "missing {line:?} in\n{t}");
        }
        // Every sample line belongs to a family declared with HELP and TYPE just before.
        let mut declared = Vec::new();
        for l in t.lines() {
            if let Some(rest) = l.strip_prefix("# TYPE ") {
                declared.push(rest.split(' ').next().unwrap().to_owned());
            } else if !l.starts_with('#') {
                let name = l.split(['{', ' ']).next().unwrap();
                assert_eq!(declared.last().map(String::as_str), Some(name), "{l}");
            }
        }
        assert!(t.ends_with('\n'));
    }

    #[test]
    fn no_cpu_line_when_unknown() {
        let mut s = snapshot();
        s.cpu_seconds = None;
        assert!(!render(&Counters::default(), &s).contains("process_cpu_seconds_total"));
    }
}
