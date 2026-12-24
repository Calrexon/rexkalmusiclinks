//! RezaletLink main program: Lavalink v4 API (`rl-api`) + audio engine (`rl-player`) +
//! YouTube (`rl-youtube`).
//!
//! Usage: `rezaletlink.exe [config file]` (default: `rezaletlink.toml` in the working
//! directory); `rezaletlink --version` prints the version; `rezaletlink check [config file]`
//! validates the config file; `rezaletlink doctor [config file]` also checks the port, YouTube,
//! the switched-on sources, outbound UDP, the clock and the version ([`doctor`]). The config
//! file format and every key are in [`config`].

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing::{info, warn};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::{EnvFilter, util::SubscriberInitExt};

mod config;
mod doctor;
mod hosted;
#[cfg(feature = "mem-report")]
mod memreport;
mod plugins;
mod update;

use config::{Settings, SolverChoice, install_outbound, read_settings, unknown_keys};

/// The YouTube client with the configured signature solver, and the solver's name.
pub(crate) fn build_youtube(
    a: &Settings,
    http: &rl_youtube::http::Http,
) -> (rl_youtube::youtube::YouTube, &'static str) {
    // YouTube's own servers keep idle connections longer than others; yt-cipher is someone's
    // own server and keeps the shared client.
    let youtube_http = rl_youtube::http::Http::youtube().unwrap_or_else(|_| http.clone());
    let cipher = match &a.cipher_env {
        Some(env) => match rl_youtube::cipher::Cipher::read_key(env) {
            Ok(key) => Some(rl_youtube::cipher::Cipher::new(
                http.clone(),
                a.cipher_url.clone(),
                key,
            )),
            Err(e) => {
                warn!("yt-cipher will not be used: {e}");
                None
            }
        },
        None => None,
    };
    let signer = match a.signature_solver {
        SolverChoice::YtCipher => {
            if cipher.is_none() {
                warn!(
                    "signature_solver = \"yt-cipher\" but cipher_env is missing/unreadable: \
                     ciphered URLs cannot be resolved"
                );
            }
            cipher.map(rl_youtube::signature::Signer::Remote)
        }
        SolverChoice::Local => Some(rl_youtube::signature::Signer::Local {
            local: rl_youtube::signature::LocalSolver::new(
                youtube_http.clone(),
                a.player_script_cache.clone(),
            ),
            fallback: cipher,
        }),
    };
    let solver_name = signer.as_ref().map(|s| s.name()).unwrap_or("none");
    let auth = Arc::new(rl_youtube::auth::YtAuth::from_config(
        &rl_youtube::auth::YtAuthConfig {
            tv_refresh_tokens: a.youtube_tv_refresh_tokens.clone(),
            android_vr_refresh_tokens: a.youtube_android_vr_refresh_tokens.clone(),
            cookies: a.youtube_cookies.clone().unwrap_or_default(),
            cookie_file: a
                .youtube_cookie_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        },
    ));
    let youtube = rl_youtube::youtube::YouTube::with_auth(youtube_http, signer, auth);
    // `youtube_proxy` ([`install_outbound`]): the fallback route of YouTube audio.
    let youtube = match rl_youtube::outbound::youtube_proxy() {
        Some(p) => match youtube.clone().with_youtube_proxy(p.clone()) {
            Ok(y) => y,
            Err(e) => {
                warn!("youtube_proxy will not be used: {e}");
                youtube
            }
        },
        None => youtube,
    };
    (youtube, solver_name)
}

/// Copies every log line into the dashboard's in-memory ring buffer (see `rl_api::dashboard`).
struct DashboardLogLayer;

#[derive(Default)]
struct LogVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl Visit for LogVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(text);
        } else {
            self.fields.push(format!("{}={text}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl LogVisitor {
    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(m), true) => m,
            (Some(m), false) => format!("{m} {}", self.fields.join(" ")),
            (None, _) => self.fields.join(" "),
        }
    }
}

impl<S: Subscriber> Layer<S> for DashboardLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = LogVisitor::default();
        event.record(&mut visitor);
        rl_api::dashboard::push_log(meta.level().as_str(), meta.target(), visitor.finish());
    }
}

const USAGE: &str = "Usage: rezaletlink [config file]          start (default: rezaletlink.toml)
       rezaletlink check [config file]    validate the config file
       rezaletlink doctor [config file]   check the config, port, sources, network and version
       rezaletlink get-oauth-token <tv|android-vr> [--write-config] [--config path]
       rezaletlink --version
