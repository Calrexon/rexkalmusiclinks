//! Playback state machine (independent of the connection and the network, pure): commands →
//! events, and the "next frame" the producer asks for every free queue slot while connected.
//!
//! The source advances only when `next_frame` is called; that happens only while the voice
//! connection is ready. It is not called while the connection is being renewed: the track waits at
//! the same position.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rl_media::filter::FilterConfig;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

use crate::playback::{Output, Playback, Source};
use crate::{EndReason, PlayerEvent, TrackSource};

/// Experimental: `RL_PACKET_VOLUME=1` turns the volume down inside the Opus packets where it can
/// (see `rl_media::celt_gain`); needs a build with the `packet-gain` feature.
fn packet_volume() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("RL_PACKET_VOLUME").is_ok_and(|v| v == "1");
        if on {
            let built = rl_media::celt_gain::PacketGain::new().is_some();
            info!(built, "packet volume: RL_PACKET_VOLUME=1");
        }
        on
    })
}

/// If a track that has given audio since it was loaded / last sought gives none for this long,
/// `TrackStuck`.
pub const STUCK_THRESHOLD: Duration = Duration::from_secs(10);
/// Before its first audio frame since it was loaded / last sought (the source being resolved,
/// opened, or its download retried on a busy server: up to ~25 s), a track is reported stuck only
/// after this long.
pub const LOADING_STUCK_THRESHOLD: Duration = Duration::from_secs(30);
/// Silence frames sent when the track ends / is cut off (Discord recommendation: 5).
const TRAILING_SILENCE: u8 = 5;
/// After a track ends by itself, its trailing silence waits while the send queue still holds
/// more than this much audio: the bot usually sends the next track within that time (it learns
/// of the end while ~300 ms of the old track are still queued), and the next track then follows
/// the old one without silence in between. Measured: 1-5 silence frames (39-120 ms) at every
/// track change before.
const HOLD_SILENCE_ABOVE: Duration = Duration::from_millis(60);
/// While paused or waiting for the DAVE frame key, silence is queued only below this (one frame):
/// what is queued then goes out before the first audio.
const QUEUED_SILENCE: Duration = Duration::from_millis(20);
/// While paused a little more (three frames): the producer then wakes only every 20 ms (as in
/// steady playback) and the queue still does not run dry. Resuming takes it back, so it is not
/// heard before the track.
const PAUSED_SILENCE: Duration = Duration::from_millis(60);

/// The source requested for playing (engine-internal): from outside or in-memory packets.
#[derive(Debug, Clone)]
pub(crate) enum InternalSource {
    External(TrackSource),
    /// 20 ms Opus packets (testing: Ogg Opus file).
    Packets(Vec<Vec<u8>>),
}

/// Resolved source ready to open (the open position is known only once resolving finishes: a
/// `seek` may arrive in between). One per track; the size difference does not matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Resolved {
    Network {
        downloader: rl_youtube::download::Downloader,
        url: std::sync::Arc<rl_youtube::source::StreamUrl>,
        container: rl_youtube::source::Container,
        size: Option<u64>,
        /// Loudness normalization (linear, 1 = none).
        track_gain: f32,
    },
    Memory(Vec<Vec<u8>>),
}

impl Resolved {
    /// The source opened at `position_ms`, and the track's loudness normalization gain.
    pub fn open(self, position_ms: u64) -> (Source, f32) {
        match self {
            Resolved::Network {
                downloader,
                url,
                container,
                size,
                track_gain,
            } => (
                Source::network(downloader, url, container, size, position_ms),
                track_gain,
            ),
            Resolved::Memory(p) => (Source::memory(p, position_ms), 1.0),
        }
    }
}

/// Task request to resolve the source (the result comes to `resolved` with the same
/// `generation`).
pub(crate) struct ResolveRequest {
    pub generation: u64,
    pub source: InternalSource,
}

/// Frame to send.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Audio(Vec<u8>),
    Silence,
}

struct Track {
    generation: u64,
    /// `None` while resolving.
    playback: Option<Playback>,
    /// Position requested while resolving (`play` or a later `seek`).
    start_ms: u64,
    started: bool,
}

