//! Audio engine (M7): a **player** for one guild. Voice gateway + DAVE + RTP/transport
//! encryption + sender thread + playback (source, pause, seek, volume).
//!
//! The Lavalink v4 layer (`rl-api`) uses this interface; the main gateway, token and Identify are
//! not here (the bot supplies voice info via the `voice` PATCH). The DAVE user id comes from the
//! WS `User-Id` header.
//!
//! Core rule: **the voice connection is independent of playback.** New `voice_info` (e.g. when the
//! bot restarts and its Discord session is renewed; the old connection closes with 4006) rebuilds
//! the voice gateway, DAVE and the sender; the playing track continues from the same position.

use std::sync::Arc;

use tokio::sync::mpsc;

mod connection;
mod engine;
pub mod metrics;
#[cfg(all(test, feature = "packet-gain"))]
mod packet_scenarios;
pub mod playback;
mod resolve;
mod task;

pub use rl_voice::VoiceInfo;

/// Whether a voice connection that Discord closed with `code` stays closed until the bot sends new
/// voice info: the engine opens it again by itself only after 4015, an undocumented code or a drop
/// without a code.
pub fn waits_for_new_voice(code: u16) -> bool {
    use rl_voice::close_code::{Action, interpret};
    !matches!(interpret(code).1, Action::Resume | Action::Unknown)
}

use engine::InternalSource;
use task::{Command, SharedState, Task};

/// Resources shared across the whole engine.
#[derive(Clone)]
pub struct Shared {
    /// YouTube client (resolving audio URLs and refreshing expired ones).
    pub youtube: rl_youtube::youtube::YouTube,
    /// Send queue depth (M4: 15 frames).
    pub queue_depth: usize,
    /// Spotify → YouTube matching cache (shared by all players).
    pub matcher: Arc<rl_sources::Matcher>,
    /// Turn loud YouTube tracks down to YouTube's reference level (`loudnessDb`). Off by default:
    /// a normalized track is re-encoded instead of passed through (CPU per player).
    pub loudness_normalization: bool,
    /// SoundCloud client (playing SoundCloud tracks); `None`: SoundCloud is off.
    pub soundcloud: Option<Arc<rl_sources::SoundCloud>>,
    /// Bandcamp client (playing Bandcamp tracks); `None`: Bandcamp is off.
    pub bandcamp: Option<Arc<rl_sources::Bandcamp>>,
    /// Twitch client (playing live Twitch channels); `None`: Twitch is off.
    pub twitch: Option<Arc<rl_sources::Twitch>>,
    /// Deezer client (reading a missing ISRC before matching); `None`: Deezer is off.
    pub deezer: Option<Arc<rl_sources::Deezer>>,
    /// Downloader for plain HTTP audio (guarded against private addresses unless allowed);
    /// `None`: the HTTP source is off.
    pub http: Option<rl_youtube::download::Downloader>,
    /// Downloader of local files in one folder (Lavalink's `local` source); `None`: off.
    pub local: Option<rl_youtube::download::Downloader>,
    /// Source plugins that resolve their tracks when they play; `None`: no plugins.
    pub plugins: Option<Arc<dyn PluginResolver>>,
    /// Voice endpoints and voice servers may be local or private (`rl_voice::Config`): the
    /// load test's fake Discord only, never a server's bots.
    pub voice_allow_private: bool,
}

impl Shared {
    /// With an empty matching cache.
    pub fn new(youtube: rl_youtube::youtube::YouTube, queue_depth: usize) -> Self {
        Shared {
            youtube,
            queue_depth,
            matcher: Arc::new(rl_sources::Matcher::new()),
            loudness_normalization: false,
            soundcloud: None,
            bandcamp: None,
            twitch: None,
            http: None,
            local: None,
            plugins: None,
            deezer: None,
            voice_allow_private: false,
        }
    }

    pub fn with_plugins(mut self, plugins: Option<Arc<dyn PluginResolver>>) -> Self {
        self.plugins = plugins;
        self
    }

    pub fn with_deezer(mut self, deezer: Option<Arc<rl_sources::Deezer>>) -> Self {
        self.deezer = deezer;
        self
    }