Docs: https://rezaletlink.com/docs/";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("rezaletlink {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(command @ ("check" | "doctor")) => {
            let path = std::env::args()
                .nth(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("rezaletlink.toml"));
            let ok = if command == "check" {
                doctor::check(&path)
            } else {
                doctor::doctor(&path).await
            };
            std::process::exit(if ok { 0 } else { 1 });
        }
        Some("get-oauth-token") => {
            get_oauth_token().await?;
            return Ok(());
        }
        Some(a) if a.starts_with('-') => bail!(
            "unknown option {a}
{USAGE}"
        ),
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .finish()
        .with(DashboardLogLayer)
        .init();
    if let Some((old, new)) = rl_api::system::raise_open_file_limit() {
        info!(old, new, "open-file limit raised");
    }
    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("rezaletlink.toml"));
    let a = read_settings(&path)?;
    for (key, near) in unknown_keys(&path) {
        match near {
            Some(k) => warn!(
                "{}: unknown config key \"{key}\" (did you mean \"{k}\"?)",
                path.display()
            ),
            None => warn!("{}: unknown config key \"{key}\" (ignored)", path.display()),
        }
    }
    rl_voice::init_tls();
    install_outbound(&a)?;
    if let Some(p) = &a.proxy {
        info!(proxy = %p, "source requests go through a proxy");
    }
    if let Some((block, strategy)) = &a.ip_block {
        info!(ip_block = %block, strategy = strategy.name(), "route planner on");
    }
    if let Some(p) = &a.youtube_proxy {
        info!(
            youtube_proxy = %p,
            "YouTube audio goes through youtube_proxy when YouTube refuses the direct address"
        );
    }

    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let (youtube, solver_name) = build_youtube(&a, &http);
    let youtube_auth = youtube.auth().describe();
    if youtube.auth().is_configured() {
        info!(youtube_auth = %youtube_auth, "YouTube sign-in configured");
    }
    let soundcloud = a.soundcloud.then(|| {
        // Cache: the bot loads the same URL in autocomplete and right after in /play.
        let s = Arc::new(
            rl_sources::SoundCloud::new(Arc::new(http.clone()), a.soundcloud_client_id.as_deref())
                .with_cache(std::time::Duration::from_secs(300)),
        );
        s.warm();
        s
    });
    let bandcamp = a.bandcamp.then(|| {
        Arc::new(
            rl_sources::Bandcamp::new(Arc::new(http.clone()))
                .with_cache(std::time::Duration::from_secs(300)),
        )
    });
    let twitch = a
        .twitch
        .then(|| Arc::new(rl_sources::Twitch::new(Arc::new(http.clone()))));
    let deezer = a.deezer.then(|| {
        Arc::new(
            rl_sources::Deezer::new(Arc::new(http.clone()))
                .with_cache(std::time::Duration::from_secs(300)),
        )
    });
    // Cached longer than the others: Apple allows about 20 requests a minute.
    let apple_music = a.applemusic.then(|| {
        Arc::new(
            rl_sources::AppleMusic::new(Arc::new(http.clone()))
                .with_cache(std::time::Duration::from_secs(1800)),
        )
    });
    let lyrics = a
        .lyrics
        .then(|| Arc::new(rl_sources::LyricsClient::new(Arc::new(http.clone()))));
    let sponsorblock = a
        .sponsorblock
        .then(|| Arc::new(rl_sources::SponsorBlock::new(Arc::new(http.clone()))));
    let http_audio = if a.http {
        Some(
            rl_youtube::download::Downloader::new(rl_youtube::download::Config {
                public_only: !a.http_allow_private,
                user_agent: concat!("RezaletLink/", env!("CARGO_PKG_VERSION")),
                ..Default::default()
            })
            .map_err(|e| anyhow::anyhow!("HTTP audio: {e}"))?,
        )
    } else {
        None
    };
    let local = match &a.local_dir {
        Some(dir) => Some(
            rl_youtube::download::Downloader::local(dir)
                .map_err(|e| anyhow::anyhow!("local_dir: {e}"))?,
        ),
        None => None,
    };
    // Before the players: a plugin that resolves its tracks at play time is theirs too.
    let plugins = match &a.plugins_dir {
        Some(dir) => {
            let p = plugins::start(dir, a.http_allow_private, a.plugin_settings.clone()).await?;
            if p.source.is_some() && !a.http {
                warn!(
                    "plugin tracks with an audio url are played by the HTTP source: set http = true to play them"
                );
            }
            p
        }
        None => plugins::Started::default(),
    };
    let shared = rl_player::Shared::new(youtube.clone(), a.queue_depth)
        .with_loudness_normalization(a.loudness_normalization)
        .with_soundcloud(soundcloud.clone())
        .with_bandcamp(bandcamp.clone())
        .with_twitch(twitch.clone())
        .with_http(http_audio.clone())
        .with_local(local.clone())
        .with_plugins(plugins.resolver)
        .with_deezer(deezer.clone());
    let matcher = shared.matcher.clone();
    // Cache: the bot loads the same URL in autocomplete and right after in /play.
    // With spotify_web, the anonymous web player is the main token source and
    // spotify_token_url is a fallback (like WhimsLink's gettoken service).
    let spotify = {
        let t = Arc::new(http.clone());
        let market = &a.spotify_market;
        let built = if a.spotify_web {
            match (&a.spotify, &a.spotify_token_url) {
                (Some((id, secret)), url) => {
                    let mut s = rl_sources::Spotify::new(t, id, secret, market);
                    if let Some(url) = url {
                        s = s.with_token_fallback(url);
                    }
                    Some(s)
                }
                // No account at all: embed pages for links, anonymous web token for
                // `spsearch:`, external token service as the last fallback.
                (None, url) => {
                    let mut s = rl_sources::Spotify::new_web(t, market);
                    if let Some(url) = url {
                        s = s.with_token_fallback(url);
                    }
                    Some(s)
                }
            }
        } else {
            match (&a.spotify, &a.spotify_token_url) {
                (_, Some(url)) => Some(rl_sources::Spotify::new_with_token_url(t, url, market)),
                (Some((id, secret)), None) => Some(rl_sources::Spotify::new(t, id, secret, market)),
                (None, None) => None,
            }
        };
        built.map(|s| Arc::new(s.with_cache(std::time::Duration::from_secs(300))))
    };
    let factory: Arc<dyn rl_api::PlayerFactory> = Arc::new(rl_api::RealFactory::new(shared));
    // Same matcher as the players: a match prefetched at load time is what play finds.
    #[cfg(feature = "mem-report")]
    let youtube_for_report = youtube.clone();
    let source: Arc<dyn rl_api::Source> = Arc::new(rl_api::YouTubeSource::new(youtube, matcher));
    info!(
        version = env!("CARGO_PKG_VERSION"),
        listen = %a.listen,
        config = %path.display(),
        signature_solver = solver_name,
        youtube_auth = %youtube_auth,
        spotify = spotify.is_some(),
        soundcloud = soundcloud.is_some(),
        bandcamp = bandcamp.is_some(),
        twitch = twitch.is_some(),
        deezer = deezer.is_some(),
        applemusic = apple_music.is_some(),
        lyrics = a.lyrics,
        sponsorblock = a.sponsorblock,
        http = a.http,
        http_allow_private = a.http_allow_private,
        local = a.local_dir.is_some(),
        loudness_normalization = a.loudness_normalization,
        track_encoding = match a.track_encoding {
            rl_api::track::TrackEncoding::Rl1 => "rl1",
            rl_api::track::TrackEncoding::Lavalink => "lavalink",
        },
        spotify_market = spotify.as_ref().map_or("-", |s| s.market()),
        auth = if a.hosted.is_some() { "hosted keys" } else { "password" },
        dashboard = a.dashboard_password.is_some(),
        "RezaletLink starting"
    );
    let mut config = rl_api::Config::new(a.listen, a.password);
    config.spotify = spotify;
    config.soundcloud = soundcloud;
    config.bandcamp = bandcamp;
    config.twitch = twitch;
    config.http = http_audio;
    config.local = local;
    config.track_encoding = a.track_encoding;
    config.deezer = deezer;
    config.apple_music = apple_music;
    config.lyrics = lyrics;
    config.sponsorblock = sponsorblock;
    config.dashboard_password = a
        .dashboard_password
        .clone()
        .map(rl_api::dashboard::DashboardPassword::new);
    config.state_file = a.state_file.clone();
    config.plugins = plugins.source;
    let reporting = a.hosted.clone();
    if let Some(h) = a.hosted {
        config.auth = rl_api::Auth::Keys(hosted::start(http.clone(), h).await);
    }
    let server = rl_api::Server::start(config, factory, source).await?;
    #[cfg(feature = "mem-report")]
    memreport::spawn(youtube_for_report, server.observer());
    // The proxy pool, the last route of YouTube audio: hosted servers only, and not with a
    // global `proxy` or `ip_block` (every YouTube request already leaves that way).
    if let Some(h) = &reporting {
        if a.proxy.is_some() || a.ip_block.is_some() {
            info!("proxy pool: not used, proxy or ip_block is set");
        } else {
            hosted::start_proxy_pool(http.clone(), h.clone(), rl_youtube::pool::shared());
        }
    }
    // Hosted servers send live statistics to the service (players, load, tracks started).
    if let Some(h) = reporting {
        hosted::start_reporting(http.clone(), h, server.observer());
    }
    if a.update_check {
        update::start(http.clone());
    }
    let saver = server.state_saver();
    if saver.is_some() {
        info!("players are kept across restarts (state_file)");
    }
    let server = server.run();
    let result = tokio::select! {
        s = server => s,
        signal = shutdown_signal() => {
            info!("{signal}, shutting down");
            Ok(())
        }
    };
    // The last state, so a restart brings the players back from this moment.
    if let Some(s) = saver {
        s.save();
    }
    result
}