pub(crate) struct Engine {
    events: UnboundedSender<PlayerEvent>,
    generation: u64,
    track: Option<Track>,
    pub paused: bool,
    /// Lavalink `volume` (0–1000, 100 = unchanged).
    pub volume: u16,
    /// Lavalink `filters` (parsed; player level, carries over from track to track).
    pub filter: FilterConfig,
    /// Filter keys (ignored) whose warning has already been logged once.
    warned_filters: HashSet<String>,
    pending_silence: u8,
    /// The trailing silence of a track that ended by itself waits for the queue to run low
    /// ([`HOLD_SILENCE_ABOVE`]).
    hold_silence: bool,
    /// The player gain of the last audio frame given out (1 after a silence frame): what a
    /// listener's decoder was last fed, for the packet path of the next track.
    heard: f32,
    /// See [`Engine::last_frame_track`].
    last_track: Option<u64>,
    /// The previous track fading out after stop / skip (a few frames, before anything else).
    fading: Option<Playback>,
    /// When the track was last loaded / ended (whether the minute stats are usable).
    pub track_changed: Instant,
    last_progress: Instant,
    stuck: bool,
    /// The loaded track has not given an audio frame since `play` or the last `seek`: the stuck
    /// check waits [`LOADING_STUCK_THRESHOLD`] instead of [`STUCK_THRESHOLD`].
    loading: bool,
    /// Experimental: tracks change their volume inside the Opus packets where they can
    /// (`RL_PACKET_VOLUME=1`; set directly by tests).
    pub packet_volume: bool,
}

impl Engine {
    pub fn new(events: UnboundedSender<PlayerEvent>, now: Instant) -> Self {
        Engine {
            events,
            generation: 0,
            track: None,
            paused: false,
            volume: 100,
            filter: FilterConfig::default(),
            warned_filters: HashSet::new(),
            pending_silence: 0,
            hold_silence: false,
            heard: 1.0,
            last_track: None,
            fading: None,
            track_changed: now,
            last_progress: now,
            stuck: false,
            loading: false,
            packet_volume: packet_volume(),
        }
    }

    fn event(&self, e: PlayerEvent) {
        let _ = self.events.send(e);
    }

    /// Ends the loaded track with `reason` (no event if there is none).
    fn finish(&mut self, reason: EndReason, now: Instant) -> bool {
        let Some(t) = self.track.take() else {
            return false;
        };
        info!(?reason, position_ms = t.position_ms(), "track ended");
        self.event(PlayerEvent::TrackEnded(reason));
        // Cut off mid-song (stop / skip): fade the audible track out instead of cutting it
        // (a click); natural ends and failures have nothing to fade.
        if matches!(reason, EndReason::Stopped | EndReason::Replaced) && t.started && !self.paused {
            if let Some(mut p) = t.playback {
                p.start_fade();
                self.fading = Some(p);
            }
        }
        self.track_changed = now;
        self.pending_silence = TRAILING_SILENCE;
        self.hold_silence = reason == EndReason::Finished;
        true
    }

    /// New track: `Replaced` if something is playing. The returned request must be resolved and
    /// its result passed to `resolved`.
    pub fn play(
        &mut self,
        source: InternalSource,
        position_ms: u64,
        now: Instant,
    ) -> ResolveRequest {
        self.finish(EndReason::Replaced, now);
        self.generation += 1;
        self.track = Some(Track {
            generation: self.generation,
            playback: None,
            start_ms: position_ms,
            started: false,
        });
        self.pending_silence = 0;
        self.hold_silence = false;
        self.track_changed = now;
        self.loading = true;
        self.progressed(now);
        ResolveRequest {
            generation: self.generation,
            source,
        }
    }

    /// The source was resolved (or could not be). Ignored if it is the result of an old track.
    pub fn resolved(&mut self, generation: u64, result: Result<Resolved, String>, now: Instant) {
        let packet_volume = self.packet_volume;
        let Some(t) = self.track.as_mut().filter(|t| t.generation == generation) else {
            return;
        };
        let playback = result.and_then(|r| {
            let (source, gain) = r.open(t.start_ms);
            Playback::new(source, t.start_ms)
                .map(|p| p.with_track_gain(gain).with_packet_volume(packet_volume))
        });
        match playback {
            Ok(p) => {
                t.playback = Some(p);
                self.progressed(now);
            }
            Err(message) => {
                tracing::warn!(%message, "track could not be loaded");
                // The bot's users get a short reason; YouTube's per-client details and what the
                // server's owner can do go in `cause` (and the log).
                let (message, cause) = match rl_youtube::youtube::explain(&message) {
                    Some(e) => (e.message.to_owned(), e.cause),
                    None => (message.clone(), message),
                };
                self.event(PlayerEvent::TrackException {
                    message,
                    severity: "common",
                    cause,
                });
                self.finish(EndReason::LoadFailed, now);
            }
        }
    }

