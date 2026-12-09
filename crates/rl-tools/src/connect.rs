//! `rl-tools connect`: joins a voice channel through the Discord main gateway with the test
//! bot's token, hands the received voice info to the audio engine (`rl-player::Player`) and
//! plays the requested track. Writes the engine's events, state and the M4 send metrics to the
//! log and to JSONL (since M7 the live regression test of the engine).
//!
//! The main gateway part is only test scaffolding: normally the bot provides the voice info
//! (Lavalink `voice` PATCH). A single Identify is sent, there is no retry loop (so the bot's
//! daily IDENTIFY quota is not burnt). If the voice server / session changes (VOICE_*), the new
//! voice info is handed to the engine: the connection is renewed, the track continues.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use rl_player::metrics::{Metrics, minute_diff};
use rl_player::{EndReason, Player, PlayerEvent, Shared, TrackSource, VoiceInfo};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{info, warn};

use crate::record::Recorder;
use crate::script::{Command, parse_script};
use rl_youtube::youtube::{Target, YouTube, identify};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// GUILDS (1) + GUILD_VOICE_STATES (128).
const INTENTS: u64 = 129;

pub struct Options {
    pub env: PathBuf,
    pub guild: String,
    pub channel: String,
    pub dave: u8,
    pub duration: Duration,
    pub output: PathBuf,
    /// M3: Ogg Opus file to play once connected (20 ms frames).
    pub play: Option<PathBuf>,
    /// M6: YouTube search or URL (the first result / selected track is played).
    pub yt: Option<String>,
    /// M6: yt-cipher `.env` file (for ciphered URLs; without it only plain-URL clients).
    pub cipher_env: Option<PathBuf>,
    /// M8: signature solver `local` | `yt-cipher` (default: yt-cipher if `--cipher-env` is given).
    pub signature_solver: Option<String>,
    /// M6: only these clients for the audio URL (e.g. ANDROID: itag 18 fallback path).
    pub yt_clients: Vec<rl_youtube::innertube::Client>,
    /// M4: restart when the track ends (for long measurements). With `--play` the file is
    /// repeated in memory (no gap at the loop boundary); with a network source the track is
    /// played again when it ends.
    pub looping: bool,
    /// M4: depth of the send queue (frames ready ahead; 15 = 300 ms).
    pub depth: usize,
    /// M5: WebM/Opus (or .mp4/.m4a) URL to play from the network (http/https).
    pub url: Option<String>,
    /// M5: timed commands (since the first audio).
    pub commands: Vec<(Duration, Command)>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            // A bot's .env with DISCORD_TOKEN (and the bot's id); guild and channel are required.
            env: PathBuf::from(".env"),
            guild: String::new(),
            channel: String::new(),
            dave: 1,
            duration: Duration::from_secs(600),
            output: PathBuf::from("records/voice.jsonl"),
            play: None,
            looping: false,
            depth: 15,
            url: None,
            yt: None,
            cipher_env: None,
            signature_solver: None,
            yt_clients: Vec::new(),
            commands: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(option) = it.next() {
            let mut value = || it.next().with_context(|| format!("{option} needs a value"));
            match option.as_str() {
                "--env" => a.env = PathBuf::from(value()?),
                "--guild" => a.guild = value()?.clone(),
                "--channel" => a.channel = value()?.clone(),
                "--dave" => a.dave = value()?.parse().context("--dave must be 0 or 1")?,
                "--duration" => {
                    a.duration =
                        Duration::from_secs(value()?.parse().context("--duration needs seconds")?)
                }
                "--output" => a.output = PathBuf::from(value()?),
                "--play" => a.play = Some(PathBuf::from(value()?)),
                "--loop" => a.looping = true,
                "--url" => a.url = Some(value()?.clone()),
                "--yt" => a.yt = Some(value()?.clone()),
                "--cipher-env" => a.cipher_env = Some(PathBuf::from(value()?)),
                "--signature-solver" => {
                    a.signature_solver = Some(signature_solver_choice(value()?)?)
                }
                "--yt-clients" => {
                    a.yt_clients = value()?
                        .split(',')
                        .map(|x| {
                            rl_youtube::innertube::Client::from_name(x.trim())
                                .with_context(|| format!("client: {x}"))
                        })
                        .collect::<anyhow::Result<_>>()?
                }
                "--commands" => a.commands = parse_script(value()?)?,
                "--depth" => a.depth = value()?.parse().context("--depth needs a number")?,
                other => bail!("unknown option: {other}"),
            }
        }
        let source_count = [a.play.is_some(), a.url.is_some(), a.yt.is_some()]
            .iter()
            .filter(|x| **x)
            .count();
        if source_count > 1 {
            bail!("only one of --play, --url and --yt can be given");
        }
        if a.guild.is_empty() || a.channel.is_empty() {
            bail!("--guild <id> and --channel <voice channel id> are required");
        }
        Ok(a)
    }
}

