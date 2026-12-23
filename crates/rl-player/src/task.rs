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
        /// Wait this long before resolving (a restored track: [`crate::Player::play_after`]).
        delay: Duration,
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
/// Fast attempts to open the voice connection again with the same voice info after it dropped:
/// 1, 2, 4, 8, 16, 32 and 32 s apart, about two minutes with the attempts themselves; after them
/// the attempts go on every `SLOW_RECONNECT`, `SLOW_RECONNECTS` times. Three attempts (7 s) were
/// used up during a 25 s internet outage (02.12.2026) and those players stayed silent for hours, as
/// the bot sent nothing new.
const MAX_RECONNECTS: u32 = 7;
/// Wait between the attempts after the fast ones. On 15.12.2026 a voice server did not answer for
/// about 3 minutes, all fast attempts timed out, and the player then stayed disconnected for 8
/// hours because the bot sent no new voice info.
const SLOW_RECONNECT: Duration = Duration::from_secs(300);
/// Slow attempts after the fast ones (one hour); then the player waits for new voice info again.
/// On 18.12.2026, after a 70-minute internet outage, a player retried a voice server whose host
/// name no longer resolved every 5 minutes for hours, as the bot never sent new voice info.
const SLOW_RECONNECTS: u32 = 12;
/// Reconnect attempts that, all failing because the voice endpoint's host name does not resolve,
/// end the slow attempts early: every fast one and the first slow one (about 7 minutes). The
/// voice server is gone and the same voice info cannot connect again. Only if a name that
/// certainly exists resolves then: a DNS or internet outage on our side keeps the hour of
/// attempts. A player on the live node kept retrying such a host (12.2026).
const UNRESOLVED_GIVE_UP: u32 = MAX_RECONNECTS + 1;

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

/// Latest stats of the connection's sender, if it got that far.
fn sender_stats(c: &Connection) -> Option<rl_sender::Stats> {
    c.producer.as_ref().map(|p| p.sender.stats())
}

/// Wait before reconnect attempt `n` (from 1).
fn reconnect_delay(n: u32) -> Duration {
    if n > MAX_RECONNECTS {
        return SLOW_RECONNECT;
    }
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
    /// How many of the reconnect attempts so far (from the first, with no other end between)
    /// failed because the endpoint's host name does not resolve.
    unresolved: u32,
    /// Whether host names resolve at all ([`rl_voice::connection::resolver_works`]; a fake in
    /// tests): asked before giving up on an endpoint whose host name does not resolve.
    resolver_works: ResolverCheck,
    /// A seek of a track being heard: the queue is flushed once the new position has audio.
    flush_after_seek: bool,
}

