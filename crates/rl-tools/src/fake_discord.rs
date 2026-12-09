//! `rl-tools fake-discord`: fake Discord voice server for load tests.
//!
//! - WebSocket (unencrypted `ws://`; `wss://` with `--tls cert.pem key.pem` — because Lavalink
//!   only connects over `wss://`): Hello → Identify → Ready → (UDP IP discovery) →
//!   Select Protocol → Session Description (`aead_aes256_gcm_rtpsize`, `dave_protocol_version`
//!   0) ; Heartbeat → Heartbeat ACK.
//! - `--index file.webm`: where the listener is in that file. Unchanged source packets (volume
//!   100, no filter, no DAVE: the engine passes them through byte for byte) are looked up in the
//!   file; per guild a `{"type": "probe", "guild", "t_ms", "state", "pos_ms"}` line is written
//!   when the state changes (`source`, `silence`, `modified`: audio not found in the file) or the
//!   position does not follow on (a seek, a new track). `rl-tools latency` drives the commands.
//! - `--dave`: `dave_protocol_version` 1 and the gateway's side of the DAVE handshake, with one
//!   listener in the channel: op 25 (external sender), op 27 adding the listener once the client's
//!   op 26 arrives, op 29 announcing the client's op 28 commit, op 22 once the client is ready
//!   (op 23). The client then encrypts every audio frame for a two-member group; the UDP side
//!   counts frames that carry the DAVE trailer (`dave_frames`).
//! - UDP (one socket, one thread): answers IP discovery; counts RTP packets per SSRC, measures
//!   loss from the sequence number and stalls from the arrival interval, and tries to decrypt
//!   every packet with the connection's key (is the encryption right).
//!
//! First audio: the first audio packet (a packet that is not a silence frame) after more than
//! 200 ms without audio on a stream is written as a `{"type": "fake-first-audio", "guild", "t_ms"}`
//! line (guild is the `server_id` from Identify); matched with the drivers' `play` lines it gives
//! "play command to first audio at the listener" (`tools/load/first_audio.py`).
//!
//! Audio gaps (track changes): audio after silence frames, or after more than 60 ms without
//! audio, also gives a `{"type": "fake-audio-gap", "guild", "gap_ms", "silence_packets"}` line:
//! the time from the last audio packet to this one, and the silence frames in between.
//!
//! Every second one JSON line to stdout: that second's stream count, packets, expected packets
//! (streams × 50), loss, number of intervals longer than 40 ms, interval percentiles and the
//! longest interval.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use rl_dave::tls::Tls;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

/// RTP packets received and audio (not silence) packets decrypted since the start, for the
/// stats endpoint of `rl-tools compat`.
pub static RTP_PACKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static AUDIO_PACKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct Options {
    pub listen: String,
    pub udp: String,
    /// `(certificate PEM, key PEM)`: `wss://` if given.
    pub tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// Negotiate DAVE (protocol 1) and act as its gateway.
    pub dave: bool,
    /// A WebM file whose packets the listener looks up (`probe` lines).
    pub index: Option<std::path::PathBuf>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            listen: "127.0.0.1:2350".into(),
            udp: "127.0.0.1:2351".into(),
            tls: None,
            dave: false,
            index: None,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--listen" => a.listen = value()?.clone(),
                "--udp" => a.udp = value()?.clone(),
                "--tls" => {
                    let cert = value()?.into();
                    let key = it.next().context("--tls cert.pem key.pem")?.into();
                    a.tls = Some((cert, key));
                }
                "--dave" => a.dave = true,
                "--index" => a.index = Some(value()?.into()),
                d => anyhow::bail!("unknown option: {d}"),
            }
        }
        Ok(a)
    }
}

/// The connection's transport key and guild (SSRC → (key, guild)).
type Keys = Arc<Mutex<HashMap<u32, ([u8; 32], u64)>>>;