/// Reads `DISCORD_TOKEN` from the `.env` file (BOM and quotes are stripped). The value is not logged.
pub fn read_token(path: &Path) -> anyhow::Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    extract_token(&text).with_context(|| format!("no DISCORD_TOKEN in {}", path.display()))
}

fn extract_token(text: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| line.trim().strip_prefix("DISCORD_TOKEN="))
        .map(|d| d.trim().trim_matches('"').trim_matches('\'').to_owned())
        .filter(|d| !d.is_empty())
}

/// Main gateway session: heartbeat state and the last sequence number.
struct MainGateway {
    ws: Socket,
    last_s: Option<u64>,
}

impl MainGateway {
    async fn send(&mut self, v: Value) -> anyhow::Result<()> {
        self.ws
            .send(Message::text(v.to_string()))
            .await
            .context("cannot write to the main gateway")
    }

    async fn heartbeat(&mut self) -> anyhow::Result<()> {
        let s = self.last_s;
        self.send(json!({ "op": 1, "d": s })).await
    }

    /// Reads one message; answers heartbeat requests (op 1) itself. Error if closed.
    async fn read(&mut self) -> anyhow::Result<Value> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str())?;
                    if let Some(s) = v["s"].as_u64() {
                        self.last_s = Some(s);
                    }
                    if v["op"] == 1 {
                        self.heartbeat().await?;
                        continue;
                    }
                    return Ok(v);
                }
                Some(Ok(Message::Close(c))) => bail!(
                    "main gateway closed: {:?}",
                    c.map(|c| (u16::from(c.code), c.reason.to_string()))
                ),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e).context("cannot read the main gateway"),
                None => bail!("main gateway stream ended"),
            }
        }
    }
}

/// Main gateway record: large dispatches (GUILD_CREATE…) by name only, VOICE_* with body
/// (voice token hidden).
fn main_record(v: &Value) -> Value {
    let t = v["t"].as_str();
    let mut line = json!({ "source": "main", "op": v["op"], "t": t });
    if matches!(t, Some("VOICE_STATE_UPDATE") | Some("VOICE_SERVER_UPDATE")) {
        let mut d = v["d"].clone();
        if d.get("token").is_some() {
            d["token"] = json!("***");
        }
        line["d"] = d;
    }
    line
}

