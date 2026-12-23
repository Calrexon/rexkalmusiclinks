//! Lavalink v4 API, sessions, events and stats.
//!
//! Plan components: [A][M] (see `docs/rezaletlink-plan.md`). The subset the bot uses is in
//! `docs/lavalink-trafik.md`; this crate was written against it.
//!
//! For the main program:
//! ```ignore
//! let factory = Arc::new(rl_api::RealFactory::new(shared));
//! // `youtube` and `matcher` are the ones the players use (`rl_player::Shared`), so what is
//! // prepared ahead is what the play command finds. (`rl_youtube::youtube::YouTube` alone is a
//! // `Source` too, without Spotify-style matches.)
//! let source = Arc::new(rl_api::YouTubeSource::new(youtube, matcher));
//! rl_api::run(rl_api::Config::new(addr, password), factory, source).await?;
//! ```

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::{info, warn};

pub mod activity;
pub mod auth;
pub mod dashboard;
pub mod engine;
pub mod fake;
mod lavalink_code;
pub mod load_cache;
pub mod loader;
pub mod lyrics;
mod metrics;
pub mod persist;
mod player;
mod server;
mod session;
mod sponsorblock;
pub mod system;
pub mod track;
pub mod upnext;

pub use activity::{Observer, StartedTrack};
pub use auth::{Auth, KeyStore, Limits, Principal};
pub use engine::{Engine, PlayerFactory, RealFactory};
pub use loader::{
    LoadResult, Playlist, PluginAnswer, PluginSource, Source, Sources, YouTubeSource, load,
    load_all,
};
pub use player::end_reason;
pub use server::VERSION;

/// The crate's plan letters.
pub const COMPONENTS: &str = "[A][M]";

/// Server settings.
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Who may connect: one password (`Config::new`) or a key per user.
    pub auth: Auth,
    /// Separate password for the built-in admin dashboard (`/dashboard`); `None`: off.
    pub dashboard_password: Option<dashboard::DashboardPassword>,
    /// WS `playerUpdate` interval (Lavalink: 5 s).
    pub update_interval: Duration,
    /// WS `stats` interval (Lavalink: 60 s; the client kills the socket if it sees none for 65 s).
    pub stats_interval: Duration,
    /// Spotify Web API client; `None`: Spotify disabled (absent from `sourceManagers`,
    /// `spsearch:` returns empty). Playing Spotify tracks (matching to YouTube) does not depend on it.
    pub spotify: Option<Arc<rl_sources::Spotify>>,
    /// SoundCloud client; `None`: SoundCloud disabled (absent from `sourceManagers`, `scsearch:`
    /// returns empty, a SoundCloud URL is an error).
    pub soundcloud: Option<Arc<rl_sources::SoundCloud>>,
    /// Bandcamp client; `None`: Bandcamp disabled (its URLs load as empty).
    pub bandcamp: Option<Arc<rl_sources::Bandcamp>>,
    /// Twitch client; `None`: Twitch disabled (its URLs load as empty).
    pub twitch: Option<Arc<rl_sources::Twitch>>,
    /// Plain HTTP audio (files, radio); `None`: disabled (other links load as empty).
    pub http: Option<rl_youtube::download::Downloader>,
    /// Deezer client; `None`: disabled (its links and `dzsearch:` load as empty).
    pub deezer: Option<Arc<rl_sources::Deezer>>,
    /// Apple Music (iTunes API); `None`: disabled (its links and `amsearch:` load as empty).
    pub apple_music: Option<Arc<rl_sources::AppleMusic>>,
    /// Source plugins (the `plugins` build); `None`: none.
    pub plugins: Option<Arc<dyn PluginSource>>,
    /// Lyrics (LRCLIB, LavaLyrics-compatible endpoints); `None`: off (the endpoints answer
    /// 404 like a Lavalink without the plugin).
    pub lyrics: Option<Arc<rl_sources::LyricsClient>>,
    /// SponsorBlock (the Lavalink SponsorBlock plugin's endpoints and events); `None`: off.
    pub sponsorblock: Option<Arc<rl_sources::SponsorBlock>>,
    /// With keys: how often sessions of revoked keys are closed.
    pub revoke_sweep: Duration,
    /// Players survive a restart: their state is kept in this file ([`persist`]). `None`: off.
    pub state_file: Option<std::path::PathBuf>,
    /// A restored player whose saved voice session Discord ends is removed when no client sends
    /// new voice info within this time (60 s; shorter in tests).
    pub restored_voice_grace: Duration,
    /// Local files (Lavalink's `local` source) in one folder; `None`: off (paths load as empty).
    pub local: Option<rl_youtube::download::Downloader>,
    /// Which `encoded` codes are given out: `RL1` (default) or Lavalink's.
    pub track_encoding: track::TrackEncoding,
    /// A WebSocket send that takes longer ends the connection (15 s; shorter in tests).
    pub ws_send_timeout: Duration,
}