/// Device-code OAuth login for a YouTube client; optionally saves the refresh token in the config.
async fn get_oauth_token() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut kind = None;
    let mut write_config = false;
    let mut path = PathBuf::from("rezaletlink.toml");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--write-config" => write_config = true,
            "--config" => {
                i += 1;
                path = args
                    .get(i)
                    .map(PathBuf::from)
                    .ok_or_else(|| anyhow::anyhow!("--config needs a path"))?;
            }
            a if !a.starts_with('-') && kind.is_none() => {
                kind = Some(rl_youtube::auth::OAuthKind::parse(a).ok_or_else(|| {
                    anyhow::anyhow!("unknown OAuth client {a:?} (tv | android-vr)")
                })?);
            }
            a => bail!("unexpected argument {a}\n{USAGE}"),
        }
        i += 1;
    }
    let kind =
        kind.ok_or_else(|| anyhow::anyhow!("missing OAuth client (tv | android-vr)\n{USAGE}"))?;
    if path.exists()
        && let Ok(a) = read_settings(&path)
    {
        install_outbound(&a)?;
    }
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let token = rl_youtube::auth::acquire_oauth_refresh_token(&http, kind)
        .await
        .map_err(anyhow::Error::msg)?;
    if write_config {
        write_refresh_token(&path, kind, &token)?;
        println!("Saved {} refresh token to {}", kind.label(), path.display());
    } else {
        println!("Refresh token ({}): {token}", kind.label());
        println!(
            "Add it as {} = \"...\" in {}",
            kind.config_key(),
            path.display()
        );
    }
    Ok(())
}