/// Minute report: sent/nulled/deficit of the last minute (Lavalink frameStats meaning) and the
/// longest send interval seen in that minute. `previous`: the same sender's previous measurement.
fn minute_report(m: &Metrics, previous: Option<&Metrics>, record: &Recorder) {
    let st = &m.send_stats;
    let p = previous.map(|p| &p.send_stats);
    let diff = minute_diff(st, p);
    let (ticks, a40, a100) = match p {
        Some(p) => (
            st.ticks - p.ticks,
            st.interval.at_or_above(40_000) - p.interval.at_or_above(40_000),
            st.interval.at_or_above(100_000) - p.interval.at_or_above(100_000),
        ),
        None => (
            st.ticks,
            st.interval.at_or_above(40_000),
            st.interval.at_or_above(100_000),
        ),
    };
    info!(
        min = st.started.elapsed().as_secs() / 60,
        sent = diff.sent,
        nulled = diff.nulled,
        ticks,
        deficit = diff.deficit,
        intervals_over_40ms = a40,
        intervals_over_100ms = a100,
        total_max_interval_ms = st.interval.max_us as f64 / 1000.0,
        total_max_wakeup_ms = st.wakeup.max_us as f64 / 1000.0,
        audio = m.audio_frames,
        silence = m.silence_frames,
        ssrc = m.ssrc,
        "send minute report"
    );
    record.write(json!({
        "type": "metrics-minute", "sent": diff.sent, "nulled": diff.nulled, "ticks": ticks,
        "deficit": diff.deficit, "intervals_over_40ms": a40, "intervals_over_100ms": a100,
        "max_interval_us": st.interval.max_us, "max_wakeup_us": st.wakeup.max_us,
        "max_send_us": st.send.max_us, "ssrc": m.ssrc,
    }));
    let pi = &m.production_interval;
    let (p40, p100) = match previous.map(|p| &p.production_interval) {
        Some(p) => (
            pi.at_or_above(40_000) - p.at_or_above(40_000),
            pi.at_or_above(100_000) - p.at_or_above(100_000),
        ),
        None => (pi.at_or_above(40_000), pi.at_or_above(100_000)),
    };
    info!(
        producer_ticks_over_40ms = p40,
        producer_ticks_over_100ms = p100,
        producer_max_tick_ms = pi.max_us as f64 / 1000.0,
        "producer (tokio) tick report"
    );
    record.write(
        json!({ "type": "producer-minute", "ticks_over_40ms": p40, "ticks_over_100ms": p100,
        "max_tick_us": pi.max_us }),
    );
}

fn final_report(m: &Metrics, record: &Recorder) {
    let st = &m.send_stats;
    let interval = rl_player::metrics::FRAME_INTERVAL;
    let (audio, silence) = (m.audio_frames, m.silence_frames);
    info!(
        secs = st.started.elapsed().as_secs(),
        sent = st.sent,
        nulled = st.nulled,
        deficit = st.deficit(interval),
        intervals_over_40ms = st.interval.at_or_above(40_000),
        intervals_over_100ms = st.interval.at_or_above(100_000),
        max_interval_ms = st.interval.max_us as f64 / 1000.0,
        max_wakeup_ms = st.wakeup.max_us as f64 / 1000.0,
        max_send_ms = st.send.max_us as f64 / 1000.0,
        longest_catchup = st.longest_catchup,
        audio,
        silence,
        "SEND RESULT (last connection)"
    );
    info!("  wakeup   : {}", st.wakeup.summary());
    info!("  send     : {}", st.send.summary());
    info!("  interval : {}", st.interval.summary());
    info!(
        "  producer tick interval: {}",
        m.production_interval.summary()
    );
    record.write(json!({
        "type": "metrics-result", "sent": st.sent, "nulled": st.nulled, "deficit": st.deficit(interval),
        "wakeup": st.wakeup.summary(), "send": st.send.summary(), "interval": st.interval.summary(),
        "max_interval_us": st.interval.max_us, "max_wakeup_us": st.wakeup.max_us,
        "audio": audio, "silence": silence,
    }));
}