    pub fn with_http(mut self, http: Option<rl_youtube::download::Downloader>) -> Self {
        self.http = http;
        self
    }

    pub fn with_local(mut self, local: Option<rl_youtube::download::Downloader>) -> Self {
        self.local = local;
        self
    }

    pub fn with_twitch(mut self, twitch: Option<Arc<rl_sources::Twitch>>) -> Self {
        self.twitch = twitch;
        self
    }

    pub fn with_bandcamp(mut self, bandcamp: Option<Arc<rl_sources::Bandcamp>>) -> Self {
        self.bandcamp = bandcamp;
        self
    }

    pub fn with_soundcloud(mut self, soundcloud: Option<Arc<rl_sources::SoundCloud>>) -> Self {
        self.soundcloud = soundcloud;
        self
    }

    pub fn with_loudness_normalization(mut self, on: bool) -> Self {
        self.loudness_normalization = on;
        self
    }

    /// For a fake Discord on this machine ([`Shared::voice_allow_private`]).
    pub fn with_voice_allow_private(mut self, on: bool) -> Self {
        self.voice_allow_private = on;
        self
    }
}

/// Source of the track to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackSource {
    /// YouTube video id (11 characters); the URL is resolved inside the engine (VISIONOS → ...
    /// order).
    YouTube { id: String },
    /// Direct audio URL (testing / local file server).
    Url { url: String, mp4: bool },
    /// Spotify track: matched to YouTube inside the engine before playing (like LavaSrc, first
    /// ISRC, then a "title artist" search; see `rl_sources::matching`). If it cannot be matched,
    /// the usual `TrackException` + `TrackEnded(LoadFailed)`.
    Spotify {
        id: String,
        title: String,
        author: String,
        duration_ms: u64,
        isrc: Option<String>,
    },
    /// Deezer track: matched to YouTube like a Spotify track (album tracks come without an
    /// ISRC: it is read from Deezer first, when Deezer is on).
    Deezer {
        id: String,
        title: String,
        author: String,
        duration_ms: u64,
        isrc: Option<String>,
    },
    /// Apple Music song: matched to YouTube by title, artist and length (the iTunes API has no
    /// ISRC), under its own match cache key.
    AppleMusic {
        id: String,
        title: String,
        author: String,
        duration_ms: u64,
    },
    /// SoundCloud track (its permalink): resolved to its HLS AAC stream when playing.
    SoundCloud { url: String },
    /// Bandcamp track (its page): resolved to its MP3 when playing.
    Bandcamp { url: String },
    /// Live Twitch channel: the `audio_only` variant of its live HLS stream.
    Twitch { url: String },
    /// A plain HTTP audio file or internet radio stream (Lavalink's `http` source): probed again
    /// when playing ([`rl_youtube::direct`]).
    Http { url: String },
    /// A local audio file (Lavalink's `local` source), by its path; only inside the configured
    /// folder.
    Local { path: String },
    /// A source plugin's track (interface 1.1 `resolver`): its token `url` is handed to the
    /// plugin when it starts, and again when the audio the plugin gave expires.
    Plugin { plugin: String, url: String },
}

/// Where a plugin says a track's audio is ([`PluginResolver`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginAudio {
    /// An http(s) url, played by the HTTP source (guarded like any HTTP track).
    Url(String),
    /// A YouTube video id.
    YouTube(String),
}

/// Source plugins that resolve their tracks when they play (the `plugins` build; implemented
/// outside this crate so the engine does not depend on the plugin runtime).
pub trait PluginResolver: Send + Sync + 'static {
    /// The audio of plugin `plugin`'s track whose token is `url`.
    fn resolve<'a>(
        &'a self,
        plugin: &'a str,
        url: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<PluginAudio, String>> + Send + 'a>>;
}

/// Why the track ended (Lavalink `TrackEndEvent.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Played to the end.
    Finished,
    /// Could not be loaded (URL not resolved, stream never started).
    LoadFailed,
    /// Cut off by `stop`.
    Stopped,
    /// A new track was started.
    Replaced,
    /// The player was closed.
    Cleanup,
}