    /// Lavalink `filters` (each call replaces the whole filter state). Ignored keys are warned
    /// about once per player.
    pub fn filters(&mut self, v: &serde_json::Value) {
        let (config, warnings) = FilterConfig::parse(v);
        for (key, reason) in warnings {
            if self.warned_filters.insert(key.clone()) {
                warn!(filter = %key, %reason, "filter not applied");
            }
        }
        if config != self.filter {
            info!(?config, "filters changed");
        }
        self.filter = config;
    }

    pub fn stop(&mut self, now: Instant) {
        self.finish(EndReason::Stopped, now);
    }

    /// The player is closing.
    pub fn cleanup(&mut self, now: Instant) {
        self.finish(EndReason::Cleanup, now);
    }

    pub fn pause(&mut self, p: bool, now: Instant) {
        self.paused = p;
        self.progressed(now);
    }

    /// On an unresolved track, changes the start position.
    pub fn seek(&mut self, ms: u64, now: Instant) {
        let Some(t) = self.track.as_mut() else {
            return;
        };
        match t.playback.as_mut() {
            Some(p) => p.seek(ms),
            None => t.start_ms = ms,
        }
        // The source may have to be opened again at the new position.
        self.loading = true;
        self.progressed(now);
    }

    fn progressed(&mut self, now: Instant) {
        self.last_progress = now;
        self.stuck = false;
    }

    pub fn has_track(&self) -> bool {
        self.track.is_some()
    }

    /// After a seek: the source has something at the new position (a memory source always has),
    /// so the old audio still queued can make way for it.
    pub fn seek_ready(&self) -> bool {
        self.playback()
            .is_some_and(|p| p.source.ready().is_none_or(|n| n > 0))
    }

    /// The last `frames` audio frames given out were dropped unheard: the track makes them again
    /// (pause, volume, filters take effect at once). `false` if it cannot (see
    /// [`Playback::rewind`]); a fade-out still going cannot either.
    ///
    /// `volume_only`: only the volume changed, so with timescale on (where the source frames
    /// cannot be given again) the filter path can still make them again at the new volume.
    pub fn rewind(&mut self, frames: usize, volume_only: bool) -> bool {
        if frames == 0 {
            return true;
        }
        if self.fading.is_some() {
            return false;
        }
        let volume = self.volume;
        self.track
            .as_mut()
            .filter(|t| t.started)
            .and_then(|t| t.playback.as_mut())
            .is_some_and(|p| p.rewind(frames) || (volume_only && p.regain(frames, volume)))
    }

    /// A track is loaded and has given audio (its audio may be in the send queue).
    pub fn track_started(&self) -> bool {
        self.track.as_ref().is_some_and(|t| t.started)
    }

    pub fn position_ms(&self) -> u64 {
        self.track.as_ref().map_or(0, Track::position_ms)
    }

    /// How far into the source the playing track is ([`Playback::source_ms`]).
    pub fn source_ms(&self) -> u64 {
        self.track.as_ref().map_or(0, Track::source_ms)
    }

    pub fn read_ahead(&self) -> Option<usize> {
        self.playback().and_then(|p| p.source.ready())
    }

    pub fn reencoded(&self) -> u64 {
        self.playback().map_or(0, |p| p.reencoded)
    }

    /// Checks only: the loaded track's source gives nothing for `ticks` frames.
    #[cfg(all(test, feature = "packet-gain"))]
    pub(crate) fn stall(&mut self, ticks: u32) {
        if let Some(p) = self.track.as_mut().and_then(|t| t.playback.as_mut()) {
            p.stall = ticks;
        }
    }

    pub fn packet_frames(&self) -> u64 {
        self.playback().map_or(0, |p| p.packet_frames)
    }

    /// Checks only: whether the last frame went through the packet path, with its gain and the
    /// range coder's final states.
    #[cfg(all(test, feature = "packet-gain"))]
    pub(crate) fn packet_probe(&self) -> Option<(f32, (u32, u32))> {
        self.playback()
            .filter(|p| p.last_in_packet)
            .and_then(Playback::packet_probe)
    }

    fn playback(&self) -> Option<&Playback> {
        self.track.as_ref().and_then(|t| t.playback.as_ref())
    }

