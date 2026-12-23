//! Fake engine and fake YouTube source: for testing the server without audio or internet.
//!
//! The fake engine follows the `Engine` contract: `play` while something is playing first sends
//! `TrackEnded(Replaced)`, then `TrackStarted` at once if voice is connected (otherwise when the
//! voice info arrives); `stop` → `Stopped`; `close` → `Cleanup` if playing,
//! `VoiceClosed{1000, "", false}` if connected, then the channel closes.
//! Tests inject events through `FakePlayer` (track finished, error, stuck, 4006…).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use rl_player::{EndReason, FrameStats, PlayerEvent, PlayerState, TrackSource, VoiceInfo};
use rl_youtube::youtube::{Playlist, Track};
use tokio::sync::mpsc::UnboundedSender;

use crate::engine::{Engine, PlayerFactory};
use crate::loader::{BoxFuture, Source};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|z| z.into_inner())
}

#[derive(Debug, Default)]
struct FakeState {
    connected: bool,
    track: Option<String>,
    started: bool,
    paused: bool,
    volume: u16,
    position_ms: u64,
    /// `PlayerState::source_ms` when it differs from the position (timescale); reset by
    /// play and seek.
    source_ms: Option<u64>,
    frames: Option<FrameStats>,
}

/// The test side of a fake player.
pub struct FakePlayer {
    pub guild: u64,
    pub user: u64,
    events: Mutex<Option<UnboundedSender<PlayerEvent>>>,
    state: Mutex<FakeState>,
    commands: Mutex<Vec<String>>,
}

impl FakePlayer {
    fn emit(&self, e: PlayerEvent) {
        if let Some(tx) = lock(&self.events).as_ref() {
            let _ = tx.send(e);
        }
    }

    fn record(&self, k: String) {
        lock(&self.commands).push(k);
    }

    /// The commands received so far (`play:<id>@<ms>`, `stop`, `volume:<n>`…).
    pub fn commands(&self) -> Vec<String> {
        lock(&self.commands).clone()
    }

    /// Id of the playing track.
    pub fn track(&self) -> Option<String> {
        lock(&self.state).track.clone()
    }

    /// The track ended on its own (`finished`).
    pub fn finish(&self) {
        if lock(&self.state).track.take().is_some() {
            self.emit(PlayerEvent::TrackEnded(EndReason::Finished));
        }
    }

    /// An error while playing, then `TrackEnded(LoadFailed)`.
    pub fn fail(&self, message: &str) {
        if lock(&self.state).track.take().is_some() {
            self.emit(PlayerEvent::TrackException {
                message: message.to_owned(),
                severity: "fault",
                cause: message.to_owned(),
            });
            self.emit(PlayerEvent::TrackEnded(EndReason::LoadFailed));
        }
    }

    /// Send any event as is.
    pub fn event(&self, e: PlayerEvent) {
        if let PlayerEvent::VoiceClosed { .. } = e {
            lock(&self.state).connected = false;
        }
        self.emit(e);
    }

    pub fn set_frame_stats(&self, k: Option<FrameStats>) {
        lock(&self.state).frames = k;
    }

    pub fn set_position(&self, ms: u64) {
        lock(&self.state).position_ms = ms;
    }

    /// How far into the source it is, apart from the position (as with timescale).
    pub fn set_source_position(&self, ms: u64) {
        lock(&self.state).source_ms = Some(ms);
    }

    /// Whether the engine was closed (the event channel dropped).
    pub fn is_closed(&self) -> bool {
        lock(&self.events).is_none()
    }
}

struct FakeEngine(Arc<FakePlayer>);

impl Engine for FakeEngine {
    fn voice_info(&self, info: VoiceInfo, channel: Option<u64>) {
        let p = &self.0;
        p.record(format!("voice_info:{}", info.session_id));
        if let Some(k) = channel {
            p.record(format!("channel:{k}"));
        }
        let start = {
            let mut s = lock(&p.state);
            s.connected = true;
            let start = s.track.is_some() && !s.started;
            s.started |= start;
            start
        };
        p.emit(PlayerEvent::Connected);
        if start {
            p.emit(PlayerEvent::TrackStarted);
        }
    }

