//! `rl-tools compat`: everything a Lavalink client library needs to be tested against RezaletLink
//! without Discord or YouTube, in one process (the `compat/` test suites run against it):
//!
//! - the real Lavalink v4 server (`rl-api`) with the real audio engine (`rl-player`);
//! - a fixed catalog instead of YouTube: `ytsearch:compat` finds the test tracks, and playing one
//!   plays an Opus file from memory (repeated to the track's length) instead of downloading;
//! - the fake Discord voice server (`fake-discord`): the tests hand the client library voice
//!   events whose endpoint is `ws://127.0.0.1:<port>`, the engine connects there, encrypts and
//!   sends real RTP packets, and the fake server decrypts and counts them;
//! - `GET http://<stats>/` gives `{"rtp": n, "audio": n}`: packets received / audio (not silence)
//!   packets decrypted so far. A test sees "audio is flowing" as `audio` growing.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use rl_api::fake::FakeSource;
use rl_api::{Engine, PlayerFactory};
use rl_player::{FrameStats, Player, PlayerEvent, PlayerState, TrackSource, VoiceInfo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedSender;
use tracing::info;

use crate::fake_discord;

/// Length of the test tracks (the catalog's `duration_ms`).
const TRACK_SECS: usize = 180;

pub struct Options {
    pub listen: SocketAddr,
    pub password: String,
    pub discord: String,
    pub udp: String,
    pub stats: String,
    pub opus: PathBuf,
    /// Players survive a restart of this process (`state_file`).
    pub state_file: Option<PathBuf>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            listen: "127.0.0.1:2333".parse()?,
            password: "youshallnotpass".into(),
            discord: "127.0.0.1:2350".into(),
            udp: "127.0.0.1:2351".into(),
            stats: "127.0.0.1:2352".into(),
            opus: PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../rl-media/tests/data/one-second.opus"
            )),
            state_file: None,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--listen" => a.listen = value()?.parse().context("--listen address")?,
                "--password" => a.password = value()?.clone(),
                "--discord" => a.discord = value()?.clone(),
                "--udp" => a.udp = value()?.clone(),
                "--stats" => a.stats = value()?.clone(),
                "--opus" => a.opus = PathBuf::from(value()?),
                "--state-file" => a.state_file = Some(PathBuf::from(value()?)),
                d => anyhow::bail!("unknown option: {d}"),
            }
        }
        Ok(a)
    }
}

/// The real player, except that every track plays the test audio from memory.
struct CompatPlayer {
    player: Player,
    packets: Arc<Vec<Vec<u8>>>,
}

impl Engine for CompatPlayer {
    fn voice_info(&self, info: VoiceInfo, channel: Option<u64>) {
        self.player.voice_info_with_channel(info, channel)
    }
    fn play(&self, _source: TrackSource, position_ms: u64) {
        self.player
            .play_packets(self.packets.as_ref().clone(), position_ms)
    }
    fn stop(&self) {
        self.player.stop()
    }
    fn pause(&self, pause: bool) {
        self.player.pause(pause)
    }
    fn volume(&self, level: u16) {
        self.player.volume(level)
    }
    fn seek(&self, position_ms: u64) {
        self.player.seek(position_ms)
    }
    fn filters(&self, filters: serde_json::Value) {
        self.player.filters(filters)
    }
    fn state(&self) -> PlayerState {
        self.player.state()
    }
    fn frame_stats(&self) -> Option<FrameStats> {
        self.player.frame_stats()
    }
    fn close(self: Box<Self>) {
        self.player.close()
    }
}

struct CompatFactory {
    shared: rl_player::Shared,
    packets: Arc<Vec<Vec<u8>>>,
}

impl PlayerFactory for CompatFactory {
    fn create(
        &self,
        guild_id: u64,
        user: u64,
        events: UnboundedSender<PlayerEvent>,
    ) -> Box<dyn Engine> {
        Box::new(CompatPlayer {
            player: Player::new(guild_id, user, self.shared.clone(), events),
            packets: self.packets.clone(),
        })
    }
}

/// `GET /`: the fake Discord server's packet counters, as JSON.
async fn stats_server(listen: String) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    loop {
        let (mut s, _) = listener.accept().await?;
        tokio::spawn(async move {
            let mut buffer = [0u8; 2048];
            let _ = s.read(&mut buffer).await;
            let body = serde_json::json!({
                "rtp": fake_discord::RTP_PACKETS.load(Ordering::Relaxed),
                "audio": fake_discord::AUDIO_PACKETS.load(Ordering::Relaxed),
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(response.as_bytes()).await;
        });
    }
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let data =
        std::fs::read(&a.opus).with_context(|| format!("cannot read {}", a.opus.display()))?;
    let one = rl_media::ogg::read(&data)?.packets;
    anyhow::ensure!(!one.is_empty(), "{} has no audio", a.opus.display());
    let packets: Vec<Vec<u8>> = one.iter().cycle().take(TRACK_SECS * 50).cloned().collect();

    // Never used for the network: the catalog answers loadtracks and tracks play from memory.
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let youtube = rl_youtube::youtube::YouTube::with_signer(http, None);
    let shared = rl_player::Shared::new(youtube, 15).with_voice_allow_private(true);
    let factory: Arc<dyn PlayerFactory> = Arc::new(CompatFactory {
        shared,
        packets: Arc::new(packets),
    });
    let source: Arc<dyn rl_api::Source> = Arc::new(FakeSource::new(vec![
        FakeSource::track("COMPAT00001", "Compat Test Track One"),
        FakeSource::track("COMPAT00002", "Compat Test Track Two"),
        FakeSource::track("COMPAT00003", "Compat Test Track Three"),
    ]));

    let discord = fake_discord::Options {
        listen: a.discord.clone(),
        udp: a.udp.clone(),
        tls: None,
        dave: false,
        index: None,
    };
    let mut config = rl_api::Config::new(a.listen, a.password);
    config.state_file = a.state_file;
    let server = rl_api::Server::start(config, factory, source).await?;
    info!(api = %a.listen, discord = %a.discord, stats = %a.stats, "compat server ready");
    tokio::select! {
        r = server.run() => r,
        r = fake_discord::run(discord) => r,
        r = stats_server(a.stats) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