    /// Called while connected as long as the send queue has room. `key_ready`: the DAVE frame key
    /// exists (or there is no DAVE); otherwise the source does not advance and silence goes out.
    /// `None`: nothing is queued on this tick.
    #[cfg(test)]
    pub fn next_frame(&mut self, key_ready: bool, now: Instant) -> Option<Frame> {
        self.next_frame_queued(key_ready, now, Duration::ZERO)
    }

    /// [`Engine::next_frame`] knowing how much audio the send queue still holds (`queued`), so
    /// the silence after a natural end can wait for the next track ([`HOLD_SILENCE_ABOVE`]).
    pub fn next_frame_queued(
        &mut self,
        key_ready: bool,
        now: Instant,
        queued: Duration,
    ) -> Option<Frame> {
        let frame = self.frame(key_ready, now, queued);
        // (For audio `frame` set `heard` to the gain that frame really went out at.)
        if let Some(Frame::Silence) = frame {
            self.heard = 1.0;
            self.last_track = None;
        }
        frame
    }

    /// The track (its generation) whose audio the last frame given out was; `None` for silence
    /// and for the previous track fading out.
    pub fn last_frame_track(&self) -> Option<u64> {
        self.last_track
    }

    /// The loaded track's generation: only its audio can be made again ([`Engine::rewind`]).
    pub fn current_track(&self) -> Option<u64> {
        self.track.as_ref().map(|t| t.generation)
    }

    fn frame(&mut self, key_ready: bool, now: Instant, queued: Duration) -> Option<Frame> {
        if let Some(p) = self.fading.as_mut() {
            if key_ready && !self.paused {
                if let Output::Audio(v) = p.next_output(self.volume, &self.filter) {
                    self.heard = p.last_gain();
                    self.last_track = None;
                    return Some(Frame::Audio(v));
                }
            }
            self.fading = None;
        }
        let Some(t) = self.track.as_mut() else {
            if self.pending_silence > 0 {
                if self.hold_silence && queued > HOLD_SILENCE_ABOVE {
                    return None;
                }
                self.hold_silence = false;
                self.pending_silence -= 1;
                return Some(Frame::Silence);
            }
            return None;
        };
        if !key_ready || self.paused {
            // Paused, or waiting for the DAVE key: silence keeps going out, but only a little of
            // it is queued. A full queue (300 ms) of it would sit in front of the first audio
            // once the key arrives or the player resumes (load test with DAVE: first audio ~320
            // ms later than without; latency test: resume heard 309 ms after the command).
            let most = if self.paused {
                PAUSED_SILENCE
            } else {
                QUEUED_SILENCE
            };
            if queued >= most {
                return None;
            }
            if let Some(p) = t.playback.as_mut() {
                p.silence_sent();
            }
            return Some(Frame::Silence);
        }
        // Nothing is queued while resolving and loading: silence frames used to fill the send
        // queue and delay the first audio by the queue depth (300 ms) (load test, first audio).
        let p = t.playback.as_mut()?;
        if !t.started {
            p.heard = self.heard;
        }
        match p.next_output(self.volume, &self.filter) {
            Output::Audio(v) => {
                // The gain this frame went out at (loudness normalization and the `volume`
                // filter in it): the next track's packet path starts from it.
                self.heard = p.last_gain();
                self.last_track = Some(t.generation);
                let first = !t.started;
                t.started = true;
                if first {
                    info!(position_ms = self.position_ms(), "track started");
                    self.event(PlayerEvent::TrackStarted);
                }
                self.loading = false;
                self.progressed(now);
                Some(Frame::Audio(v))
            }
            Output::Silence => None,
            Output::Empty => None,
            Output::Finished => {
                self.finish(EndReason::Finished, now);
                self.frame(key_ready, now, queued)
            }
            Output::Error(message) => {
                self.event(PlayerEvent::TrackException {
                    cause: message.clone(),
                    message,
                    severity: "fault",
                });
                self.finish(EndReason::LoadFailed, now);
                self.frame(key_ready, now, queued)
            }
        }
    }

    /// On the producer tick: while `active` (connected and key ready), if a loaded, unpaused track
    /// has not given an audio frame for `STUCK_THRESHOLD` (`LOADING_STUCK_THRESHOLD` before its
    /// first audio since `play` / `seek`), `TrackStuck` once.
    pub fn check_stuck(&mut self, active: bool, now: Instant) {
        if !active || self.track.is_none() || self.paused {
            self.progressed(now);
            return;
        }
        let threshold = if self.loading {
            LOADING_STUCK_THRESHOLD
        } else {
            STUCK_THRESHOLD
        };
        if !self.stuck && now.duration_since(self.last_progress) >= threshold {
            self.stuck = true;
            tracing::warn!(
                position_ms = self.position_ms(),
                loading = self.loading,
                "track stuck"
            );
            self.event(PlayerEvent::TrackStuck {
                threshold_ms: threshold.as_millis() as u64,
            });
        }
    }
}