/// YouTube client (always for the engine; also without `--yt`).
fn youtube_client(a: &Options) -> anyhow::Result<YouTube> {
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let cipher = match &a.cipher_env {
        Some(path) => Some(rl_youtube::cipher::Cipher::new(
            http.clone(),
            "http://127.0.0.1:8001",
            rl_youtube::cipher::Cipher::read_key(path).map_err(anyhow::Error::msg)?,
        )),
        None => None,
    };
    let signer = match a.signature_solver.as_deref() {
        Some("local") => Some(rl_youtube::signature::Signer::local(
            rl_youtube::signature::LocalSolver::new(http.clone(), None),
        )),
        Some(_) => Some(rl_youtube::signature::Signer::Remote(
            cipher.context("--signature-solver yt-cipher needs --cipher-env")?,
        )),
        None => cipher.map(rl_youtube::signature::Signer::Remote),
    };
    Ok(YouTube::with_signer(http, signer).with_client_order(a.yt_clients.clone()))
}

/// `--signature-solver` value: `local` | `yt-cipher`.
pub fn signature_solver_choice(d: &str) -> anyhow::Result<String> {
    match d {
        "local" | "yt-cipher" => Ok(d.to_owned()),
        _ => bail!("--signature-solver must be local or yt-cipher: {d}"),
    }
}

/// `--yt`: search or URL → video id (in Lavalink `loadtracks`; the bot's job).
async fn youtube_id(yt: &YouTube, query: &str) -> anyhow::Result<String> {
    let t = Instant::now();
    let id = match identify(query) {
        Some(Target::Video(v)) => v,
        Some(Target::Playlist { playlist, video }) => {
            let l = yt
                .playlist(&playlist, video.as_deref())
                .await
                .map_err(anyhow::Error::msg)?;
            info!(name = %l.name, tracks = l.tracks.len(), "playlist (first/selected track will play)");
            l.tracks[l.selected.unwrap_or(0)].id.clone()
        }
        None => {
            let l = yt.search(query).await.map_err(anyhow::Error::msg)?;
            let p = l
                .into_iter()
                .find(|p| !p.live)
                .context("no search results")?;
            info!(title = %p.title, author = %p.author, "search: first result");
            p.id
        }
    };
    info!(%id, ms = t.elapsed().as_millis() as u64, "YouTube: will play");
    Ok(id)
}

/// What to play (so it can be given again for `--loop`).
enum Playable {
    Nothing,
    Track(TrackSource),
    Packets(Vec<Vec<u8>>),
}

impl Playable {
    async fn prepare(a: &Options, yt: &YouTube) -> anyhow::Result<Self> {
        if let Some(query) = &a.yt {
            let id = youtube_id(yt, query).await?;
            return Ok(Playable::Track(TrackSource::YouTube { id }));
        }
        if let Some(url) = &a.url {
            let _: hyper::Uri = url.parse().context("--url is not a valid URL")?;
            let mp4 = url.contains(".mp4") || url.contains(".m4a");
            return Ok(Playable::Track(TrackSource::Url {
                url: url.clone(),
                mp4,
            }));
        }
        let Some(path) = &a.play else {
            return Ok(Playable::Nothing);
        };
        let data =
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let o = rl_media::ogg::read(&data)?;
        let single = o.packets.len();
        info!(
            packets = single,
            secs = single as f32 * 0.02,
            "file to play"
        );
        let mut packets = o.packets;
        if a.looping && single > 0 {
            // Repeated enough to cover the duration (no gap and no nulled at the loop boundary).
            let needed = (a.duration.as_millis() / 20) as usize + 3000;
            let repeat = needed.div_ceil(single);
            packets = packets
                .iter()
                .cycle()
                .take(single * repeat)
                .cloned()
                .collect();
        }
        Ok(Playable::Packets(packets))
    }

    fn play(&self, p: &Player) {
        match self {
            Playable::Nothing => {}
            Playable::Track(t) => p.play(t.clone(), 0),
            Playable::Packets(packets) => p.play_packets(packets.clone(), 0),
        }
    }
}

