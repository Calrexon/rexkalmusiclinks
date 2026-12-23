//! One voice connection: voice gateway task (`rl_voice::run`), DAVE session, RTP + transport
//! encryption and the producer that fills the sender thread. Moved from `rl-tools connect`
//! (M1–M6). The connection is independent of playback: when a new one is set up this one is
//! dropped, the track stays in the engine.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// One audio frame (the sender sends one per this).
const FRAME: Duration = Duration::from_millis(20);

use rl_dave::frame::SILENCE;
use rl_dave::session::{DaveSession, Notification, Output};
use rl_sender::{Config as SendConfig, Histogram, Sender};
use rl_voice::connection::Close;
use rl_voice::rtp::{FRAME_SAMPLES, RtpState, TransportCipher};
use rl_voice::{Config, Event, OutgoingMessage, VoiceInfo, opcode};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tracing::{Instrument, debug, info, warn};

use crate::PlayerEvent;
use crate::engine::{Engine, Frame, Resolved};

/// Internal events to the player task (from connection and resolve tasks; the size difference
/// does not matter).
#[allow(clippy::large_enum_variant)]
pub(crate) enum InternalEvent {
    /// Voice gateway event (`generation`: which connection's).
    Voice { generation: u64, event: Event },
    /// The voice gateway connection ended.
    VoiceEnded {
        generation: u64,
        result: Result<Close, String>,
        /// It could not be opened because the endpoint's host name does not resolve
        /// ([`rl_voice::connection::HostNotFound`]).
        host_not_found: bool,
    },
    /// Time to open the voice connection again after it dropped ([`crate::task`]); `generation`:
    /// the connection that dropped (a newer one from the bot cancels it).
    Reconnect { generation: u64 },
    /// Whether host names resolve at all, asked before giving up on the dropped connection
    /// `generation` whose endpoint's host name did not resolve ([`crate::task`]).
    EndpointChecked {
        generation: u64,
        resolver_works: bool,
    },
    /// The track source was resolved.
    Resolved {
        generation: u64,
        result: Result<Resolved, String>,
    },
}

/// Player event for a connection close (Lavalink `WebSocketClosedEvent`). A drop without a code
/// is 1006.
pub(crate) fn close_event(result: &Result<Close, String>) -> PlayerEvent {
    match result {
        Ok(c) => PlayerEvent::VoiceClosed {
            code: c.code.unwrap_or(1006),
            // The reason as given by Discord (usually empty; Lavalink does the same).
            reason: c.reason.clone(),
            by_remote: !c.closed_by_us,
        },
        Err(error) => PlayerEvent::VoiceClosed {
            code: 1006,
            reason: error.clone(),
            by_remote: true,
        },
    }
}

/// The producer filling the sender thread: DAVE + RTP + transport encryption.
pub(crate) struct Producer {
    rtp: RtpState,
    transport: TransportCipher,
    pub sender: Sender,
    /// A prepared packet waiting because the queue was full (with this connection's SSRC/key).
    pending: Option<Vec<u8>>,
    pub audio_frames: u64,
    pub silence_frames: u64,
    /// Time between two ticks of the producer (tokio): is the stall from the producer?
    pub production_interval: Histogram,
    last_production: Instant,
    /// When the send queue runs dry if nothing more is pushed (one frame per 20 ms is sent).
    queued_until: Instant,
    /// What each packet made (newest last) carried: which of the packets taken back by
    /// [`Connection::take_back`] the track can make again, and how many frames that is.
    made: std::collections::VecDeque<Made>,
    pub ssrc: u32,
}

/// Packets whose kind is remembered (more than the send queue holds, +1 waiting).
const MADE: usize = 64;
/// Frames made per producer call at most (80 ms of audio).
const PRODUCE_AT_ONCE: usize = 4;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Made {
    Silence,
    /// Audio of the track with this generation; `None`: of a track fading out.
    Audio(Option<u64>),
}

impl Producer {
    /// `n` packets were dropped unsent (the newest ones): RTP sequence and timestamp go back by
    /// as many, so the listener sees the stream go on without a gap.
    fn dropped(&mut self, n: usize, now: Instant) {
        // At most the queue depth (+1): fits u16.
        self.rtp.rewind(n as u16, FRAME_SAMPLES);
        let keep = self.made.len().saturating_sub(n);
        self.made.truncate(keep);
        self.queued_until = self
            .queued_until
            .checked_sub(FRAME * n as u32)
            .map_or(now, |t| t.max(now));
    }
}