impl Track {
    fn position_ms(&self) -> u64 {
        self.playback
            .as_ref()
            .map_or(self.start_ms, |p| p.position_ms)
    }

    fn source_ms(&self) -> u64 {
        self.playback
            .as_ref()
            .map_or(self.start_ms, |p| p.source_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::tests::packets;
    use tokio::sync::mpsc;

    fn engine() -> (Engine, mpsc::UnboundedReceiver<PlayerEvent>, Instant) {
        let (tx, rx) = mpsc::unbounded_channel();
        let t = Instant::now();
        (Engine::new(tx, t), rx, t)
    }

    fn events(rx: &mut mpsc::UnboundedReceiver<PlayerEvent>) -> Vec<PlayerEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn load(e: &mut Engine, position: u64, t: Instant) -> Vec<Vec<u8>> {
        let p = packets();
        let r = e.play(InternalSource::Packets(p.clone()), position, t);
        e.resolved(r.generation, Ok(Resolved::Memory(p.clone())), t);
        p
    }

    #[test]
    fn empty_engine_gives_no_frame() {
        let (mut e, mut rx, t) = engine();
        assert_eq!(e.next_frame(true, t), None);
        e.stop(t);
        assert!(events(&mut rx).is_empty());
        assert!(!e.has_track());
    }

    #[test]
    fn starts_and_plays_to_the_end() {
        let (mut e, mut rx, t) = engine();
        let p = load(&mut e, 0, t);
        assert!(e.has_track());
        assert!(
            events(&mut rx).is_empty(),
            "no TrackStarted before the first frame"
        );
        assert_eq!(e.next_frame(true, t), Some(Frame::Audio(p[0].clone())));
        assert_eq!(events(&mut rx), vec![PlayerEvent::TrackStarted]);
        for _ in 1..p.len() {
            assert!(matches!(e.next_frame(true, t), Some(Frame::Audio(_))));
        }
        assert_eq!(e.position_ms(), p.len() as u64 * 20);
        // When finished: event and 5 silence frames, then nothing.
        assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackEnded(EndReason::Finished)]
        );
        for _ in 0..4 {
            assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
        }
        assert_eq!(e.next_frame(true, t), None);
        assert!(!e.has_track());
    }