fn apply_command(p: &Player, c: Command, info: &VoiceInfo) {
    let s = p.state();
    info!(command = ?c, position_ms = s.position_ms, "command");
    match c {
        Command::Pause => p.pause(true),
        Command::Resume => p.pause(false),
        Command::Seek(ms) => p.seek(ms),
        Command::Volume(v) => p.volume(v),
        Command::Reconnect => p.voice_info(info.clone()),
        Command::Stop => p.stop(),
        Command::Filter(f) => p.filters(f.body()),
    }
}

fn event_record(e: &PlayerEvent) -> Value {
    match e {
        PlayerEvent::VoiceClosed {
            code,
            reason,
            by_remote,
        } => json!({ "type": "close", "code": code, "reason": reason, "by_remote": by_remote }),
        other => json!({ "type": "event", "event": format!("{other:?}") }),
    }
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    rl_voice::init_tls();
    let token = read_token(&a.env)?;
    let guild: u64 = a.guild.parse().context("guild id is not a number")?;
    let channel: u64 = a.channel.parse().context("channel id is not a number")?;
    let record = Recorder::start(a.output.clone());
    record.write(json!({
        "type": "start",
        "guild": a.guild,
        "channel": a.channel,
        "max_dave_protocol_version": a.dave,
        "duration_s": a.duration.as_secs(),
    }));
    // The track to play is found before connecting (search/playlist; URL resolution in the engine).
    let youtube = youtube_client(&a)?;
    let playable = Playable::prepare(&a, &youtube).await?;

    // 1) Main gateway: Hello → Identify → READY.
    let (ws, _) = tokio_tungstenite::connect_async("wss://gateway.discord.gg/?v=10&encoding=json")
        .await
        .context("cannot connect to the main gateway")?;
    let mut main = MainGateway { ws, last_s: None };
    let hello = main.read().await?;
    let interval = hello["d"]["heartbeat_interval"]
        .as_u64()
        .context("no heartbeat_interval in the main Hello")?;
    let interval = Duration::from_millis(interval);
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    main.send(json!({
        "op": 2,
        "d": {
            "token": token,
            "intents": INTENTS,
            "properties": { "os": "windows", "browser": "rezaletlink", "device": "rezaletlink" }
        }
    }))
    .await?;

    // 2) Bot id from READY, then join the voice channel and wait for both VOICE_* dispatches.
    let mut user_id: Option<String> = None;
    let mut voice_session: Option<String> = None;
    let mut voice_server: Option<(String, String)> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while voice_session.is_none() || voice_server.is_none() {
        let v = tokio::select! {
            v = main.read() => v?,
            _ = heartbeat.tick() => { main.heartbeat().await?; continue; }
            _ = tokio::time::sleep_until(deadline) => bail!("no voice info within 30 s"),
        };
        record.write(main_record(&v));
        match (v["op"].as_u64(), v["t"].as_str()) {
            (Some(9), _) => bail!("main gateway: invalid session (op 9) — is the token right?"),
            (Some(0), Some("READY")) => {
                let id = v["d"]["user"]["id"]
                    .as_str()
                    .context("no user.id in READY")?;
                info!(bot = id, name = %v["d"]["user"]["username"], "main gateway ready");
                user_id = Some(id.to_owned());
                main.send(json!({
                    "op": 4,
                    "d": { "guild_id": a.guild, "channel_id": a.channel, "self_mute": false, "self_deaf": true }
                }))
                .await?;
            }
            (Some(0), Some("VOICE_STATE_UPDATE")) => {
                let d = &v["d"];
                if d["guild_id"] == a.guild.as_str() && d["user_id"].as_str() == user_id.as_deref()
                {
                    voice_session = d["session_id"].as_str().map(str::to_owned);
                }
            }
            (Some(0), Some("VOICE_SERVER_UPDATE")) => {
                let d = &v["d"];
                // endpoint may be null (while Discord allocates a server); wait for a non-null one.
                if let (Some(t), Some(e)) = (d["token"].as_str(), d["endpoint"].as_str()) {
                    voice_server = Some((t.to_owned(), e.to_owned()));
                }
            }
            _ => {}
        }
    }
    let (voice_token, endpoint) = voice_server.context("no voice server")?;
    let mut info = VoiceInfo {
        guild_id: a.guild.clone(),
        user_id: user_id.context("no bot id")?,
        session_id: voice_session.context("no voice session")?,
        token: voice_token,
        endpoint: endpoint.clone(),
    };
    info!(%endpoint, "voice info received, handing it to the engine");

    // 3) Audio engine; the main gateway heartbeat must keep running meanwhile (otherwise 4014).
    let user: u64 = info.user_id.parse().context("bot id is not a number")?;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let shared = Shared::new(youtube, a.depth);
    let player = Player::new(guild, user, shared, event_tx);
    player.dave_version(a.dave);
    player.voice_info_with_channel(info.clone(), Some(channel));
    playable.play(&player);

    let started = Instant::now();
    let mut first_audio: Option<Instant> = None;
    let mut script: VecDeque<(Duration, Command)> = a.commands.iter().copied().collect();
    let mut script_tick = tokio::time::interval(Duration::from_millis(50));
    let mut report_tick = tokio::time::interval(Duration::from_secs(60));
    report_tick.tick().await;
    let mut previous: Option<Metrics> = None;
    let mut last_metrics: Option<Metrics> = None;
    // Exit if no new connection comes after a remote close (e.g. --dave 0 → 4017).
    let mut exit_at: Option<tokio::time::Instant> = None;
    let end = tokio::time::sleep(a.duration);
    tokio::pin!(end);

    loop {
        tokio::select! {
            _ = &mut end => { info!("duration elapsed, closing"); break; }
            _ = tokio::signal::ctrl_c() => { info!("Ctrl+C, closing"); break; }
            _ = async { tokio::time::sleep_until(exit_at.unwrap_or_else(tokio::time::Instant::now)).await }, if exit_at.is_some() => {
                warn!("voice connection closed remotely and was not renewed, exiting");
                break;
            }
            Some(e) = event_rx.recv() => {
                let s = player.state();
                info!(secs = started.elapsed().as_secs_f32(), event = ?e, position_ms = s.position_ms, "engine event");
                record.write(event_record(&e));
                match e {
                    PlayerEvent::TrackStarted => { first_audio.get_or_insert_with(Instant::now); }
                    PlayerEvent::TrackEnded(EndReason::Finished) if a.looping => {
                        info!("--loop: playing the track again");
                        playable.play(&player);
                    }
                    // A late close of an old (renewed) connection must not trigger an exit.
                    PlayerEvent::VoiceClosed { by_remote: true, .. } if !s.connected => {
                        exit_at = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                    }
                    PlayerEvent::Connected => exit_at = None,
                    _ => {}
                }
            }
            _ = script_tick.tick(), if first_audio.is_some() && !script.is_empty() => {
                let first = first_audio.unwrap_or_else(Instant::now);
                while let Some(&(at, c)) = script.front() {
                    if first.elapsed() < at {
                        break;
                    }
                    script.pop_front();
                    apply_command(&player, c, &info);
                }
            }
            _ = report_tick.tick() => {
                if let Some(m) = player.metrics() {
                    let p = previous.as_ref().filter(|p| p.send_stats.started == m.send_stats.started);
                    minute_report(&m, p, &record);
                    previous = Some(m.clone());
                    last_metrics = Some(m);
                }
                let s = player.state();
                let frames = player.frame_stats();
                let m = last_metrics.as_ref();
                info!(
                    position_s = s.position_ms / 1000,
                    connected = s.connected,
                    ping_ms = s.ping_ms,
                    has_track = s.has_track,
                    paused = s.paused,
                    volume = s.volume,
                    read_ahead = ?m.and_then(|m| m.read_ahead),
                    reencoded = m.map(|m| m.reencoded),
                    frame_stats = ?frames,
                    "playback"
                );
                record.write(json!({ "type": "playback-minute", "position_ms": s.position_ms, "volume": s.volume,
                    "connected": s.connected, "ping_ms": s.ping_ms, "paused": s.paused,
                    "has_track": s.has_track, "read_ahead": m.and_then(|m| m.read_ahead),
                    "reencoded": m.map(|m| m.reencoded),
                    "frame_stats": frames.map(|f| json!({"sent": f.sent, "nulled": f.nulled, "deficit": f.deficit})) }));
            }
            _ = heartbeat.tick() => main.heartbeat().await?,
            v = main.read() => {
                let v = v?;
                record.write(main_record(&v));
                let d = &v["d"];
                let renew = match v["t"].as_str() {
                    Some("VOICE_STATE_UPDATE")
                        if d["guild_id"] == a.guild.as_str() && d["user_id"] == info.user_id.as_str() =>
                    {
                        match d["session_id"].as_str() {
                            Some(s) if s != info.session_id => {
                                info!("voice session changed");
                                info.session_id = s.to_owned();
                                true
                            }
                            _ => false,
                        }
                    }
                    Some("VOICE_SERVER_UPDATE") => match (d["token"].as_str(), d["endpoint"].as_str()) {
                        (Some(t), Some(e)) => {
                            info!(endpoint = e, "voice server changed");
                            info.token = t.to_owned();
                            info.endpoint = e.to_owned();
                            true
                        }
                        _ => false,
                    },
                    _ => false,
                };
                if renew {
                    player.voice_info(info.clone());
                }
            }
        }
    }

    if let Some(m) = player.metrics().or(last_metrics) {
        final_report(&m, &record);
    }
    let s = player.state();
    info!(duration_s = started.elapsed().as_secs(), position_ms = s.position_ms, state = ?s, "closing");
    player.close();
    // When the task ends the event channel closes (TrackEnded(Cleanup), VoiceClosed).
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(e) = event_rx.recv().await {
            info!(event = ?e, "engine event");
            record.write(event_record(&e));
        }
    })
    .await;

    // 4) Leave the channel and close the main gateway.
    let _ = main
        .send(json!({
            "op": 4,
            "d": { "guild_id": a.guild, "channel_id": null, "self_mute": false, "self_deaf": false }
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = main
        .ws
        .close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_extracted() {
        assert_eq!(
            extract_token("\u{feff}A=1\nDISCORD_TOKEN=\"abc\"\n").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_token("#DISCORD_TOKEN=old\nDISCORD_TOKEN=new").as_deref(),
            Some("new")
        );
        assert_eq!(extract_token("DISCORD_TOKEN=").as_deref(), None);
    }

    #[test]
    fn voice_token_is_not_recorded() {
        let v =
            json!({"op": 0, "t": "VOICE_SERVER_UPDATE", "d": {"token": "secret", "endpoint": "e"}});
        let r = main_record(&v);
        assert_eq!(r["d"]["token"], "***");
        assert_eq!(r["d"]["endpoint"], "e");
        assert!(
            main_record(&json!({"op": 0, "t": "GUILD_CREATE", "d": {"x": 1}}))
                .get("d")
                .is_none()
        );
    }

    #[test]
    fn single_source() {
        let s = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(Options::parse(&s(&["--yt", "x", "--play", "a.opus"])).is_err());
        assert!(Options::parse(&s(&["--url", "http://a/b.webm", "--play", "a"])).is_err());
        let ids = ["--guild", "1", "--channel", "2"];
        assert!(
            Options::parse(&s(&["--yt", "x"])).is_err(),
            "guild and channel are required"
        );
        let a = Options::parse(&s(&[
            &ids[..],
            &["--yt", "x", "--loop", "--commands", "5:reconnect"],
        ]
        .concat()))
        .unwrap();
        assert!(a.looping);
        assert_eq!(
            a.commands,
            vec![(Duration::from_secs(5), Command::Reconnect)]
        );
    }
}