/// Events the player emits.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    /// The track started playing (the first audio frame entered the queue).
    TrackStarted,
    TrackEnded(EndReason),
    /// Error while playing (e.g. the download broke and could not be recovered). Followed by
    /// `TrackEnded(LoadFailed)`.
    TrackException {
        message: String,
        severity: &'static str,
        /// Lavalink's `exception.cause`: the details for the server's owner.
        cause: String,
    },
    /// No audio frame could be produced for a long time.
    TrackStuck {
        threshold_ms: u64,
    },
    /// The voice gateway closed (Discord code as is; Lavalink `WebSocketClosedEvent`).
    VoiceClosed {
        code: u16,
        reason: String,
        by_remote: bool,
    },
    /// The voice connection is up (UDP + transport key ready).
    Connected,
}

/// Current state (for Lavalink `playerUpdate.state` and the player object).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlayerState {
    /// Position of the playing track (ms), by Lavalink's definition: with timescale it counts
    /// the audio given out, not the source time.
    pub position_ms: u64,
    /// How far into the source the playing track is (ms): with timescale this is not
    /// `position_ms` (see [`playback::Playback::source_ms`]). For the time left of a track.
    pub source_ms: u64,
    /// Whether the voice connection is up.
    pub connected: bool,
    /// Voice gateway round-trip time (ms); -1 if unknown.
    pub ping_ms: i64,
    /// Whether a track is loaded (playing or paused).
    pub has_track: bool,
    pub paused: bool,
    /// 0–1000 (100 = unchanged).
    pub volume: u16,
}

/// Frame stats of the last full minute (Lavalink `frameStats` meaning).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameStats {
    pub sent: u64,
    pub nulled: u64,
    pub deficit: i64,
}

/// A guild's player. Commands are queued without waiting; events arrive on the `events` channel.
///
/// A tokio task runs behind it (playback state + the current voice connection). If the handle is
/// dropped (without calling `close`), the task shuts down as if `close` had been called.
pub struct Player {
    commands: mpsc::UnboundedSender<Command>,
    shared: Arc<SharedState>,
}

impl Player {
    /// Sets up the player and starts the background task. `user`: the bot's id (DAVE).
    ///
    /// Must be called from inside a tokio runtime (`tokio::spawn`); panics outside one.
    pub fn new(
        guild_id: u64,
        user: u64,
        shared: Shared,
        events: tokio::sync::mpsc::UnboundedSender<PlayerEvent>,
    ) -> Self {
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let state = Arc::new(SharedState::default());
        let task = Task::new(shared, events, state.clone(), internal_tx);
        let span = tracing::info_span!("player", guild = guild_id, bot = user);
        tokio::spawn(tracing::Instrument::instrument(
            task.run(commands_rx, internal_rx),
            span,
        ));
        Player {
            commands,
            shared: state,
        }
    }

    fn send(&self, c: Command) {
        let _ = self.commands.send(c);
    }

    /// (Re)establish the voice connection. The playing track does not stop.
    ///
    /// The DAVE group id is the voice channel id: if it was not given earlier with
    /// [`Player::voice_info_with_channel`], 0 is used (a warning is logged).
    pub fn voice_info(&self, info: VoiceInfo) {
        self.voice_info_with_channel(info, None);
    }

    /// [`Player::voice_info`] + voice channel id (Lavalink `voice.channelId`; DAVE group id).
    /// `None`: the previously given channel is used.
    pub fn voice_info_with_channel(&self, info: VoiceInfo, channel: Option<u64>) {
        self.send(Command::VoiceInfo { info, channel });
    }

    /// Highest DAVE version announced in Identify to the voice gateway (default 1; 0 = no DAVE,
    /// for testing only). Takes effect from the next `voice_info`.
    pub fn dave_version(&self, version: u8) {
        self.send(Command::DaveVersion(version));
    }

    /// Play the track from `position_ms`. If something is playing, first `TrackEnded(Replaced)`.
    pub fn play(&self, source: TrackSource, position_ms: u64) {
        self.play_after(source, position_ms, std::time::Duration::ZERO);
    }

