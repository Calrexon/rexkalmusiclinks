//! Player task (actor): processes commands and internal events in order, fills the send queue
//! every 5 ms while connected, writes the shared state.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_voice::close_code::Action;
use rl_voice::connection::Close;
use rl_voice::{Config, VoiceInfo};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::connection::{Connection, InternalEvent, close_event};
use crate::engine::{Engine, InternalSource};
use crate::metrics::{Metrics, Window};
use crate::{FrameStats, PlayerEvent, PlayerState, Shared};

pub(crate) enum Command {
    VoiceInfo {
        info: VoiceInfo,
        channel: Option<u64>,
    },
    Play {
        source: InternalSource,
        position_ms: u64,
    },
    Stop,
    Pause(bool),
    Volume(u16),
    Seek(u64),
    Filters(serde_json::Value),
    DaveVersion(u8),
    Close,
}

/// The task's state as read from outside (without waiting).
#[derive(Default)]
pub(crate) struct SharedState {
    pub state: Mutex<PlayerState>,
    pub frames: Mutex<Option<FrameStats>>,
    pub metrics: Mutex<Option<Metrics>>,
}

fn set<T>(m: &Mutex<T>, value: T) {
    *m.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

/// Producer period while the send queue is short (start of a track, source catching up).
const PRODUCE_FAST: Duration = Duration::from_millis(5);
/// Producer period while the send queue is full (steady playback).
const PRODUCE_FULL: Duration = Duration::from_millis(20);
/// Times the voice connection is opened again with the same voice info after it dropped,
/// before waiting for the bot: 1, 2, 4, 8, 16, 32 and 32 s apart, about two minutes with the
/// attempts themselves. Three attempts (7 s) were used up during a 25 s internet outage
/// (02.12.2026) and those players stayed silent for hours, as the bot sent nothing new.
const MAX_RECONNECTS: u32 = 7;

/// Whether a voice connection that ended this way is opened again by us: dropped without a close
/// frame, 4015 (voice server crashed), an undocumented code, or it could not be opened (timeout,
/// network). Not when we closed it, nor when Discord ended the session (4006, 4014, 4022...):
/// then the bot has to give new voice info, as before.
fn reconnects_after(result: &Result<Close, String>) -> bool {
    match result {
        Ok(c) => !c.closed_by_us && matches!(c.action, Action::Resume | Action::Unknown),
        Err(_) => true,
    }
}

/// Wait before reconnect attempt `n` (from 1).
fn reconnect_delay(n: u32) -> Duration {
    Duration::from_secs(1 << n.saturating_sub(1).min(5))
}

pub(crate) struct Task {
    shared: Shared,
    events: mpsc::UnboundedSender<PlayerEvent>,
    engine: Engine,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    connection: Option<Connection>,
    connection_generation: u64,
    channel: Option<u64>,
    dave_version: u8,
    window: Option<Window>,
    state: Arc<SharedState>,
    /// The bot's last voice info: a dropped connection is opened again with it.
    voice: Option<VoiceInfo>,
    /// Reconnect attempts since the connection last got ready.
    reconnects: u32,
    /// A seek of a track being heard: the queue is flushed once the new position has audio.
    flush_after_seek: bool,
}

impl Task {
    pub fn new(
        shared: Shared,
        events: mpsc::UnboundedSender<PlayerEvent>,
        state: Arc<SharedState>,
        internal_tx: mpsc::UnboundedSender<InternalEvent>,
    ) -> Self {
        Task {
            shared,
            engine: Engine::new(events.clone(), Instant::now()),
            events,
            internal_tx,
            connection: None,
            connection_generation: 0,
            channel: None,
            dave_version: 1,
            window: None,
            state,
            voice: None,
            reconnects: 0,
            flush_after_seek: false,
        }
    }

    pub async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
    ) {
        // The producer fills the send queue; the sender thread does the timing. While the queue is
        // short (track starting, source catching up) it runs every 5 ms so the first audio is not
        // delayed; once the queue is full (steady playback, 300 ms ahead) every 20 ms. A fixed 5 ms
        // tick was most of the per-player CPU on Linux, where timers are precise (load test).
        let mut next_produce = tokio::time::Instant::now();
        let mut second_tick = tokio::time::interval(Duration::from_secs(1));
        second_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                c = commands.recv() => match c {
                    Some(Command::Close) | None => break,
                    Some(c) => {
                        self.command(c);
                        // Produce right away instead of at the next tick (up to 20 ms later): after
                        // a flush the queue is empty and the change should go out at once.
                        next_produce = tokio::time::Instant::now();
                    }
                },
                Some(e) = internal_rx.recv() => self.internal_event(e),
                _ = tokio::time::sleep_until(next_produce),
                    if self.connection.as_ref().is_some_and(Connection::is_ready) =>
                {
                    let full = self.produce();
                    // Paused: only silence is queued, a little of it; no need to hurry.
                    let slow = full || self.engine.paused;
                    next_produce = tokio::time::Instant::now()
                        + if slow { PRODUCE_FULL } else { PRODUCE_FAST };
                }
                _ = second_tick.tick() => self.every_second(),
            }
            self.write_state();
        }

        // Shutdown: the track is cleaned up (`TrackEnded(Cleanup)`), the connection is closed
        // normally and `VoiceClosed{1000, "", false}` is emitted without waiting (rl-api contract;
        // the voice task finishes the close handshake on its own).
        info!("closing player");
        self.engine.cleanup(Instant::now());
        if let Some(mut c) = self.connection.take() {
            c.close();
            let _ = self.events.send(PlayerEvent::VoiceClosed {
                code: 1000,
                reason: String::new(),
                by_remote: false,
            });
        }
        self.write_state();
        drop(internal_rx);
    }

    fn command(&mut self, c: Command) {
        let now = Instant::now();
        // Seek / skip / stop of a track that is being heard: the queue holds its audio (up to
        // 300 ms), which would only delay the change, so it is dropped. Skip and stop at once
        // (the fade-out follows); a seek once the source has audio at the new position, so the
        // old audio keeps playing while that loads instead of a gap. Not for a track that ended
        // by itself or is still loading: then the queue holds the end of the previous track,
        // which still has to be heard.
        let started = self.engine.track_started();
        match c {
            Command::Play { .. } | Command::Stop => {
                self.flush_after_seek = false;
                self.apply(c, now);
                if started && let Some(c) = self.connection.as_mut() {
                    c.flush(now);
                }
            }
            Command::Seek(_) => {
                self.flush_after_seek |= started;
                self.apply(c, now);
            }
            // Pause / volume / filters: the queued audio is not dropped but made again (paused, or
            // with the new settings), so the change is heard at once and nothing is skipped. Right
            // after a track change only the new track's part of it (the end of the previous one,
            // or its fade-out, is not made again).
            Command::Pause(_) | Command::Volume(_) | Command::Filters(_) => {
                let before = (
                    self.engine.paused,
                    self.engine.volume,
                    self.engine.filter.clone(),
                );
                self.apply(c, now);
                let changed = before
                    != (
                        self.engine.paused,
                        self.engine.volume,
                        self.engine.filter.clone(),
                    );
                let volume_only = before.0 == self.engine.paused && before.2 == self.engine.filter;
                if changed
                    && started
                    && let Some(c) = self.connection.as_mut()
                {
                    c.take_back(&mut self.engine, volume_only, now);
                }
            }
            c => self.apply(c, now),
        }
    }

    fn apply(&mut self, c: Command, now: Instant) {
        match c {
            Command::VoiceInfo { info, channel } => self.connect(info, channel),
            Command::Play {
                source,
                position_ms,
            } => {
                let request = self.engine.play(source, position_ms, now);
                let shared = self.shared.clone();
                let internal = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = crate::resolve::resolve(request.source, shared).await;
                    let _ = internal.send(InternalEvent::Resolved {
                        generation: request.generation,
                        result,
                    });
                });
            }
            Command::Stop => self.engine.stop(now),
            Command::Pause(p) => self.engine.pause(p, now),
            Command::Volume(v) => self.engine.volume = v.min(1000),
            Command::Seek(ms) => self.engine.seek(ms, now),
            Command::Filters(f) => self.engine.filters(&f),
            Command::DaveVersion(v) => self.dave_version = v,
            Command::Close => {}
        }
    }

    /// New voice connection from the bot's voice info; the old one, if any, is closed (its close
    /// arrives later as `VoiceClosed`).
    fn connect(&mut self, info: VoiceInfo, channel: Option<u64>) {
        if channel.is_some() {
            self.channel = channel;
        }
        self.voice = Some(info.clone());
        self.reconnects = 0;
        self.open(info);
    }

    /// Opens the voice connection with `info`.
    fn open(&mut self, info: VoiceInfo) {
        if let Some(mut old) = self.connection.take() {
            info!(generation = old.generation, "renewing voice connection");
            old.close();
        }
        self.window = None;
        set(&self.state.frames, None);
        let channel = self.channel.unwrap_or_else(|| {
            warn!("voice channel id not given; DAVE group id will be 0");
            0
        });
        self.connection_generation += 1;
        let config = Config {
            max_dave_version: self.dave_version,
            allow_private: self.shared.voice_allow_private,
        };
        match Connection::start(
            self.connection_generation,
            info,
            config,
            channel,
            self.shared.queue_depth,
            self.internal_tx.clone(),
        ) {
            Ok(c) => self.connection = Some(c),
            Err(error) => {
                warn!(%error, "could not set up voice connection");
                let _ = self.events.send(close_event(&Err(error)));
            }
        }
    }

    fn internal_event(&mut self, e: InternalEvent) {
        match e {
            InternalEvent::Voice { generation, event } => {
                let Some(c) = self
                    .connection
                    .as_mut()
                    .filter(|c| c.generation == generation)
                else {
                    return;
                };
                if c.event(event) {
                    self.reconnects = 0;
                    // Time spent disconnected does not count as stuck.
                    self.engine.check_stuck(false, Instant::now());
                    let _ = self.events.send(PlayerEvent::Connected);
                }
            }
            InternalEvent::VoiceEnded { generation, result } => {
                match &result {
                    Ok(c) => info!(
                        generation,
                        code = ?c.code,
                        reason = %c.reason,
                        meaning = c.meaning,
                        action = ?c.action,
                        closed_by_us = c.closed_by_us,
                        "voice connection ended"
                    ),
                    Err(error) => warn!(generation, "voice connection ended with error: {error}"),
                }
                if self
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.generation == generation)
                {
                    // The track stays loaded, its position does not move; it continues when the
                    // connection is opened again (by us after a drop, or with new voice info).
                    self.connection = None;
                    self.window = None;
                    set(&self.state.frames, None);
                    set(&self.state.metrics, None);
                    // A drop is not waited out until the bot acts (it usually does not: the bot
                    // stayed silent for an hour, 15.11.2026): open it again with the same info.
                    if reconnects_after(&result)
                        && self.voice.is_some()
                        && self.reconnects < MAX_RECONNECTS
                    {
                        self.reconnects += 1;
                        let delay = reconnect_delay(self.reconnects);
                        info!(
                            generation,
                            attempt = self.reconnects,
                            delay_ms = delay.as_millis() as u64,
                            "voice connection dropped: reconnecting"
                        );
                        let internal = self.internal_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = internal.send(InternalEvent::Reconnect { generation });
                        });
                    }
                }
                let _ = self.events.send(close_event(&result));
            }
            InternalEvent::Reconnect { generation } => {
                // Only if nothing newer came meanwhile (new voice info opens its own connection).
                if self.connection.is_none()
                    && generation == self.connection_generation
                    && let Some(info) = self.voice.clone()
                {
                    self.open(info);
                }
            }
            InternalEvent::Resolved { generation, result } => {
                self.engine.resolved(generation, result, Instant::now());
            }
        }
    }

    /// Returns whether the send queue is full.
    fn produce(&mut self) -> bool {
        let now = Instant::now();
        let Some(c) = self.connection.as_mut() else {
            return false;
        };
        if self.flush_after_seek && self.engine.seek_ready() {
            self.flush_after_seek = false;
            c.flush(now);
        }
        let full = c.produce(&mut self.engine, now);
        let active = c.key_ready();
        self.engine.check_stuck(active, now);
        full
    }

    /// Once a second: metrics snapshot and minute stats.
    fn every_second(&mut self) {
        let now = Instant::now();
        let Some(c) = self.connection.as_ref() else {
            return;
        };
        let dave = c.dave();
        let Some(p) = c.producer.as_ref() else {
            return;
        };
        let stats = p.sender.stats();
        if self
            .window
            .as_ref()
            .is_none_or(|w| w.sender != stats.started)
        {
            self.window = Some(Window::new(stats.started, now));
        }
        let Some(w) = self.window.as_mut() else {
            return;
        };
        if let Some(f) = w.minute(
            stats.clone(),
            now,
            self.engine.has_track(),
            self.engine.track_changed,
        ) {
            set(&self.state.frames, f);
        }
        set(
            &self.state.metrics,
            Some(Metrics {
                send_stats: stats,
                audio_frames: p.audio_frames,
                silence_frames: p.silence_frames,
                production_interval: p.production_interval.clone(),
                ssrc: p.ssrc,
                read_ahead: self.engine.read_ahead(),
                reencoded: self.engine.reencoded(),
                packet_frames: self.engine.packet_frames(),
                dave,
            }),
        );
    }

    fn write_state(&self) {
        let c = self.connection.as_ref();
        set(
            &self.state.state,
            PlayerState {
                position_ms: self.engine.position_ms(),
                source_ms: self.engine.source_ms(),
                connected: c.is_some_and(Connection::is_ready),
                ping_ms: c.map_or(-1, |c| c.ping_ms),
                has_track: self.engine.has_track(),
                paused: self.engine.paused,
                volume: self.engine.volume,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_voice::close_code::interpret;

    fn close(code: Option<u16>, by_us: bool) -> Result<Close, String> {
        let (meaning, action) = code.map_or(("dropped", Action::Unknown), interpret);
        Ok(Close {
            code,
            reason: String::new(),
            meaning,
            action,
            closed_by_us: by_us,
        })
    }

    #[test]
    fn which_closes_are_reconnected() {
        // A drop without a close frame, a voice server crash, a failed attempt: again.
        assert!(reconnects_after(&close(None, false)));
        assert!(reconnects_after(&close(Some(4015), false)));
        assert!(reconnects_after(&Err("timeout".into())));
        // Ours, or Discord ended the session: the bot decides.
        assert!(!reconnects_after(&close(None, true)));
        assert!(!reconnects_after(&close(Some(1000), false)));
        for code in [4004, 4006, 4014, 4017, 4021, 4022] {
            assert!(!reconnects_after(&close(Some(code), false)), "{code}");
        }
        assert_eq!(
            (1..=MAX_RECONNECTS)
                .map(reconnect_delay)
                .collect::<Vec<_>>(),
            [1, 2, 4, 8, 16, 32, 32].map(Duration::from_secs)
        );
    }
}