/// The first audio packet after this much time without audio counts as "first audio".
const AUDIO_GAP: Duration = Duration::from_millis(200);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Test key: not secret, derived from the SSRC.
fn key(ssrc: u32) -> [u8; 32] {
    let mut a = [0u8; 32];
    for (i, b) in a.iter_mut().enumerate() {
        *b = (ssrc.rotate_left(i as u32) as u8) ^ (i as u8).wrapping_mul(37);
    }
    a
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let udp_addr: SocketAddr = a.udp.parse().context("--udp address")?;
    let keys: Keys = Arc::default();
    let socket = udp_socket(udp_addr)?;
    let k2 = keys.clone();
    let index = match &a.index {
        Some(path) => Some(packet_index(path)?),
        None => None,
    };
    std::thread::Builder::new()
        .name("fake-udp".into())
        .spawn(move || udp_loop(socket, k2, index))?;

    let tls = match &a.tls {
        Some((c, k)) => Some(tls_acceptor(c, k)?),
        None => None,
    };
    let listener = TcpListener::bind(&a.listen)
        .await
        .with_context(|| format!("cannot listen on {}", a.listen))?;
    info!(ws = %a.listen, udp = %udp_addr, tls = tls.is_some(), "fake Discord voice server ready");
    let counter = Arc::new(AtomicU32::new(1000));
    loop {
        let (tcp, _) = listener.accept().await?;
        let _ = tcp.set_nodelay(true);
        let (counter, keys, tls, dave) = (counter.clone(), keys.clone(), tls.clone(), a.dave);
        tokio::spawn(async move {
            let ssrc = counter.fetch_add(1, Ordering::Relaxed);
            let result = match tls {
                Some(t) => match t.accept(tcp).await {
                    Ok(stream) => connection(stream, ssrc, udp_addr, keys.clone(), dave).await,
                    Err(e) => Err(anyhow::anyhow!("TLS: {e}")),
                },
                None => connection(tcp, ssrc, udp_addr, keys.clone(), dave).await,
            };
            if let Err(e) = result {
                warn!(ssrc, "connection: {e:#}");
            }
            keys.lock().unwrap().remove(&ssrc);
        });
    }
}

/// UDP socket with a large receive buffer (so packets are not dropped with thousands of streams).
fn udp_socket(addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    let s = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    let _ = s.set_recv_buffer_size(64 * 1024 * 1024);
    s.bind(&addr.into())?;
    info!(
        buffer_kb = s.recv_buffer_size().unwrap_or(0) / 1024,
        "UDP receive buffer"
    );
    Ok(s.into())
}

fn tls_acceptor(
    cert: &std::path::Path,
    key: &std::path::Path,
) -> anyhow::Result<tokio_rustls::TlsAcceptor> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    rl_voice::init_tls();
    let chain = CertificateDer::pem_file_iter(cert)
        .context("certificate")?
        .collect::<Result<Vec<_>, _>>()
        .context("certificate PEM")?;
    let key = PrivateKeyDer::from_pem_file(key).context("key PEM")?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// The listener's user id in the fake DAVE group.
const LISTENER: u64 = 2;
/// The transition the fake gateway announces the client's commit with.
const TRANSITION: u16 = 1;

/// The voice gateway's side of DAVE for one connection.
struct Gateway {
    /// External sender signing key and its encoded `ExternalSender`.
    private: [u8; 32],
    external_sender: Vec<u8>,
    channel: u64,
    /// Server → client binary sequence number.
    seq: u16,
}

impl Gateway {
    fn new(channel: u64) -> Self {
        let (private, public) = rl_dave::crypto::generate_signature_key();
        let external_sender = rl_dave::mls::ExternalSender {
            signature_key: public,
            credential: rl_dave::mls::Credential { identity: vec![0] },
        }
        .to_bytes();
        Gateway {
            private,
            external_sender,
            channel,
            seq: 0,
        }
    }

    fn frame(&mut self, op: u8, payload: &[u8]) -> Message {
        self.seq = self.seq.wrapping_add(1);
        let mut v = self.seq.to_be_bytes().to_vec();
        v.push(op);
        v.extend_from_slice(payload);
        Message::binary(v)
    }

    /// op 27: a proposal adding a fresh listener's key package (epoch 0).
    fn add_listener(&mut self) -> anyhow::Result<Message> {
        use rl_dave::mls::{Content, FramedContent, KeyPackage, MlsMessage, Proposal, Sender};
        let (_, outputs) = rl_dave::session::DaveSession::new(1, LISTENER, self.channel);
        let package = outputs
            .into_iter()
            .find_map(|o| match o {
                rl_dave::session::Output::Binary { op, payload }
                    if op == rl_dave::session::OP_KEY_PACKAGE =>
                {
                    Some(payload)
                }
                _ => None,
            })
            .context("listener key package")?;
        let content = FramedContent {
            group_id: self.channel.to_be_bytes().to_vec(),
            epoch: 0,
            sender: Sender::External(0),
            authenticated_data: vec![],
            content: Content::Proposal(Proposal::Add(
                KeyPackage::from_bytes(&package).map_err(|e| anyhow::anyhow!("{e:?}"))?,
            )),
        };
        let message =
            rl_dave::protection::build_public_message(content, &self.private, None, None, None)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let payload =
            rl_dave::dave::Proposals::Append(vec![MlsMessage::Public(message)]).to_bytes();
        Ok(self.frame(27, &payload))
    }