impl Config {
    /// With Lavalink's intervals.
    pub fn new(listen: SocketAddr, password: impl Into<String>) -> Self {
        Config {
            listen,
            auth: Auth::Password(password.into()),
            dashboard_password: None,
            update_interval: Duration::from_secs(5),
            stats_interval: Duration::from_secs(60),
            spotify: None,
            soundcloud: None,
            bandcamp: None,
            twitch: None,
            http: None,
            deezer: None,
            apple_music: None,
            plugins: None,
            lyrics: None,
            sponsorblock: None,
            revoke_sweep: Duration::from_secs(15),
            state_file: None,
            restored_voice_grace: Duration::from_secs(60),
            local: None,
            track_encoding: track::TrackEncoding::Rl1,
            ws_send_timeout: Duration::from_secs(15),
        }
    }
}

/// A server that has started listening.
pub struct Server {
    listener: TcpListener,
    state: Arc<session::State>,
    revoke_sweep: Duration,
    state_file: Option<std::path::PathBuf>,
}

/// Writes the players' state file ([`persist`]) on demand, e.g. at shutdown.
#[derive(Clone)]
pub struct StateSaver {
    state: Arc<session::State>,
    path: std::path::PathBuf,
    /// The last write error, logged once rather than every few seconds.
    failing: Arc<std::sync::Mutex<Option<String>>>,
}

impl StateSaver {
    pub fn save(&self) {
        let result = persist::save(&self.state, &self.path).map_err(|e| e.to_string());
        let mut failing = self.failing.lock().unwrap_or_else(|z| z.into_inner());
        match result {
            Err(e) if failing.as_deref() != Some(e.as_str()) => {
                warn!(path = %self.path.display(), "state file not written: {e}");
                *failing = Some(e);
            }
            Ok(()) if failing.take().is_some() => {
                info!(path = %self.path.display(), "state file written again");
            }
            _ => {}
        }
    }
}

impl Server {
    /// Binds to the address (port 0 is allowed; the actual address is `addr()`).
    pub async fn start(
        config: Config,
        factory: Arc<dyn PlayerFactory>,
        source: Arc<dyn Source>,
    ) -> anyhow::Result<Server> {
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("cannot listen on {}", config.listen))?;
        let mut state = session::State::new(
            config.auth,
            factory,
            source,
            config.update_interval,
            config.stats_interval,
            config.spotify,
            config.soundcloud,
            config.bandcamp,
            config.twitch,
            config.http,
            config.deezer,
            config.apple_music,
            config.plugins,
            config.lyrics,
            config.sponsorblock,
        );
        state.local = config.local;
        state.dashboard_password = config.dashboard_password;
        state.track_encoding = config.track_encoding;
        state.ws_send_timeout = config.ws_send_timeout;
        let state = Arc::new(state);
        if let Some(saved) = config.state_file.as_deref().and_then(persist::take) {
            let (sessions, players) = persist::restore(&state, &saved, config.restored_voice_grace);
            info!(sessions, players, "restored after restart");
        }
        Ok(Server {
            listener,
            state,
            revoke_sweep: config.revoke_sweep,
            state_file: config.state_file,
        })
    }

    /// A read-only view for live statistics (stats and recently started tracks).
    pub fn observer(&self) -> Observer {
        Observer {
            state: self.state.clone(),
        }
    }

    /// Saves the players' state on demand; `None` without `state_file`.
    pub fn state_saver(&self) -> Option<StateSaver> {
        self.state_file.clone().map(|path| StateSaver {
            state: self.state.clone(),
            path,
            failing: Arc::default(),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("local address of the listener")
    }

    /// Accepts connections; runs until the future is dropped (cancelled).
    pub async fn run(self) -> anyhow::Result<()> {
        info!(address = %self.addr(), version = VERSION, "Lavalink v4 API listening");
        if let Some(saver) = self.state_saver() {
            // Periodically, not only at shutdown: a killed process runs no shutdown code.
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(persist::INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    saver.save();
                }
            });
        }
        if matches!(self.state.auth, Auth::Keys(_)) {
            // Revoked keys: close their sessions (the key store marks them; see `Principal`).
            let state = Arc::downgrade(&self.state);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(self.revoke_sweep);
                loop {
                    tick.tick().await;
                    let Some(state) = state.upgrade() else { return };
                    state.close_revoked();
                }
            });
        }
        loop {
            let (socket, remote) = match self.listener.accept().await {
                Ok(b) => b,
                Err(e) => {
                    warn!("could not accept connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let _ = socket.set_nodelay(true);
            let state = self.state.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let state = state.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(server::handle(state, request).await)
                    }
                });
                if let Err(e) = http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), service)
                    .with_upgrades()
                    .await
                {
                    tracing::debug!(%remote, "connection error: {e}");
                }
            });
        }
    }
}

/// Bind and serve (until cancelled).
pub async fn run(
    config: Config,
    factory: Arc<dyn PlayerFactory>,
    source: Arc<dyn Source>,
) -> anyhow::Result<()> {
    Server::start(config, factory, source).await?.run().await
}