/// Add or replace one `youtube_*_refresh_tokens` line, keeping comments and other tokens.
fn write_refresh_token(
    path: &std::path::Path,
    kind: rl_youtube::auth::OAuthKind,
    token: &str,
) -> anyhow::Result<()> {
    let key = kind.config_key();
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = String::new();
    let mut found = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let same = trimmed
            .split_once('=')
            .map(|(k, _)| k.trim() == key)
            .unwrap_or(false);
        if same {
            found = true;
            let (_, rest) = trimmed.split_once('=').unwrap();
            let comment = rest.find('#').map(|i| rest[i..].to_string());
            let mut v = rest
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .to_string();
            if !v.split(',').any(|t| t.trim() == token) {
                if !v.is_empty() {
                    v.push(',');
                }
                v.push_str(token);
            }
            out.push_str(&format!("{key} = \"{v}\""));
            if let Some(c) = comment {
                out.push(' ');
                out.push_str(&c);
            }
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !found {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{key} = \"{token}\"\n"));
    }
    std::fs::write(path, out).map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))
}

/// Ctrl+C, or SIGTERM on Unix (systemd, Docker); returns its name.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "Ctrl+C",
            _ = async {
                match term.as_mut() {
                    Some(t) => { t.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => "SIGTERM",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}