/// Starts a check whether host names resolve at all.
type ResolverCheck =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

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
            unresolved: 0,
            resolver_works: Arc::new(|| Box::pin(rl_voice::connection::resolver_works())),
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
                delay,
            } => {
                let request = self.engine.play(source, position_ms, now);
                let shared = self.shared.clone();
                let internal = self.internal_tx.clone();
                tokio::spawn(async move {
                    // A newer play or stop meanwhile makes this resolution's generation old: its
                    // result is ignored, as for any resolution that ends late.
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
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
        self.unresolved = 0;
        self.open(info);
    }

    /// Opens the voice connection with `info`.
    fn open(&mut self, info: VoiceInfo) {
        let old = self.connection.take();
        // A connection that dropped and is being opened again (by us, or with new voice info that
        // arrived meanwhile) keeps its minute window: the time without audio counts as frames not
        // sent. Otherwise (first connection, channel move) the window starts over.
        match self.window.as_mut().filter(|w| w.in_gap()) {
            Some(w) => w.sender_ended(old.as_ref().and_then(sender_stats)),
            None => {
                self.window = None;
                set(&self.state.frames, None);
            }
        }
        if let Some(mut old) = old {
            info!(generation = old.generation, "renewing voice connection");
            old.close();
        }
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
                // Nothing reconnects after this: no minute of only missing frames.
                self.window = None;
                set(&self.state.frames, None);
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
                    self.unresolved = 0;
                    // Time spent disconnected does not count as stuck.
                    self.engine.check_stuck(false, Instant::now());
                    let _ = self.events.send(PlayerEvent::Connected);
                }
            }
            InternalEvent::VoiceEnded {
                generation,
                result,
                host_not_found,
            } => {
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
                    let last = self.connection.take().as_ref().and_then(sender_stats);
                    set(&self.state.metrics, None);
                    // A drop is not waited out until the bot acts (it usually does not: the bot
                    // stayed silent for an hour, 15.11.2026): open it again with the same info.
                    // After the fast attempts it goes on slowly for an hour, unless the bot gives
                    // new voice info, the player is closed or Discord ends the session; then it
                    // waits for the bot. It also waits once the endpoint's host name did not
                    // resolve at every attempt up to the first slow one (`UNRESOLVED_GIVE_UP`)
                    // while other names do (`EndpointChecked`).
                    // This end is of attempt `reconnects` (0: the connection the bot asked for).
                    // Counted only while every attempt from the first failed that way.
                    self.unresolved = if host_not_found && self.reconnects == self.unresolved + 1 {
                        self.reconnects
                    } else {
                        0
                    };
                    // Once per episode: later attempts count on but are not checked again.
                    let gone = self.unresolved == UNRESOLVED_GIVE_UP;
                    let wanted = reconnects_after(&result) && self.voice.is_some();
                    let reconnect =
                        wanted && !gone && self.reconnects < MAX_RECONNECTS + SLOW_RECONNECTS;
                    let fast = reconnect && self.reconnects < MAX_RECONNECTS;
                    // Reconnecting fast: the minute goes on and the time without a sender counts
                    // as frames not sent (else the drop would not show in `frameStats`).
                    // Otherwise (slow attempts, or none) the player reports nothing meanwhile.
                    match self.window.as_mut().filter(|_| fast) {
                        Some(w) => w.sender_ended(last),
                        None => {
                            self.window = None;
                            set(&self.state.frames, None);
                        }
                    }
                    if reconnect {
                        self.schedule_reconnect(generation);
                    } else if wanted && gone {
                        // Our resolver may be what fails (DNS or internet outage): only if it
                        // resolves a name that certainly exists is the endpoint gone. The
                        // client is told of this end as of any other (the close event below).
                        let check = (self.resolver_works)();
                        let internal = self.internal_tx.clone();
                        tokio::spawn(async move {
                            let resolver_works = check.await;
                            let _ = internal.send(InternalEvent::EndpointChecked {
                                generation,
                                resolver_works,
                            });
                        });
                    } else if wanted {
                        // Once per episode: the connection is gone and nothing reopens it until
                        // new voice info comes, which resets the count.
                        warn!(
                            generation,
                            attempts = self.reconnects,
                            "voice connection: reconnect attempts used up; waiting for new voice info from the client"
                        );
                    }
                }
                let _ = self.events.send(close_event(&result));
            }
            InternalEvent::EndpointChecked {
                generation,
                resolver_works,
            } => {
                // Only if nothing newer came meanwhile (new voice info, a closed player).
                if self.connection.is_some() || generation != self.connection_generation {
                    return;
                }
                if resolver_works {
                    warn!(
                        generation,
                        attempts = self.reconnects,
                        "voice connection: the saved voice endpoint no longer exists (host name does not resolve); waiting for new voice info from the client"
                    );
                } else {
                    // A DNS or internet outage on our side: the slow attempts go on as for any
                    // other failure.
                    self.schedule_reconnect(generation);
                }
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

    /// Schedules the next attempt to open the dropped connection `generation` again.
    fn schedule_reconnect(&mut self, generation: u64) {
        if self.reconnects == MAX_RECONNECTS {
            warn!(
                generation,
                attempts = self.reconnects,
                "voice connection: fast reconnect attempts used up; retrying every 5 minutes for an hour"
            );
        }
        self.reconnects = self.reconnects.saturating_add(1);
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
        self.every_second_at(Instant::now());
    }

    fn every_second_at(&mut self, now: Instant) {
        let (has_track, track_changed) = (self.engine.has_track(), self.engine.track_changed);
        let producer = self
            .connection
            .as_ref()
            .and_then(|c| Some((c.dave(), c.producer.as_ref()?)));
        let following = match (&producer, self.window.as_mut()) {
            (Some((_, p)), Some(w)) => {
                let stats = p.sender.stats();
                w.follows(&stats).then_some(stats)
            }
            _ => None,
        };
        // A dropped connection being opened again: the minute still ends on time, the time
        // without a sender counting as frames not sent.
        if following.is_none()
            && let Some(w) = self.window.as_mut().filter(|w| w.in_gap())
            && let Some(f) = w.minute_without_sender(now, has_track, track_changed)
        {
            set(&self.state.frames, f);
        }
        let Some((dave, p)) = producer else {
            return;
        };
        let stats = match following {
            Some(stats) => stats,
            None if self.window.as_ref().is_some_and(Window::in_gap) => p.sender.stats(),
            None => {
                let stats = p.sender.stats();
                self.window = Some(Window::new(stats.started, now));
                stats
            }
        };
        if let Some(w) = self.window.as_mut().filter(|w| w.sender == stats.started)
            && let Some(f) = w.minute(stats.clone(), now, has_track, track_changed)
        {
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

    /// A task with a track loading (loaded for the window) and a voice connection to a port where
    /// nothing listens; its own result is never processed here. The connection never gets a
    /// sender, so the minute window is set up by hand.
    fn connected_task(t0: Instant) -> (Task, u64, mpsc::UnboundedReceiver<InternalEvent>) {
        let http = rl_youtube::http::Http::new().unwrap();
        let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), 15)
            .with_voice_allow_private(true);
        let (events, _) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let mut task = Task::new(shared, events, Arc::default(), internal_tx);
        task.engine.play(
            InternalSource::Packets(vec![]),
            0,
            t0 - Duration::from_secs(1),
        );
        task.connect(voice("s"), Some(3));
        task.window = Some(Window::new(t0, t0));
        let generation = task.connection_generation;
        (task, generation, internal_rx)
    }

    fn voice(session: &str) -> VoiceInfo {
        VoiceInfo {
            guild_id: "1".into(),
            user_id: "2".into(),
            session_id: session.into(),
            token: "t".into(),
            endpoint: "ws://127.0.0.1:2451".into(),
        }
    }

    fn frames(t: &Task) -> Option<FrameStats> {
        *t.state.frames.lock().unwrap()
    }

    const LAST: FrameStats = FrameStats {
        sent: 2990,
        nulled: 5,
        deficit: 5,
    };

    #[tokio::test]
    async fn a_reconnecting_drop_keeps_the_minute_and_counts_the_gap() {
        let t0 = Instant::now();
        let (mut task, generation, _internal) = connected_task(t0);
        set(&task.state.frames, Some(LAST));
        task.internal_event(InternalEvent::VoiceEnded {
            generation,
            result: close(None, false),
            host_not_found: false,
        });
        // The last minute's numbers stay; the window goes on without a sender.
        assert!(task.connection.is_none());
        assert!(task.window.as_ref().is_some_and(Window::in_gap));
        assert_eq!(frames(&task), Some(LAST));
        task.every_second_at(t0 + Duration::from_secs(30));
        assert_eq!(frames(&task), Some(LAST));
        // Our reconnect attempt keeps the window too.
        task.internal_event(InternalEvent::Reconnect { generation });
        assert!(task.connection.is_some());
        assert!(task.window.as_ref().is_some_and(Window::in_gap));
        // The minute ends on time though no sender runs: all of it missing (61 s → 60 s).
        task.every_second_at(t0 + Duration::from_secs(61));
        assert_eq!(
            frames(&task),
            Some(FrameStats {
                sent: 0,
                nulled: 0,
                deficit: 3000
            })
        );
        // New voice info from the bot while the drop is pending: still the same window.
        task.connect(voice("s2"), Some(3));
        assert!(task.window.as_ref().is_some_and(Window::in_gap));
        assert!(frames(&task).is_some());
    }

    #[tokio::test]
    async fn ends_that_are_not_reconnected_reset_the_minute() {
        let t0 = Instant::now();
        // Discord ended the session (4014), we closed it, or the fast attempts are used up (the
        // slow ones that follow do not count as frames not sent).
        for (result, reconnects) in [
            (close(Some(4014), false), 0),
            (close(None, true), 0),
            (close(None, false), MAX_RECONNECTS),
        ] {
            let (mut task, generation, _internal) = connected_task(t0);
            task.reconnects = reconnects;
            set(&task.state.frames, Some(LAST));
            task.internal_event(InternalEvent::VoiceEnded {
                generation,
                result,
                host_not_found: false,
            });
            assert!(task.window.is_none());
            assert_eq!(frames(&task), None);
            task.every_second_at(t0 + Duration::from_secs(61));
            assert_eq!(frames(&task), None);
        }
        // New voice info without a drop (channel move) starts the minute over, as before.
        let (mut task, _, _internal) = connected_task(t0);
        set(&task.state.frames, Some(LAST));
        task.connect(voice("s2"), Some(4));
        assert!(task.window.is_none());
        assert_eq!(frames(&task), None);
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
        // After the fast attempts: every 5 minutes (beyond the last slow attempt it is unused).
        assert_eq!(reconnect_delay(MAX_RECONNECTS + 1), SLOW_RECONNECT);
        assert_eq!(
            reconnect_delay(MAX_RECONNECTS + SLOW_RECONNECTS),
            Duration::from_secs(300)
        );
        assert_eq!(SLOW_RECONNECT * SLOW_RECONNECTS, Duration::from_secs(3600));
        assert_eq!(reconnect_delay(u32::MAX), SLOW_RECONNECT);
    }

    #[tokio::test]
    async fn drops_after_the_fast_attempts_reconnect_slowly_for_an_hour() {
        let t0 = Instant::now();
        let last = MAX_RECONNECTS + SLOW_RECONNECTS;
        for result in [close(None, false), Err("timeout".to_string())] {
            let (mut task, mut generation, _internal) = connected_task(t0);
            task.reconnects = MAX_RECONNECTS;
            set(&task.state.frames, Some(LAST));
            // Each drop schedules a slow attempt; nothing is reported meanwhile. The attempt
            // opens a connection, which drops again, up to the last slow attempt.
            for n in MAX_RECONNECTS + 1..=last {
                task.internal_event(InternalEvent::VoiceEnded {
                    generation,
                    result: result.clone(),
                    host_not_found: false,
                });
                assert_eq!(task.reconnects, n);
                assert_eq!(reconnect_delay(n), SLOW_RECONNECT);
                assert!(task.connection.is_none());
                assert!(task.window.is_none());
                assert_eq!(frames(&task), None);
                task.internal_event(InternalEvent::Reconnect { generation });
                assert!(task.connection.is_some());
                generation = task.connection_generation;
            }
            // The last slow attempt drops too: nothing more is scheduled, the player waits.
            task.internal_event(InternalEvent::VoiceEnded {
                generation,
                result: result.clone(),
                host_not_found: false,
            });
            assert_eq!(task.reconnects, last);
            assert!(task.connection.is_none());
            assert!(task.window.is_none());
            assert_eq!(frames(&task), None);
            // A later end of that generation (already gone) changes nothing.
            task.internal_event(InternalEvent::VoiceEnded {
                generation,
                result,
                host_not_found: false,
            });
            assert_eq!(task.reconnects, last);
            assert!(task.connection.is_none());
            // New voice info from the bot opens a connection and starts the count over.
            task.connect(voice("s2"), Some(3));
            assert!(task.connection.is_some());
            assert_eq!(task.reconnects, 0);
            assert!(task.connection_generation > generation);
        }
    }

    #[tokio::test]
    async fn a_definitive_close_in_the_slow_phase_stops_reconnecting() {
        let t0 = Instant::now();
        let (mut task, generation, _internal) = connected_task(t0);
        task.reconnects = MAX_RECONNECTS + 3;
        task.internal_event(InternalEvent::VoiceEnded {
            generation,
            result: close(Some(4006), false),
            host_not_found: false,
        });
        assert_eq!(task.reconnects, MAX_RECONNECTS + 3);
        assert!(task.connection.is_none());
        assert!(task.window.is_none());
    }

    const NO_HOST: &str =
        "could not connect to voice gateway: wss://gone.example:443/?v=8: no such host";

    /// The current connection fails to open (`host_not_found`: its host name did not resolve);
    /// the attempt it schedules, if any, is opened at once. Returns whether one was scheduled.
    fn fail(task: &mut Task, host_not_found: bool) -> bool {
        let generation = task.connection_generation;
        let before = task.reconnects;
        let error = if host_not_found {
            NO_HOST
        } else {
            "voice gateway did not answer in 10s"
        };
        task.internal_event(InternalEvent::VoiceEnded {
            generation,
            result: Err(error.into()),
            host_not_found,
        });
        assert!(task.connection.is_none());
        let scheduled = task.reconnects > before;
        if scheduled {
            assert_eq!(task.reconnects, before + 1);
            task.internal_event(InternalEvent::Reconnect { generation });
            assert!(task.connection.is_some());
        }
        scheduled
    }

    /// The check whether host names resolve at all answers `works` (no real lookup).
    fn resolver(task: &mut Task, works: bool) {
        task.resolver_works = Arc::new(move || Box::pin(async move { works }));
    }

    /// Waits for the check started by the last end and hands its answer to the task (the other
    /// events on the channel, of the attempts' own connections, are not processed here).
    async fn checked(task: &mut Task, internal: &mut mpsc::UnboundedReceiver<InternalEvent>) {
        let wait = async {
            loop {
                if let Some(e @ InternalEvent::EndpointChecked { .. }) = internal.recv().await {
                    return e;
                }
            }
        };
        let e = tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("the check answers");
        task.internal_event(e);
    }

    #[tokio::test]
    async fn a_host_that_keeps_not_resolving_ends_the_slow_attempts_early() {
        let t0 = Instant::now();
        // The connection drops (or the bot's voice info names that host from the start), then
        // every fast attempt and the first slow one find no such host, while other names resolve.
        for first in [false, true] {
            let (mut task, _, mut internal) = connected_task(t0);
            resolver(&mut task, true);
            let (tx, mut events) = mpsc::unbounded_channel();
            task.events = tx;
            assert!(fail(&mut task, first));
            for _ in 0..MAX_RECONNECTS {
                assert!(fail(&mut task, true));
            }
            assert_eq!(task.reconnects, MAX_RECONNECTS + 1);
            assert!(!fail(&mut task, true));
            checked(&mut task, &mut internal).await;
            assert_eq!(task.reconnects, MAX_RECONNECTS + 1);
            assert!(task.connection.is_none());
            assert!(task.window.is_none());
            assert_eq!(frames(&task), None);
            // The client hears of each failed attempt as before; of the last one exactly as when
            // the slow attempts run out.
            let mut closes = Vec::new();
            while let Ok(e) = events.try_recv() {
                if let PlayerEvent::VoiceClosed { .. } = e {
                    closes.push(e);
                }
            }
            assert_eq!(closes.len(), MAX_RECONNECTS as usize + 2);
            assert_eq!(closes.last(), Some(&close_event(&Err(NO_HOST.into()))));
            // New voice info from the bot starts over.
            task.connect(voice("s2"), Some(3));
            assert_eq!((task.reconnects, task.unresolved), (0, 0));
            assert!(task.connection.is_some());
            assert!(fail(&mut task, true));
        }
    }

    #[tokio::test]
    async fn no_such_host_during_an_outage_keeps_the_hour() {
        let t0 = Instant::now();
        // Every fast attempt and the first slow one find no such host, but no other name
        // resolves either (DNS or internet outage on our side): the slow attempts go on for the
        // hour, as for any other failure, and the check is not made again.
        let (mut task, _, mut internal) = connected_task(t0);
        resolver(&mut task, false);
        assert!(fail(&mut task, false));
        for _ in 0..MAX_RECONNECTS {
            assert!(fail(&mut task, true));
        }
        assert!(!fail(&mut task, true));
        checked(&mut task, &mut internal).await;
        assert_eq!(task.reconnects, MAX_RECONNECTS + 2);
        let generation = task.connection_generation;
        task.internal_event(InternalEvent::Reconnect { generation });
        assert!(task.connection.is_some());
        while fail(&mut task, true) {}
        assert_eq!(task.reconnects, MAX_RECONNECTS + SLOW_RECONNECTS);
        // A check that answers after new voice info changes nothing.
        task.connect(voice("s2"), Some(3));
        task.internal_event(InternalEvent::EndpointChecked {
            generation,
            resolver_works: false,
        });
        assert_eq!(task.reconnects, 0);
        assert!(task.connection.is_some());
    }

    #[tokio::test]
    async fn a_host_that_resolves_again_or_other_errors_keep_the_hour() {
        let t0 = Instant::now();
        // No such host at every fast attempt, then the first slow one fails another way: the
        // slow attempts go on for the hour, no such host again later does not end them.
        let (mut task, _, _internal) = connected_task(t0);
        assert!(fail(&mut task, false));
        for _ in 0..MAX_RECONNECTS {
            assert!(fail(&mut task, true));
        }
        assert!(fail(&mut task, false));
        while fail(&mut task, true) {}
        assert_eq!(task.reconnects, MAX_RECONNECTS + SLOW_RECONNECTS);
        // A short run of no such host among the fast attempts (a DNS outage on our side): the
        // first slow attempt finding no such host again does not end them either.
        let (mut task, _, _internal) = connected_task(t0);
        assert!(fail(&mut task, false));
        for host_not_found in [true, true, false, true, true, true, true, true] {
            assert!(fail(&mut task, host_not_found));
        }
        assert_eq!(task.reconnects, MAX_RECONNECTS + 2);
        while fail(&mut task, true) {}
        assert_eq!(task.reconnects, MAX_RECONNECTS + SLOW_RECONNECTS);
    }
}