    /// op 29: the client's commit (op 28 is commit ‖ welcome), announced for `TRANSITION`.
    fn announce(&mut self, commit_welcome: &[u8]) -> anyhow::Result<Message> {
        let mut r = rl_dave::tls::Reader::new(commit_welcome);
        rl_dave::mls::MlsMessage::decode(&mut r).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let commit = &commit_welcome[..commit_welcome.len() - r.remaining()];
        let mut payload = TRANSITION.to_be_bytes().to_vec();
        payload.extend_from_slice(commit);
        Ok(self.frame(29, &payload))
    }
}

async fn connection<S>(
    tcp: S,
    ssrc: u32,
    udp: SocketAddr,
    keys: Keys,
    dave: bool,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut ws = tokio_tungstenite::accept_async(tcp).await?;
    let send = |v: Value| Message::text(v.to_string());
    let mut guild = 0u64;
    let mut gateway: Option<Gateway> = None;
    ws.send(send(json!({"op": 8, "d": {"heartbeat_interval": 13750.0}})))
        .await?;
    while let Some(m) = ws.next().await {
        let v: Value = match m? {
            Message::Text(t) => serde_json::from_str(t.as_str())?,
            Message::Binary(b) if !b.is_empty() => {
                // Client → server: [opcode][payload].
                let reply = match (gateway.as_mut(), b[0]) {
                    (Some(g), 26) => Some(g.add_listener()?),
                    (Some(g), 28) => Some(g.announce(&b[1..])?),
                    _ => None,
                };
                if let Some(r) = reply {
                    ws.send(r).await?;
                }
                continue;
            }
            Message::Close(_) => break,
            _ => continue,
        };
        let reply = match v["op"].as_u64() {
            // Identify
            Some(0) => {
                guild = v["d"]["server_id"]
                    .as_str()
                    .and_then(|g| g.parse().ok())
                    .unwrap_or(0);
                Some(json!({"op": 2, "d": {
                "ssrc": ssrc, "ip": udp.ip().to_string(), "port": udp.port(),
                "modes": ["aead_aes256_gcm_rtpsize"], "heartbeat_interval": 1
                }}))
            }
            // Select Protocol
            Some(1) => {
                let k = key(ssrc);
                keys.lock().unwrap().insert(ssrc, (k, guild));
                let description = json!({"op": 4, "d": {
                    "mode": "aead_aes256_gcm_rtpsize", "secret_key": k.to_vec(),
                    "dave_protocol_version": u8::from(dave)
                }});
                if dave {
                    // The load tool's channel is the guild + 7 (`load.rs`).
                    let mut g = Gateway::new(guild + 7);
                    ws.send(send(description)).await?;
                    let es = g.external_sender.clone();
                    ws.send(g.frame(25, &es)).await?;
                    gateway = Some(g);
                    None
                } else {
                    Some(description)
                }
            }
            // Ready for transition → execute it.
            Some(23) if gateway.is_some() => {
                Some(json!({"op": 22, "d": {"transition_id": v["d"]["transition_id"]}}))
            }
            // Heartbeat
            Some(3) => Some(json!({"op": 6, "d": {"t": v["d"]["t"]}})),
            _ => None,
        };
        if let Some(r) = reply {
            ws.send(send(r)).await?;
        }
    }
    Ok(())
}

/// Per-stream state.
struct Stream {
    last: Instant,
    last_seq: u16,
}

/// A one-second window.
#[derive(Default)]
struct Window {
    packets: u64,
    lost: u64,
    out_of_order: u64,
    undecryptable: u64,
    long_gaps: u64,
    /// Audio frames carrying the DAVE trailer.
    dave_frames: u64,
    max_us: u64,
    /// 1 ms buckets, 0..=200 ms (the last bucket is overflow).
    buckets: Vec<u64>,
    streams: std::collections::HashSet<u32>,
}

impl Window {
    fn new() -> Self {
        Window {
            buckets: vec![0; 202],
            ..Default::default()
        }
    }

    fn percentile(&self, ratio: f64) -> u64 {
        let total: u64 = self.buckets.iter().sum();
        if total == 0 {
            return 0;
        }
        let target = ((total as f64) * ratio).ceil() as u64;
        let mut sum = 0;
        for (i, b) in self.buckets.iter().enumerate() {
            sum += b;
            if sum >= target {
                return i as u64;
            }
        }
        201
    }
}