    fn play_after(&self, source: TrackSource, position_ms: u64, delay: std::time::Duration) {
        if !delay.is_zero() {
            self.0.record(format!("delay:{}", delay.as_millis()));
        }
        self.play(source, position_ms);
    }

    fn play(&self, source: TrackSource, position_ms: u64) {
        let p = &self.0;
        let id = match source {
            TrackSource::YouTube { id } => id,
            TrackSource::Url { url, .. } => url,
            TrackSource::Spotify { id, .. } => format!("spotify:{id}"),
            TrackSource::Deezer { id, .. } => format!("deezer:{id}"),
            TrackSource::AppleMusic { id, .. } => format!("applemusic:{id}"),
            TrackSource::SoundCloud { url }
            | TrackSource::Bandcamp { url }
            | TrackSource::Twitch { url }
            | TrackSource::Http { url }
            | TrackSource::Local { path: url }
            | TrackSource::Plugin { url, .. } => url,
        };
        p.record(format!("play:{id}@{position_ms}"));
        let (previous, start) = {
            let mut s = lock(&p.state);
            let previous = s.track.replace(id).is_some();
            s.position_ms = position_ms;
            s.source_ms = None;
            s.started = s.connected;
            (previous, s.connected)
        };
        if previous {
            p.emit(PlayerEvent::TrackEnded(EndReason::Replaced));
        }
        if start {
            p.emit(PlayerEvent::TrackStarted);
        }
    }

    fn stop(&self) {
        let p = &self.0;
        p.record("stop".into());
        if lock(&p.state).track.take().is_some() {
            p.emit(PlayerEvent::TrackEnded(EndReason::Stopped));
        }
    }

    fn pause(&self, pause: bool) {
        self.0.record(format!("pause:{pause}"));
        lock(&self.0.state).paused = pause;
    }

    fn volume(&self, level: u16) {
        self.0.record(format!("volume:{level}"));
        lock(&self.0.state).volume = level;
    }

    fn seek(&self, position_ms: u64) {
        self.0.record(format!("seek:{position_ms}"));
        let mut s = lock(&self.0.state);
        s.position_ms = position_ms;
        s.source_ms = None;
    }

    fn filters(&self, filters: serde_json::Value) {
        self.0.record(format!("filters:{filters}"));
    }

    fn state(&self) -> PlayerState {
        let s = lock(&self.0.state);
        PlayerState {
            position_ms: s.position_ms,
            source_ms: s.source_ms.unwrap_or(s.position_ms),
            connected: s.connected,
            ping_ms: if s.connected { 12 } else { -1 },
            has_track: s.track.is_some(),
            paused: s.paused,
            volume: s.volume,
        }
    }

    fn frame_stats(&self) -> Option<FrameStats> {
        lock(&self.0.state).frames
    }

    fn close(self: Box<Self>) {
        let p = &self.0;
        p.record("close".into());
        let (track, connected) = {
            let mut s = lock(&p.state);
            let t = s.track.take().is_some();
            (t, std::mem::take(&mut s.connected))
        };
        if track {
            p.emit(PlayerEvent::TrackEnded(EndReason::Cleanup));
        }
        if connected {
            p.emit(PlayerEvent::VoiceClosed {
                code: 1000,
                reason: String::new(),
                by_remote: false,
            });
        }
        lock(&p.events).take();
    }
}

/// Fake engine factory; exposes the created players to tests.
#[derive(Default, Clone)]
pub struct FakeFactory {
    players: Arc<Mutex<HashMap<u64, Arc<FakePlayer>>>>,
}

impl FakeFactory {
    pub fn new() -> Self {
        Self::default()
    }

    /// The player most recently created for this guild.
    pub fn player(&self, guild: u64) -> Option<Arc<FakePlayer>> {
        lock(&self.players).get(&guild).cloned()
    }
}