/// Of the `made` packets (oldest first) the newest ones the loaded track (`track`) can make
/// again: its own audio, and silence (dropped, nothing to make again). The audio of a previous
/// track still queued, ending or fading out after a track change, and everything before it stay.
/// Returns (packets, audio frames among them).
fn takeable(made: impl DoubleEndedIterator<Item = Made>, track: Option<u64>) -> (usize, usize) {
    let mut packets = 0;
    let mut audio = 0;
    for m in made.rev() {
        match m {
            Made::Silence => {}
            Made::Audio(t) if t.is_some() && t == track => audio += 1,
            Made::Audio(_) => break,
        }
        packets += 1;
    }
    (packets, audio)
}

pub(crate) struct Connection {
    pub generation: u64,
    stop: Option<oneshot::Sender<()>>,
    outgoing: mpsc::UnboundedSender<OutgoingMessage>,
    user: u64,
    channel: u64,
    dave: Option<DaveSession>,
    udp: Option<(Arc<std::net::UdpSocket>, SocketAddr, u32)>,
    key: Option<[u8; 32]>,
    pub producer: Option<Producer>,
    /// Voice gateway round-trip time (heartbeat ACK); -1 if unknown.
    pub ping_ms: i64,
    depth: usize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Connection {
    /// Starts the voice gateway task; events arrive on `internal` tagged with `generation`.
    pub fn start(
        generation: u64,
        info: VoiceInfo,
        config: Config,
        channel: u64,
        depth: usize,
        internal: mpsc::UnboundedSender<InternalEvent>,
    ) -> Result<Self, String> {
        let user: u64 = info
            .user_id
            .parse()
            .map_err(|_| format!("bot id is not a number: {}", info.user_id))?;
        let (stop_tx, stop_rx) = oneshot::channel();
        let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
        let internal2 = internal.clone();
        let span = tracing::info_span!("voice", generation);
        tokio::spawn(
            async move {
                info!(endpoint = %info.endpoint, "connecting to voice gateway");
                let result = rl_voice::run(&info, config, stop_rx, outgoing_rx, move |event| {
                    let _ = internal2.send(InternalEvent::Voice { generation, event });
                })
                .await;
                // Read before the error becomes text, which loses its type.
                let host_not_found = result
                    .as_ref()
                    .is_err_and(rl_voice::connection::is_host_not_found);
                let result = result.map_err(|e| format!("{e:#}"));
                let _ = internal.send(InternalEvent::VoiceEnded {
                    generation,
                    result,
                    host_not_found,
                });
            }
            .instrument(span),
        );
        Ok(Connection {
            generation,
            stop: Some(stop_tx),
            outgoing: outgoing_tx,
            user,
            channel,
            dave: None,
            udp: None,
            key: None,
            producer: None,
            ping_ms: -1,
            depth,
        })
    }

    /// Closes the connection normally (the result arrives as `VoiceEnded`).
    pub fn close(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }

    pub fn is_ready(&self) -> bool {
        self.producer.is_some()
    }

    /// DAVE state for metrics: `None` not used, `Some(key ready)`.
    pub fn dave(&self) -> Option<bool> {
        self.dave.as_ref().map(|d| d.encryptor.is_some())
    }

    /// Without DAVE (version 0) plain Opus goes out; with DAVE a frame key is required.
    pub fn key_ready(&self) -> bool {
        self.dave.as_ref().is_none_or(|d| d.encryptor.is_some())
    }

    /// Handles a voice gateway event. `true` if sending started with this event (→ `Connected`).
    pub fn event(&mut self, e: Event) -> bool {
        log_event(&e);
        match &e {
            Event::UdpReady {
                send_socket,
                server,
                ssrc,
                ..
            } => self.udp = Some((send_socket.clone(), *server, *ssrc)),
            Event::Incoming(v) if v["op"] == opcode::SESSION_DESCRIPTION => {
                self.key = v["d"]["secret_key"]
                    .as_array()
                    .and_then(|l| {
                        l.iter()
                            .map(|x| x.as_u64().map(|b| b as u8))
                            .collect::<Option<Vec<u8>>>()
                    })
                    .and_then(|b| b.try_into().ok());
                if v["d"]["mode"] != rl_voice::mode::AES_GCM {
                    warn!(mode = %v["d"]["mode"], "only aead_aes256_gcm_rtpsize can be sent");
                }
            }
            Event::Incoming(v) if v["op"] == opcode::HEARTBEAT_ACK => {
                if let Some(t) = v["d"]["t"].as_u64() {
                    self.ping_ms = now_ms().saturating_sub(t) as i64;
                }
            }
            _ => {}
        }
        let (outputs, notifications) = dave_event(&mut self.dave, &e, self.user, self.channel);
        for n in notifications {
            log_dave_notification(&n);
        }
        for o in outputs {
            let _ = self.outgoing.send(match o {
                Output::Binary { op, payload } => OutgoingMessage::Binary { op, payload },
                Output::TransitionId { op, transition } => {
                    OutgoingMessage::Json(json!({ "op": op, "d": { "transition_id": transition } }))
                }
            });
        }
        // Sending starts once UDP and the transport key are ready.
        if let (None, Some((socket, server, ssrc)), Some(key)) =
            (&self.producer, &self.udp, &self.key)
        {
            let _ = self.outgoing.send(OutgoingMessage::Json(
                json!({ "op": 5, "d": { "speaking": 1, "delay": 0, "ssrc": ssrc } }),
            ));
            self.producer = Some(Producer {
                rtp: RtpState::new(*ssrc, 0, 0),
                transport: TransportCipher::new(key),
                sender: Sender::start(
                    socket.clone(),
                    *server,
                    SendConfig {
                        depth: self.depth,
                        ..SendConfig::default()
                    },
                ),
                pending: None,
                audio_frames: 0,
                silence_frames: 0,
                production_interval: Histogram::new(rl_sender::INTERVAL_BOUNDS),
                last_production: Instant::now(),
                queued_until: Instant::now(),
                made: std::collections::VecDeque::with_capacity(MADE),
                ssrc: *ssrc,
            });
            info!(ssrc, %server, "sending started");
            return true;
        }
        false
    }

    /// Producer tick: fills the send queue with frames from the engine.
    /// Fills the send queue. Returns whether the queue is full (a packet is waiting for room).
    /// Seek / skip / stop: the audio already queued (up to the queue depth, 300 ms) is dropped so
    /// the change is heard at once, and RTP sequence and timestamp go back by as many packets, so
    /// the listener sees the stream continue without a gap. The transport and DAVE nonces are not
    /// rewound (they stay unique; a dropped packet was never sent). Returns the packets dropped.
    pub fn flush(&mut self, now: Instant) -> usize {
        let Some(p) = self.producer.as_mut() else {
            return 0;
        };
        let n = p.sender.flush() + usize::from(p.pending.take().is_some());
        p.dropped(n, now);
        n
    }

    /// Pause / volume / filters: the queued packets are taken back and the engine makes their
    /// audio again from the same source frames, now paused or with the new settings, so the change
    /// is heard at once and nothing of the track is skipped. Only the newest packets the track can
    /// make again are taken (see [`takeable`]): right after a track change the end of the previous
    /// one is still heard first. If the engine cannot (see [`Engine::rewind`]) the packets go back
    /// into the queue unchanged. Returns the packets dropped.
    pub fn take_back(&mut self, engine: &mut Engine, volume_only: bool, now: Instant) -> usize {
        let Some(p) = self.producer.as_mut() else {
            return 0;
        };
        let mut packets = p.sender.take_queued();
        packets.extend(p.pending.take());
        let n = packets.len();
        let (taken, audio) = if p.made.len() >= n {
            takeable(
                p.made.range(p.made.len() - n..).copied(),
                engine.current_track(),
            )
        } else {
            (0, 0)
        };
        let dropped = taken > 0 && engine.rewind(audio, volume_only);
        if dropped {
            packets.truncate(n - taken);
        }
        // The rest back as they were: the queue was emptied above, so all fit but the one that
        // was waiting, which waits again (it is the last).
        for packet in packets {
            if let Err(packet) = p.sender.push(packet) {
                p.pending = Some(packet);
            }
        }
        if !dropped {
            return 0;
        }
        p.dropped(taken, now);
        taken
    }

    pub fn produce(&mut self, engine: &mut Engine, now: Instant) -> bool {
        let key_ready = self.key_ready();
        let Connection { producer, dave, .. } = self;
        let Some(p) = producer.as_mut() else {
            return false;
        };
        p.production_interval
            .record(now.saturating_duration_since(p.last_production).as_micros() as u64);
        p.last_production = now;
        // First the packet that could not enter the queue; then new frames until the queue is full.
        if let Some(packet) = p.pending.take() {
            if let Err(packet) = p.sender.push(packet) {
                p.pending = Some(packet);
                return true;
            }
            p.queued_until = p.queued_until.max(now) + FRAME;
        }
        // At most a few frames per call; the queue fills over the next calls (5 ms apart). After a
        // take-back a whole queue is made again: when many players do that at once (a bot
        // changing the volume everywhere) each one's first frames go out before anyone's last,
        // instead of every queue standing empty until all are done (200 players: ~65 ms gap).
        let mut made_now = 0;
        while made_now < PRODUCE_AT_ONCE
            && let Some(frame) = engine.next_frame_queued(
                key_ready,
                now,
                p.queued_until.saturating_duration_since(now),
            )
        {
            let made = match frame {
                Frame::Audio(_) => Made::Audio(engine.last_frame_track()),
                Frame::Silence => Made::Silence,
            };
            let payload = match frame {
                Frame::Audio(v) => match dave.as_mut() {
                    None => {
                        p.audio_frames += 1;
                        v
                    }
                    Some(d) => match d.encryptor.as_mut().map(|s| s.encrypt_opus(&v)) {
                        Some(Ok(encrypted)) => {
                            p.audio_frames += 1;
                            encrypted
                        }
                        Some(Err(e)) => {
                            warn!("DAVE encryption: {e:?}");
                            p.silence_frames += 1;
                            SILENCE.to_vec()
                        }
                        None => {
                            p.silence_frames += 1;
                            SILENCE.to_vec()
                        }
                    },
                },
                Frame::Silence => {
                    p.silence_frames += 1;
                    SILENCE.to_vec()
                }
            };
            let header = p.rtp.next_header(FRAME_SAMPLES);
            let packet = match p.transport.seal(&header, &payload) {
                Ok(packet) => packet,
                Err(e) => {
                    warn!("transport encryption: {e:?}");
                    continue;
                }
            };
            if p.made.len() >= MADE {
                p.made.pop_front();
            }
            p.made.push_back(made);
            made_now += 1;
            if let Err(packet) = p.sender.push(packet) {
                p.pending = Some(packet);
                break;
            }
            p.queued_until = p.queued_until.max(now) + FRAME;
        }
        p.pending.is_some()
    }
}

/// Passes a voice gateway event to the DAVE session.
fn dave_event(
    dave: &mut Option<DaveSession>,
    e: &Event,
    user: u64,
    channel: u64,
) -> (Vec<Output>, Vec<Notification>) {
    match e {
        Event::Incoming(v) => {
            let op = v["op"].as_u64().unwrap_or(255) as u8;
            if op == opcode::SESSION_DESCRIPTION {
                let version = v["d"]["dave_protocol_version"].as_u64().unwrap_or(0) as u16;
                if version > 0 && dave.is_none() {
                    let (session, out) = DaveSession::new(version, user, channel);
                    *dave = Some(session);
                    return (out, vec![Notification::KeyPackageSent]);
                }
            }
            match (dave.as_mut(), op) {
                (Some(d), 21 | 22 | 24) => d.json(op, &v["d"]),
                _ => (vec![], vec![]),
            }
        }
        Event::IncomingBinary { op, payload, .. } => match dave.as_mut() {
            Some(d) => d.binary(*op, payload),
            None => (vec![], vec![]),
        },
        _ => (vec![], vec![]),
    }
}

fn log_dave_notification(n: &Notification) {
    match n {
        Notification::Epoch {
            epoch,
            members,
            transition,
            our_commit,
        } => info!(
            epoch,
            member_count = members.len(),
            members = ?members,
            transition,
            our_commit,
            "DAVE: new epoch"
        ),
        Notification::Error { reason } => warn!(%reason, "DAVE error"),
        other => debug!(notification = ?other, "DAVE"),
    }
}

/// Short summary of voice gateway events (heartbeats are not logged).
fn log_event(e: &Event) {
    match e {
        Event::Incoming(v) => {
            let op = v["op"].as_u64().unwrap_or(255) as u8;
            let d = &v["d"];
            match op {
                opcode::HEARTBEAT_ACK => {}
                opcode::READY => info!(ssrc = %d["ssrc"], modes = %d["modes"], "Ready"),
                opcode::SESSION_DESCRIPTION => info!(
                    mode = %d["mode"],
                    dave_protocol_version = %d["dave_protocol_version"],
                    "Session Description"
                ),
                _ => debug!(op, name = opcode::name(op), d = %d, "incoming"),
            }
        }
        Event::Outgoing(v) => {
            let op = v["op"].as_u64().unwrap_or(255) as u8;
            if op != opcode::HEARTBEAT {
                debug!(op, name = opcode::name(op), "outgoing");
            }
        }
        Event::IncomingBinary { seq, op, payload } => {
            debug!(
                seq,
                op,
                name = opcode::name(*op),
                len = payload.len(),
                "incoming binary"
            )
        }
        Event::OutgoingBinary { op, payload } => {
            debug!(
                op,
                name = opcode::name(*op),
                len = payload.len(),
                "outgoing binary"
            )
        }
        Event::UdpReady { server, ssrc, .. } => info!(%server, ssrc, "UDP ready"),
        Event::IpDiscovered {
            external_address,
            external_port,
            ..
        } => debug!(
            external = %format!("{external_address}:{external_port}"),
            "IP discovery"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_voice::close_code::{Action, interpret};

    fn close(code: Option<u16>, reason: &str, by_us: bool) -> Close {
        let (meaning, action) = code.map_or(("dropped", Action::Unknown), interpret);
        Close {
            code,
            reason: reason.into(),
            meaning,
            action,
            closed_by_us: by_us,
        }
    }

    #[test]
    fn only_the_new_tracks_part_of_the_queue_is_taken_back() {
        use Made::{Audio, Silence};
        let new = Some(2);
        // After a skip: the old track's last frames, its fade-out, silence while the new one
        // loaded, then the new one.
        let queue = [Audio(Some(1)), Audio(None), Silence, Audio(new), Audio(new)];
        assert_eq!(takeable(queue.into_iter(), new), (3, 2));
        // All of it the loaded track's (and silence while paused).
        let queue = [Audio(new), Silence, Audio(new)];
        assert_eq!(takeable(queue.into_iter(), new), (3, 2));
        // The newest frame is a previous track's: nothing.
        assert_eq!(
            takeable([Audio(new), Audio(Some(1))].into_iter(), new),
            (0, 0)
        );
        // No track loaded (stopped): silence only.
        assert_eq!(
            takeable([Audio(Some(1)), Silence].into_iter(), None),
            (1, 0)
        );
    }

    #[test]
    fn close_mapping() {
        // When the bot session is renewed Discord closes the old connection with 4006: remote.
        assert_eq!(
            close_event(&Ok(close(Some(4006), "", false))),
            PlayerEvent::VoiceClosed {
                code: 4006,
                reason: String::new(),
                by_remote: true
            }
        );
        // We closed it because of new voice info.
        assert_eq!(
            close_event(&Ok(close(Some(1000), "", true))),
            PlayerEvent::VoiceClosed {
                code: 1000,
                reason: String::new(),
                by_remote: false
            }
        );
        // A drop without a close frame and a failure to connect are 1006.
        assert!(matches!(
            close_event(&Ok(close(None, "stream ended", false))),
            PlayerEvent::VoiceClosed { code: 1006, by_remote: true, ref reason } if reason == "stream ended"
        ));
        assert!(matches!(
            close_event(&Err("could not connect".into())),
            PlayerEvent::VoiceClosed { code: 1006, .. }
        ));
    }

    #[test]
    fn dave_session_is_set_up_by_session_description() {
        let mut dave = None;
        let sd = |version: u64| {
            Event::Incoming(json!({"op": 4, "d": {"dave_protocol_version": version, "mode": "m"}}))
        };
        let (out, _) = dave_event(&mut dave, &sd(0), 1, 2);
        assert!(out.is_empty() && dave.is_none(), "version 0: no DAVE");
        let (out, n) = dave_event(&mut dave, &sd(1), 1, 2);
        assert_eq!(n, vec![Notification::KeyPackageSent]);
        assert!(matches!(out.as_slice(), [Output::Binary { op: 26, .. }]));
        assert_eq!(dave.as_ref().map(|d| d.channel), Some(2));
    }
}