    /// Like [`Player::play`], but the track is looked up only after `delay`: players brought back
    /// after a restart start one after another instead of asking YouTube all at once.
    pub fn play_after(&self, source: TrackSource, position_ms: u64, delay: std::time::Duration) {
        self.send(Command::Play {
            source: InternalSource::External(source),
            position_ms,
            delay,
        });
    }

    /// Play in-memory 20 ms Opus packets (e.g. an Ogg Opus file) from `position_ms`; for test
    /// tools. Events are the same as `play`.
    pub fn play_packets(&self, packets: Vec<Vec<u8>>, position_ms: u64) {
        self.send(Command::Play {
            source: InternalSource::Packets(packets),
            position_ms,
            delay: std::time::Duration::ZERO,
        });
    }

    /// Cut off what is playing: `TrackEnded(Stopped)` (no event if nothing is playing).
    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn pause(&self, pause: bool) {
        self.send(Command::Pause(pause));
    }

    /// 0–1000.
    pub fn volume(&self, level: u16) {
        self.send(Command::Volume(level));
    }

    /// Seeks the playing track; if the track has not started yet, changes its start position.
    pub fn seek(&self, position_ms: u64) {
        self.send(Command::Seek(position_ms));
    }

    /// Lavalink `filters` object (replaces the whole filter state; `{}` turns all off).
    /// Applied: `volume`, `equalizer`, `timescale`, `rotation`; the rest are ignored.
    pub fn filters(&self, filters: serde_json::Value) {
        self.send(Command::Filters(filters));
    }

    pub fn state(&self) -> PlayerState {
        *lock(&self.shared.state)
    }

    /// Frame stats of the last full minute; `None` if nothing has played. Like Lavalink, filled
    /// only if a track was loaded and connected for the whole minute.
    pub fn frame_stats(&self) -> Option<FrameStats> {
        *lock(&self.shared.frames)
    }

    /// Detailed send metrics (test tools; refreshed every second). `None` if not connected.
    pub fn metrics(&self) -> Option<metrics::Metrics> {
        lock(&self.shared.metrics).clone()
    }

    /// DAVE state of the voice connection (see [`metrics::Metrics::dave`]); `None` also when not
    /// connected.
    pub fn dave(&self) -> Option<bool> {
        lock(&self.shared.metrics).as_ref().and_then(|m| m.dave)
    }

    /// Close the player: drop the voice connection, `TrackEnded(Cleanup)` if something is playing.
    pub fn close(self) {
        self.send(Command::Close);
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn wait_state(p: &Player, condition: impl Fn(&PlayerState) -> bool) -> PlayerState {
        for _ in 0..200 {
            let s = p.state();
            if condition(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("state did not arrive: {:?}", p.state());
    }

    async fn event(rx: &mut mpsc::UnboundedReceiver<PlayerEvent>) -> PlayerEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("no event arrived")
            .expect("channel closed")
    }

    #[test]
    fn handle_is_shared_between_threads() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Player>();
    }

    #[tokio::test]
    async fn commands_while_disconnected_and_close() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let http = rl_youtube::http::Http::new().unwrap();
        let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), 15);
        let p = Player::new(1, 2, shared, tx);
        p.play_packets(vec![rl_dave::frame::SILENCE.to_vec(); 100], 500);
        p.pause(true);
        p.volume(2000);
        let s = wait_state(&p, |s| s.has_track && s.volume != 100).await;
        assert_eq!(
            s,
            PlayerState {
                position_ms: 500,
                source_ms: 500,
                connected: false,
                ping_ms: -1,
                has_track: true,
                paused: true,
                volume: 1000,
            }
        );
        assert_eq!(p.frame_stats(), None);
        assert!(p.metrics().is_none());
        // While disconnected the source does not advance.
        p.pause(false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(wait_state(&p, |s| !s.paused).await.position_ms, 500);
        p.seek(1200);
        wait_state(&p, |s| s.position_ms == 1200).await;
        p.play_packets(vec![], 0);
        assert_eq!(
            event(&mut rx).await,
            PlayerEvent::TrackEnded(EndReason::Replaced)
        );
        p.close();
        assert_eq!(
            event(&mut rx).await,
            PlayerEvent::TrackEnded(EndReason::Cleanup)
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .is_none(),
            "the event channel closes when the task ends"
        );
    }
}