/// Opus packet bytes → time in the file (ms). A packet that occurs more than once keeps its first
/// time.
type PacketIndex = HashMap<Vec<u8>, u64>;

fn packet_index(path: &std::path::Path) -> anyhow::Result<PacketIndex> {
    let data = std::fs::read(path).with_context(|| format!("{}", path.display()))?;
    let mut parser = rl_media::webm::Parser::new();
    parser.feed(&data);
    let mut index = PacketIndex::new();
    while let Some(b) = parser.next_block().map_err(|e| anyhow::anyhow!("{e:?}"))? {
        index
            .entry(b.data)
            .or_insert(b.time_ns.max(0) as u64 / 1_000_000);
    }
    info!(packets = index.len(), "packet index");
    Ok(index)
}

/// What the listener of one stream last heard (`--index`).
#[derive(PartialEq)]
enum Heard {
    Silence,
    Source(u64),
    Modified,
    /// Modified audio that decodes to (nearly) nothing: volume 0.
    Quiet,
}

/// Below this RMS a modified frame counts as quiet (about −60 dBFS).
const QUIET_RMS: f32 = 1e-3;

/// Per stream: what was heard last and the decoder of the modified frames (a listener's own).
#[derive(Default)]
struct Listener {
    heard: HashMap<u32, Heard>,
    decoders: HashMap<u32, opus::Decoder>,
    pcm: Vec<f32>,
}