impl PlayerFactory for FakeFactory {
    fn create(
        &self,
        guild_id: u64,
        user: u64,
        events: UnboundedSender<PlayerEvent>,
    ) -> Box<dyn Engine> {
        let p = Arc::new(FakePlayer {
            guild: guild_id,
            user,
            events: Mutex::new(Some(events)),
            state: Mutex::new(FakeState {
                volume: 100,
                ..Default::default()
            }),
            commands: Mutex::new(Vec::new()),
        });
        lock(&self.players).insert(guild_id, p.clone());
        Box::new(FakeEngine(p))
    }
}

/// A YouTube source answering from a fixed catalog.
pub struct FakeSource {
    pub tracks: Vec<Track>,
    /// Ids passed to [`Source::prefetch`] (YouTube) and [`Source::prefetch_match`]
    /// (`spotify:<id>`), in order; [`Source::prepare`] and [`Source::prepare_match`] too.
    pub prefetched: std::sync::Mutex<Vec<String>>,
    /// Of those, the ones that were prepared to play later ([`Source::prepare`],
    /// [`Source::prepare_match`]), in order.
    pub prepared: std::sync::Mutex<Vec<String>>,
    /// The match queries passed to [`Source::prefetch_match`], in order.
    pub prefetched_queries: std::sync::Mutex<Vec<rl_sources::SpotifyTrack>>,
}

impl FakeSource {
    pub fn new(tracks: Vec<Track>) -> Self {
        FakeSource {
            tracks,
            prefetched: Default::default(),
            prepared: Default::default(),
            prefetched_queries: Default::default(),
        }
    }

    /// A test track (artwork is YouTube's default).
    pub fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            author: "Fake Artist".into(),
            duration_ms: 180_000,
            live: false,
            artwork_url: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
        }
    }

    /// Tracks whose title contains the query; the query `"error"` fails.
    fn find(&self, query: &str) -> Result<Vec<Track>, String> {
        if query == "error" {
            return Err("search failed (fake)".into());
        }
        let q = query.to_lowercase();
        Ok(self
            .tracks
            .iter()
            .filter(|p| p.title.to_lowercase().contains(&q))
            .cloned()
            .collect())
    }
}

impl Source for FakeSource {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>> {
        Box::pin(async move { self.find(query) })
    }

    fn music_search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>> {
        Box::pin(async move { self.find(query) })
    }

    fn video<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Track, String>> {
        Box::pin(async move {
            self.tracks
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or_else(|| format!("video unavailable: {id}"))
        })
    }

    fn prefetch(&self, id: &str) {
        self.prefetched.lock().unwrap().push(id.to_owned());
    }

    fn prefetch_match(&self, t: &rl_sources::SpotifyTrack) {
        self.prefetched_queries.lock().unwrap().push(t.clone());
        self.prefetched
            .lock()
            .unwrap()
            .push(format!("spotify:{}", t.id));
    }

    fn prepare(&self, id: &str) {
        self.prepared.lock().unwrap().push(id.to_owned());
        self.prefetch(id);
    }

    fn prepare_match(&self, t: &rl_sources::SpotifyTrack) {
        self.prepared
            .lock()
            .unwrap()
            .push(format!("spotify:{}", t.id));
        self.prefetch_match(t);
    }

    /// `PL…` and `RD…` playlists are the whole catalog; anything else fails.
    fn playlist<'a>(
        &'a self,
        playlist: &'a str,
        video: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Playlist, String>> {
        Box::pin(async move {
            if !(playlist.starts_with("PL") || playlist.starts_with("RD")) {
                return Err(format!("playlist unavailable: {playlist}"));
            }
            Ok(Playlist {
                name: format!("Playlist {playlist}"),
                tracks: self.tracks.clone(),
                selected: video.and_then(|v| self.tracks.iter().position(|p| p.id == v)),
            })
        })
    }
}