    #[test]
    fn next_track_follows_without_silence_while_audio_is_queued() {
        let (mut e, mut rx, t) = engine();
        let a = load(&mut e, 0, t);
        let full = Duration::from_millis(300);
        for _ in 0..a.len() {
            assert!(matches!(
                e.next_frame_queued(true, t, full),
                Some(Frame::Audio(_))
            ));
        }
        // The end: no silence while 300 ms of audio are still queued.
        assert_eq!(e.next_frame_queued(true, t, full), None);
        assert_eq!(
            events(&mut rx),
            vec![
                PlayerEvent::TrackStarted,
                PlayerEvent::TrackEnded(EndReason::Finished)
            ]
        );
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(100)),
            None
        );
        // The bot sends the next track in time: its audio comes straight after.
        let b = load(&mut e, 0, t);
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(80)),
            Some(Frame::Audio(b[0].clone()))
        );
        // No next track: the silence goes out once the queue runs low.
        while let Some(Frame::Audio(_)) = e.next_frame_queued(true, t, full) {}
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(200)),
            None
        );
        for _ in 0..5 {
            assert_eq!(
                e.next_frame_queued(true, t, Duration::from_millis(40)),
                Some(Frame::Silence)
            );
        }
        assert_eq!(e.next_frame_queued(true, t, Duration::ZERO), None);
    }

    #[test]
    fn waiting_for_the_key_does_not_fill_the_queue_with_silence() {
        let (mut e, mut rx, t) = engine();
        let p = load(&mut e, 0, t);
        // No DAVE key yet: silence only while the queue is nearly empty.
        assert_eq!(
            e.next_frame_queued(false, t, Duration::ZERO),
            Some(Frame::Silence)
        );
        assert_eq!(
            e.next_frame_queued(false, t, Duration::from_millis(20)),
            None
        );
        assert!(events(&mut rx).is_empty());
        // The key arrives: the first audio frame comes next, from the start of the track.
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(80)),
            Some(Frame::Audio(p[0].clone()))
        );
        assert_eq!(events(&mut rx), vec![PlayerEvent::TrackStarted]);
    }

    #[test]
    fn pause_does_not_fill_the_queue_with_silence() {
        let (mut e, _rx, t) = engine();
        let p = load(&mut e, 0, t);
        assert_eq!(
            e.next_frame_queued(true, t, Duration::ZERO),
            Some(Frame::Audio(p[0].clone()))
        );
        e.pause(true, t);
        // Paused: silence only while the queue is nearly empty (the queued audio drains first),
        // up to three frames (the producer then wakes every 20 ms).
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(300)),
            None
        );
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(40)),
            Some(Frame::Silence)
        );
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(60)),
            None
        );
        // Waiting for the DAVE key instead: one frame.
        e.pause(false, t);
        assert_eq!(
            e.next_frame_queued(false, t, Duration::from_millis(20)),
            None
        );
        e.pause(true, t);
        // Resumed: the next audio frame is not behind a queue of silence, and nothing was skipped.
        e.pause(false, t);
        assert_eq!(
            e.next_frame_queued(true, t, Duration::from_millis(20)),
            Some(Frame::Audio(p[1].clone()))
        );
    }

    #[test]
    fn stop_sends_its_silence_at_once() {
        let (mut e, _rx, t) = engine();
        load(&mut e, 0, t);
        e.next_frame_queued(true, t, Duration::from_millis(300));
        e.stop(t);
        // Cut off: the fade and the silence are not held back.
        let mut silence = 0;
        while let Some(f) = e.next_frame_queued(true, t, Duration::from_millis(300)) {
            if f == Frame::Silence {
                silence += 1;
            }
        }
        assert_eq!(silence, 5);
    }

    #[test]
    fn filtered_track_plays_to_the_end() {
        let (mut e, mut rx, t) = engine();
        e.filters(&serde_json::json!({
            "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0},
            "karaoke": {"level": 1.0}
        }));
        // An ignored key is not warned about a second time, the config is still applied.
        e.filters(&serde_json::json!({
            "timescale": {"speed": 1.25, "pitch": 1.25, "rate": 1.0},
            "karaoke": {"level": 0.5}
        }));
        assert!(e.filter.timescale.is_active());
        let p = load(&mut e, 0, t);
        let mut audio = 0usize;
        while let Some(f) = e.next_frame(true, t) {
            if let Frame::Audio(_) = f {
                audio += 1;
                continue;
            }
            break;
        }
        assert!(
            (audio as f64 - p.len() as f64 / 1.25).abs() <= 2.0,
            "{audio} frames, {} source",
            p.len()
        );
        assert_eq!(
            events(&mut rx),
            vec![
                PlayerEvent::TrackStarted,
                PlayerEvent::TrackEnded(EndReason::Finished)
            ]
        );
        // `{}`: filters turn off, the next track passes through as is.
        e.filters(&serde_json::json!({}));
        while e.next_frame(true, t).is_some() {}
        let p = load(&mut e, 0, t);
        assert_eq!(e.next_frame(true, t), Some(Frame::Audio(p[0].clone())));
    }

    #[test]
    fn position_does_not_drift_without_connection() {
        // When the connection drops the producer never calls the engine; after reconnecting it
        // continues from the same frame.
        let (mut e, _rx, t) = engine();
        let p = load(&mut e, 0, t);
        for f in p.iter().take(10) {
            assert_eq!(e.next_frame(true, t), Some(Frame::Audio(f.clone())));
        }
        let position = e.position_ms();
        // ... connection being renewed; no DAVE key yet → silence, the source does not advance.
        assert_eq!(e.next_frame(false, t), Some(Frame::Silence));
        assert_eq!(e.position_ms(), position);
        assert_eq!(e.next_frame(true, t), Some(Frame::Audio(p[10].clone())));
    }

    #[test]
    fn replace_stop_cleanup() {
        let (mut e, mut rx, t) = engine();
        load(&mut e, 0, t);
        e.next_frame(true, t);
        load(&mut e, 0, t);
        assert_eq!(
            events(&mut rx),
            vec![
                PlayerEvent::TrackStarted,
                PlayerEvent::TrackEnded(EndReason::Replaced)
            ]
        );
        // A track that has not started yet also gives Stopped when stopped.
        e.stop(t);
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackEnded(EndReason::Stopped)]
        );
        e.stop(t);
        assert!(events(&mut rx).is_empty());
        load(&mut e, 0, t);
        e.cleanup(t);
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackEnded(EndReason::Cleanup)]
        );
    }

    #[test]
    fn stop_fades_out_then_silence() {
        let (mut e, mut rx, t) = engine();
        let p = load(&mut e, 0, t);
        for f in p.iter().take(10) {
            assert_eq!(e.next_frame(true, t), Some(Frame::Audio(f.clone())));
        }
        e.stop(t);
        // The event goes out at once; the audio fades over FADE_FRAMES re-encoded frames.
        assert_eq!(
            events(&mut rx),
            vec![
                PlayerEvent::TrackStarted,
                PlayerEvent::TrackEnded(EndReason::Stopped)
            ]
        );
        for _ in 0..crate::playback::FADE_FRAMES {
            match e.next_frame(true, t) {
                Some(Frame::Audio(v)) => assert!(!p.contains(&v), "fade frame is re-encoded"),
                other => panic!("expected a fade frame, got {other:?}"),
            }
        }
        assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
        // Paused: nothing to fade.
        let _ = load(&mut e, 0, t);
        e.next_frame(true, t);
        e.pause(true, t);
        e.stop(t);
        e.pause(false, t);
        assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
    }

    /// rl-api contract: every `play` produces exactly one `TrackEnded` (even if replaced before
    /// starting), preceded by at most one `TrackStarted`, in call order.
    #[test]
    fn every_play_produces_one_end() {
        let (mut e, mut rx, t) = engine();
        let p = packets();
        // Track 2 arrives before track 1 is resolved; track 1's late resolution is ignored.
        let a = e.play(InternalSource::Packets(vec![]), 0, t);
        let b = e.play(InternalSource::Packets(vec![]), 0, t);
        e.resolved(a.generation, Ok(Resolved::Memory(p.clone())), t);
        e.resolved(b.generation, Ok(Resolved::Memory(p[..3].to_vec())), t);
        while e.next_frame(true, t).is_some() {}
        // Track 3 cannot be resolved; track 4 is resolved but replaced before starting, then
        // stopped.
        let c = e.play(InternalSource::Packets(vec![]), 0, t);
        e.resolved(c.generation, Err("could not resolve".into()), t);
        let d = e.play(InternalSource::Packets(vec![]), 0, t);
        e.resolved(d.generation, Ok(Resolved::Memory(p.clone())), t);
        let f = e.play(InternalSource::Packets(vec![]), 0, t);
        e.stop(t);
        e.resolved(f.generation, Ok(Resolved::Memory(p.clone())), t);
        e.stop(t);
        assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
        let events: Vec<_> = events(&mut rx)
            .into_iter()
            .filter(|e| !matches!(e, PlayerEvent::TrackException { .. }))
            .collect();
        use EndReason::*;
        assert_eq!(
            events,
            vec![
                PlayerEvent::TrackEnded(Replaced),
                PlayerEvent::TrackStarted,
                PlayerEvent::TrackEnded(Finished),
                PlayerEvent::TrackEnded(LoadFailed),
                PlayerEvent::TrackEnded(Replaced),
                PlayerEvent::TrackEnded(Stopped),
            ]
        );
    }

    #[test]
    fn old_resolution_is_ignored_and_error_reported() {
        let (mut e, mut rx, t) = engine();
        let p = packets();
        let old = e.play(InternalSource::Packets(vec![]), 0, t);
        let new = e.play(InternalSource::Packets(vec![]), 0, t);
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackEnded(EndReason::Replaced)]
        );
        e.resolved(old.generation, Ok(Resolved::Memory(p.clone())), t);
        // Nothing is queued until resolved (so the first audio is not stuck behind silences).
        assert_eq!(e.next_frame(true, t), None);
        e.resolved(new.generation, Err("403".into()), t);
        assert_eq!(
            events(&mut rx),
            vec![
                PlayerEvent::TrackException {
                    message: "403".into(),
                    severity: "common",
                    cause: "403".into(),
                },
                PlayerEvent::TrackEnded(EndReason::LoadFailed)
            ]
        );
        assert!(!e.has_track());
    }

    #[test]
    fn seek_while_resolving_sets_start_and_settings_persist() {
        let (mut e, mut rx, t) = engine();
        let p = packets();
        e.pause(true, t);
        e.volume = 100;
        let r = e.play(InternalSource::Packets(vec![]), 0, t);
        e.seek(2000, t);
        assert_eq!(e.position_ms(), 2000);
        e.resolved(r.generation, Ok(Resolved::Memory(p.clone())), t);
        // Paused: silence, position does not move, no TrackStarted.
        assert_eq!(e.next_frame(true, t), Some(Frame::Silence));
        assert_eq!(e.position_ms(), 2000);
        assert!(events(&mut rx).is_empty());
        e.pause(false, t);
        assert_eq!(e.next_frame(true, t), Some(Frame::Audio(p[100].clone())));
        assert_eq!(e.position_ms(), 2020);
        e.seek(0, t);
        assert_eq!(e.next_frame(true, t), Some(Frame::Audio(p[0].clone())));
    }

    #[test]
    fn stuck_is_reported_once() {
        let (mut e, mut rx, t) = engine();
        let r = e.play(InternalSource::Packets(vec![]), 0, t);
        let _ = r;
        // A track that cannot be resolved (no frame ever arrives): still loading, so the longer
        // threshold applies while connected (slow download retries can finish).
        e.check_stuck(true, t + Duration::from_secs(10));
        e.check_stuck(true, t + Duration::from_secs(29));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, t + Duration::from_secs(30));
        e.check_stuck(true, t + Duration::from_secs(35));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 30_000
            }]
        );
        // Without a connection the counter stops.
        e.check_stuck(false, t + Duration::from_secs(36));
        e.check_stuck(true, t + Duration::from_secs(60));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, t + Duration::from_secs(66));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 30_000
            }]
        );
    }

    #[test]
    fn stall_after_audio_is_reported_at_the_short_threshold() {
        let (mut e, mut rx, t) = engine();
        load(&mut e, 0, t);
        assert!(matches!(e.next_frame(true, t), Some(Frame::Audio(_))));
        assert_eq!(events(&mut rx), vec![PlayerEvent::TrackStarted]);
        // The source stops giving frames mid-track.
        e.check_stuck(true, t + Duration::from_secs(9));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, t + Duration::from_secs(10));
        e.check_stuck(true, t + Duration::from_secs(20));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 10_000
            }]
        );
    }

    #[test]
    fn seek_waits_the_loading_threshold_until_the_first_frame() {
        let (mut e, mut rx, t) = engine();
        let p = load(&mut e, 0, t);
        assert!(matches!(e.next_frame(true, t), Some(Frame::Audio(_))));
        let _ = events(&mut rx);
        // Seek on a playing track: the source may be opened again, so loading starts again.
        let s = t + Duration::from_secs(1);
        e.seek(1000, s);
        e.check_stuck(true, s + Duration::from_secs(10));
        e.check_stuck(true, s + Duration::from_secs(29));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, s + Duration::from_secs(30));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 30_000
            }]
        );
        // The first frame from the new position: back to the short threshold.
        let f = s + Duration::from_secs(31);
        assert_eq!(e.next_frame(true, f), Some(Frame::Audio(p[50].clone())));
        e.check_stuck(true, f + Duration::from_secs(9));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, f + Duration::from_secs(10));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 10_000
            }]
        );
    }

    #[test]
    fn paused_or_inactive_resets_the_stuck_clock() {
        let (mut e, mut rx, t) = engine();
        load(&mut e, 0, t);
        assert!(matches!(e.next_frame(true, t), Some(Frame::Audio(_))));
        let _ = events(&mut rx);
        // Paused: the clock keeps resetting, nothing is reported however long.
        e.pause(true, t);
        e.check_stuck(true, t + Duration::from_secs(60));
        e.pause(false, t + Duration::from_secs(60));
        e.check_stuck(true, t + Duration::from_secs(69));
        assert!(events(&mut rx).is_empty());
        // Not active (disconnected / no key) resets it too.
        e.check_stuck(false, t + Duration::from_secs(69));
        e.check_stuck(true, t + Duration::from_secs(78));
        assert!(events(&mut rx).is_empty());
        e.check_stuck(true, t + Duration::from_secs(79));
        assert_eq!(
            events(&mut rx),
            vec![PlayerEvent::TrackStuck {
                threshold_ms: 10_000
            }]
        );
        // No track: never stuck.
        e.stop(t + Duration::from_secs(80));
        let _ = events(&mut rx);
        e.check_stuck(true, t + Duration::from_secs(200));
        assert!(events(&mut rx).is_empty());
    }
}