fn probe(l: &mut Listener, index: &PacketIndex, ssrc: u32, guild: u64, payload: &[u8]) {
    let now = if payload == rl_dave::frame::SILENCE {
        Heard::Silence
    } else {
        match index.get(payload) {
            Some(&t) => Heard::Source(t),
            None => {
                // Decoded by a decoder that sees every frame of the stream from here on (only
                // the level is looked at, a cold start does not matter after a frame).
                let d = l.decoders.entry(ssrc).or_insert_with(|| {
                    opus::Decoder::new(48_000, opus::Channels::Stereo).expect("Opus decoder")
                });
                l.pcm.resize(5760 * 2, 0.0);
                match d.decode_float(payload, &mut l.pcm, false) {
                    Ok(n) if n > 0 => {
                        let s = &l.pcm[..n * 2];
                        let rms = (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
                        if rms < QUIET_RMS {
                            Heard::Quiet
                        } else {
                            Heard::Modified
                        }
                    }
                    _ => Heard::Modified,
                }
            }
        }
    };
    let heard = &mut l.heard;
    let previous = heard.get(&ssrc);
    let follows = match (previous, &now) {
        (Some(Heard::Source(a)), Heard::Source(b)) => b.saturating_sub(*a) <= 40 && b >= a,
        (Some(a), b) => a == b,
        (None, _) => false,
    };
    if !follows {
        let (state, pos) = match now {
            Heard::Silence => ("silence", None),
            Heard::Source(t) => ("source", Some(t)),
            Heard::Modified => ("modified", None),
            Heard::Quiet => ("quiet", None),
        };
        println!(
            "{}",
            json!({"type": "probe", "guild": guild, "ssrc": ssrc, "t_ms": now_ms(),
                   "state": state, "pos_ms": pos})
        );
    }
    heard.insert(ssrc, now);
}

fn udp_loop(socket: UdpSocket, keys: Keys, index: Option<PacketIndex>) {
    let mut heard = Listener::default();
    let mut buffer = vec![0u8; 2048];
    let mut streams: HashMap<u32, Stream> = HashMap::new();
    let mut key_cache: HashMap<u32, ([u8; 32], u64)> = HashMap::new();
    // SSRC → time of the last audio (not silence) packet.
    let mut last_audio: HashMap<u32, Instant> = HashMap::new();
    // SSRC → silence packets since the last audio packet.
    let mut silence_since: HashMap<u32, u64> = HashMap::new();
    let mut w = Window::new();
    let mut window_start = Instant::now();
    let mut total_packets: u64 = 0;
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));
    loop {
        let received = socket.recv_from(&mut buffer);
        let now = Instant::now();
        if let Ok((n, from)) = received {
            let data = &buffer[..n];
            if n == rl_voice::ip_discovery::PACKET_SIZE && data[0..2] == [0, 1] {
                // IP discovery: send the sender's address back.
                let mut r = [0u8; rl_voice::ip_discovery::PACKET_SIZE];
                r[0..2].copy_from_slice(&2u16.to_be_bytes());
                r[2..4].copy_from_slice(&70u16.to_be_bytes());
                r[4..8].copy_from_slice(&data[4..8]);
                let ip = from.ip().to_string();
                r[8..8 + ip.len()].copy_from_slice(ip.as_bytes());
                r[72..74].copy_from_slice(&from.port().to_be_bytes());
                let _ = socket.send_to(&r, from);
            } else if n >= 12 && data[0] & 0xC0 == 0x80 {
                let seq = u16::from_be_bytes([data[2], data[3]]);
                let ssrc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
                w.packets += 1;
                total_packets += 1;
                RTP_PACKETS.fetch_add(1, Ordering::Relaxed);
                w.streams.insert(ssrc);
                match streams.get_mut(&ssrc) {
                    Some(s) => {
                        let diff = seq.wrapping_sub(s.last_seq);
                        if diff == 0 || diff > 0x8000 {
                            w.out_of_order += 1;
                        } else {
                            w.lost += u64::from(diff - 1);
                            let us = now.duration_since(s.last).as_micros() as u64;
                            w.buckets[((us / 1000) as usize).min(201)] += 1;
                            if us > 40_000 {
                                w.long_gaps += 1;
                            }
                            w.max_us = w.max_us.max(us);
                            s.last_seq = seq;
                            s.last = now;
                        }
                    }
                    None => {
                        streams.insert(
                            ssrc,
                            Stream {
                                last: now,
                                last_seq: seq,
                            },
                        );
                    }
                }
                let k = match key_cache.get(&ssrc) {
                    Some(k) => Some(*k),
                    None => {
                        let k = keys.lock().unwrap().get(&ssrc).copied();
                        if let Some(k) = k {
                            key_cache.insert(ssrc, k);
                        }
                        k
                    }
                };
                match k.map(|(k, g)| (rl_voice::rtp::open(&k, data), g)) {
                    Some((Ok(payload), guild)) => {
                        if let Some(index) = &index {
                            probe(&mut heard, index, ssrc, guild, &payload);
                        }
                        if payload == rl_dave::frame::SILENCE {
                            *silence_since.entry(ssrc).or_default() += 1;
                        } else {
                            AUDIO_PACKETS.fetch_add(1, Ordering::Relaxed);
                            if payload.ends_with(&rl_dave::frame::MAGIC) {
                                w.dave_frames += 1;
                            }
                            let silent = silence_since.remove(&ssrc).unwrap_or(0);
                            if let Some(t) = last_audio.get(&ssrc) {
                                let gap = now.duration_since(*t);
                                if silent > 0 || gap > Duration::from_millis(60) {
                                    println!(
                                        "{}",
                                        json!({"type": "fake-audio-gap", "guild": guild, "ssrc": ssrc,
                                               "gap_ms": gap.as_millis() as u64,
                                               "silence_packets": silent, "t_ms": now_ms()})
                                    );
                                }
                            }
                            let first = last_audio
                                .get(&ssrc)
                                .is_none_or(|t| now.duration_since(*t) > AUDIO_GAP);
                            if first {
                                println!(
                                    "{}",
                                    json!({"type": "fake-first-audio", "guild": guild, "ssrc": ssrc,
                                           "t_ms": now_ms()})
                                );
                            }
                            last_audio.insert(ssrc, now);
                        }
                    }
                    _ => w.undecryptable += 1,
                }
            }
        }
        if now.duration_since(window_start) >= Duration::from_secs(1) {
            let secs = now.duration_since(window_start).as_secs_f64();
            // Forget streams without packets for 3 s (connection closed).
            streams.retain(|_, s| now.duration_since(s.last) < Duration::from_secs(3));
            key_cache.retain(|s, _| streams.contains_key(s));
            last_audio.retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));
            let stream_count = w.streams.len() as u64;
            println!(
                "{}",
                json!({
                    "type": "fake-second",
                    "t_ms": now_ms(),
                    "streams": stream_count,
                    "packets": w.packets,
                    "expected": (stream_count as f64 * 50.0 * secs).round() as u64,
                    "lost": w.lost,
                    "out_of_order": w.out_of_order,
                    "undecryptable": w.undecryptable,
                    "long_gaps": w.long_gaps,
                    "dave_frames": w.dave_frames,
                    "p50_ms": w.percentile(0.50),
                    "p99_ms": w.percentile(0.99),
                    "p999_ms": w.percentile(0.999),
                    "max_ms": w.max_us as f64 / 1000.0,
                    "total_packets": total_packets,
                })
            );
            w = Window::new();
            window_start = now;
        }
    }
}
