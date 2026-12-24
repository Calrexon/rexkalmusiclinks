//! Config file: one `key = value` per line, `#` comments.
//!
//! ```text
//! listen = "127.0.0.1:2334"
//! password = "..."                    # Lavalink password (same as the bot's)
//! dashboard_password = "..."          # optional: admin dashboard at /dashboard (separate password)
//! signature_solver = "local"          # signature solver: "local" (default, rl-signature) | "yt-cipher"
//! player_script_cache = "player"      # optional: player script folder of the local solver
//! cipher_env = "C:/yt-cipher/.env"    # optional: yt-cipher key (required if "yt-cipher" is
//!                                     # selected; with "local" it is the fallback on local errors)
//! cipher_url = "http://127.0.0.1:8001"
//! queue_depth = 15                    # send queue (frames)
//! spotify_client_id = "..."           # optional: Spotify Web API (if both are given,
//! spotify_client_secret = "..."       # `spsearch:` and open.spotify.com URLs are enabled)
//! spotify_token_url = "https://..."   # optional: get the Spotify token from this service
//!                                     # instead of a client id/secret (no Premium account needed)
//! spotify_web = true                  # optional: Spotify links and `spsearch:` without any
//!                                     # account (embed pages + anonymous web-player search)
//! spotify_market = "TR"               # optional: Spotify market (default "US")
//! soundcloud = false                  # optional: `scsearch:` and soundcloud.com URLs (uses the
//!                                     # web player's public client_id, not an official API)
//! soundcloud_client_id = "..."        # optional: a fixed client_id instead of reading it
//! bandcamp = false                    # optional: <artist>.bandcamp.com track and album URLs
//! twitch = false                      # optional: live twitch.tv channels
//! deezer = false                      # optional: `dzsearch:` and deezer.com links (Deezer's
//!                                     # public API; played through a matched YouTube video)
//! applemusic = false                  # optional: `amsearch:` and music.apple.com song, album
//!                                     # and artist links (Apple's public iTunes API, no key;
//!                                     # played through a matched YouTube video; no playlists)
//! lyrics = false                      # optional: lyrics from LRCLIB (lrclib.net) through the
//!                                     # LavaLyrics endpoints and events
//! sponsorblock = false                # optional: skip sponsor/intro/… segments of YouTube
//!                                     # videos (SponsorBlock plugin endpoints and events)
//! http = false                        # optional: other http(s) links (audio files, internet
//!                                     # radio, HLS playlists); only public addresses are reached
//! http_allow_private = false          # optional: also local / private network addresses
//! local_dir = "C:/music"              # optional: Lavalink's `local` source, files in this folder
//!                                     # only (by absolute path; not in hosted mode)
//! plugins_dir = "plugins"             # optional: source plugins (*.wasm); only the build with
//!                                     # plugin support runs them (not in hosted mode)
//! plugin.radiosearch.limit = "10"     # optional: a setting given to one plugin
//! loudness_normalization = false      # optional: turn loud YouTube tracks down to YouTube's
//!                                     # reference level (re-encodes them: more CPU per player)
//! track_encoding = "rl1"            # optional: "rl1" (default) | "lavalink": give out Lavalink's
//!                                     # track codes, which Lavalink nodes decode too (plugin
//!                                     # tracks keep RL1 codes)
//! update_check = true                # optional: log a warning when a newer release is out
//!                                     # (asks rezaletlink.com at startup and once a day)
//! proxy = "socks5://127.0.0.1:1080"   # optional: send source requests (YouTube, Spotify, audio
//!                                     # downloads, …) through a proxy: http://, socks5:// or
//!                                     # socks5h://, with user:pass@ if needed
//! youtube_proxy = "socks5h://192.168.0.10:1080" # optional: a fallback for YouTube audio only:
//!                                     # tracks are resolved directly first and go through this
//!                                     # proxy when YouTube refuses the direct address (403 on the
//!                                     # stream, bot check, 429); same syntax as proxy; not
//!                                     # together with proxy or ip_block
//! ip_block = "2001:db8:1234::/48"     # optional: YouTube requests leave from addresses of this
//!                                     # block (Lavalink's route planner); not together with proxy
//! ip_strategy = "rotate_on_ban"       # optional: rotate_on_ban (default) | load_balance |
//!                                     # nano_switch | rotating_nano_switch
//! ip_excluded = "2001:db8:1234::1"    # optional: addresses of the block never used (comma list)
//! ip_retry_limit = 3                  # optional: resends of a request that got 429 (0: none)
//! state_file = "rezaletlink-state.json" # optional: players keep playing across a restart (the
//!                                     # file holds voice tokens: keep it private)
//!
//! # Hosted mode (our public servers only): a key per user instead of `password`.
//! hosted_keys_url = "http://127.0.0.1:3200/internal/keys"
//! hosted_token_file = "C:/rezaletlink/node-token"   # Bearer token for the hosted service
//! hosted_cache_file = "C:/rezaletlink/keys.json"    # optional: last good key list
//! hosted_node_name = "main"                         # optional: name in the live statistics
//! ```
//!
//! The old (Turkish) key names are rejected with an error naming the new key.
//!
//! Log level via `RUST_LOG` (default `info`). The password, the Spotify client secret, the
//! SoundCloud client_id and the user names and passwords of `proxy` and `youtube_proxy` are
//! never logged.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::{hosted, plugins};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SolverChoice {
    Local,
    YtCipher,
}

pub(crate) struct Settings {
    pub(crate) listen: SocketAddr,
    pub(crate) password: String,
    /// Separate password for the built-in admin dashboard (`/dashboard`); `None`: dashboard off.
    pub(crate) dashboard_password: Option<String>,
    pub(crate) signature_solver: SolverChoice,
    pub(crate) player_script_cache: Option<PathBuf>,
    pub(crate) cipher_env: Option<PathBuf>,
    pub(crate) cipher_url: String,
    pub(crate) queue_depth: usize,
    /// `(client id, client secret)`; if both are set.
    pub(crate) spotify: Option<(String, String)>,
    /// A service that gives out Spotify tokens (no client id/secret needed).
    pub(crate) spotify_token_url: Option<String>,
    /// `spotify_web`: Spotify links without any account, from the public embed pages.
    pub(crate) spotify_web: bool,
    pub(crate) spotify_market: String,
    pub(crate) soundcloud: bool,
    /// Fixed SoundCloud client_id (otherwise read from the web player).
    pub(crate) soundcloud_client_id: Option<String>,
    pub(crate) bandcamp: bool,
    pub(crate) twitch: bool,
    pub(crate) deezer: bool,
    /// Apple Music through the iTunes API.
    pub(crate) applemusic: bool,
    /// Lyrics from LRCLIB.
    pub(crate) lyrics: bool,
    /// SponsorBlock.
    pub(crate) sponsorblock: bool,
    pub(crate) http: bool,
    pub(crate) http_allow_private: bool,
    /// Folder of source plugins (`*.wasm`).
    pub(crate) plugins_dir: Option<PathBuf>,
    /// Lavalink's `local` source: files inside this folder.
    pub(crate) local_dir: Option<PathBuf>,
    /// `plugin.<name>.<key>` settings.
    pub(crate) plugin_settings: plugins::PluginSettings,
    pub(crate) loudness_normalization: bool,
    /// `track_encoding`: which `encoded` codes are given out.
    pub(crate) track_encoding: rl_api::track::TrackEncoding,
    /// Log a warning when GitHub has a newer release.
    pub(crate) update_check: bool,
    /// Source requests through this proxy.
    pub(crate) proxy: Option<rl_youtube::outbound::Proxy>,
    /// YouTube audio through this proxy when YouTube refuses the direct address.
    pub(crate) youtube_proxy: Option<rl_youtube::outbound::Proxy>,
    /// Source requests from addresses of this block (route planner).
    pub(crate) ip_block: Option<(rl_youtube::route::IpBlock, rl_youtube::route::Strategy)>,
    /// `ip_excluded`: addresses of the block never used.
    pub(crate) ip_excluded: Vec<std::net::IpAddr>,
    /// `ip_retry_limit`: resends of a request that got 429.
    pub(crate) ip_retry_limit: u32,
    /// YouTube OAuth refresh tokens (TV client), comma-separated or single.
    pub(crate) youtube_tv_refresh_tokens: Vec<String>,
    /// YouTube OAuth refresh tokens (Android VR client), comma-separated or single.
    pub(crate) youtube_android_vr_refresh_tokens: Vec<String>,
    /// Raw Cookie header for YouTube requests.
    pub(crate) youtube_cookies: Option<String>,
    /// Netscape cookies.txt path for YouTube/Google cookies.
    pub(crate) youtube_cookie_file: Option<PathBuf>,
    /// Players survive a restart through this file (voice info, tracks, positions).
    pub(crate) state_file: Option<PathBuf>,
    /// Hosted mode: keys from the hosted service instead of `password`.
    pub(crate) hosted: Option<hosted::Settings>,
}

/// Every config key read (an unknown one is most likely a typo: `check` and the startup log say so).
const KEYS: [&str; 43] = [
    "listen",
    "password",
    "dashboard_password",
    "signature_solver",
    "player_script_cache",
    "cipher_env",
    "cipher_url",
    "queue_depth",
    "spotify_client_id",
    "spotify_client_secret",
    "spotify_token_url",
    "spotify_web",
    "spotify_market",
    "soundcloud",
    "soundcloud_client_id",
    "bandcamp",
    "twitch",
    "deezer",
    "applemusic",
    "lyrics",
    "sponsorblock",
    "http",
    "http_allow_private",
    "plugins_dir",
    "local_dir",
    "loudness_normalization",
    "track_encoding",
    "update_check",
    "proxy",
    "youtube_proxy",
    "ip_block",
    "ip_excluded",
    "ip_retry_limit",
    "ip_strategy",
    "youtube_tv_refresh_tokens",
    "youtube_android_vr_refresh_tokens",
    "youtube_cookies",
    "youtube_cookie_file",
    "state_file",
    "hosted_keys_url",
    "hosted_token_file",
    "hosted_cache_file",
    "hosted_node_name",
];

/// Keys of the config file that RezaletLink does not know, each with the closest known key if
/// it is near (a likely typo).
pub(crate) fn unknown_keys(path: &Path) -> Vec<(String, Option<&'static str>)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(h) = parse_config(&text) else {
        return Vec::new();
    };
    let mut v: Vec<_> = h
        .keys()
        .filter(|k| {
            !KEYS.contains(&k.as_str())
                && !RENAMED_KEYS.iter().any(|(o, _)| o == k)
                && !k.starts_with("plugin.")
        })
        .map(|k| {
            let near = KEYS
                .iter()
                .map(|known| (distance(k, known), *known))
                .min()
                .filter(|(d, _)| *d <= 2)
                .map(|(_, known)| known);
            (k.clone(), near)
        })
        .collect();
    v.sort();
    v
}

/// Edit distance (insertions, deletions, substitutions).
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Old config key → new config key. An old key fails loudly instead of being silently ignored.
const RENAMED_KEYS: [(&str, &str); 7] = [
    ("dinle", "listen"),
    ("parola", "password"),
    ("cozucu", "signature_solver"),
    ("oynatici_onbellek", "player_script_cache"),
    ("cipher_adres", "cipher_url"),
    ("derinlik", "queue_depth"),
    ("spotify_pazar", "spotify_market"),
];

/// A `true` / `false` key; missing or empty is `default`.
fn flag(h: &HashMap<String, String>, key: &str, default: bool) -> anyhow::Result<bool> {
    match h.get(key).map(String::as_str) {
        None | Some("") => Ok(default),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(other) => bail!("{key} must be true or false, not {other:?}"),
    }
}

fn csv_list(h: &HashMap<String, String>, key: &str) -> Vec<String> {
    h.get(key)
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_owned())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// `key = value` lines; if the value is quoted, the quotes are removed.
fn parse_config(text: &str) -> anyhow::Result<HashMap<String, String>> {
    let mut h = HashMap::new();
    for (no, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .with_context(|| format!("no '=' on line {}", no + 1))?;
        let mut v = v.trim();
        if let Some(t) = v.strip_prefix('"') {
            v = t.split_once('"').map(|(x, _)| x).unwrap_or(t);
        } else if let Some(i) = v.find('#') {
            v = v[..i].trim();
        }
        h.insert(k.trim().to_owned(), v.to_owned());
    }
    Ok(h)
}

pub(crate) fn read_settings(path: &Path) -> anyhow::Result<Settings> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let h = parse_config(&text)?;
    for (old, new) in RENAMED_KEYS {
        if h.contains_key(old) {
            bail!(
                "{}: config key \"{old}\" was renamed to \"{new}\"",
                path.display()
            );
        }
    }
    let hosted = hosted_settings(&h, path)?;
    let plugin_settings =
        plugins::settings(&h).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let plugins_dir = h
        .get("plugins_dir")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    // Our public servers run no one's code but ours.
    if hosted.is_some() && plugins_dir.is_some() {
        bail!(
            "{}: plugins_dir cannot be used in hosted mode (hosted_keys_url)",
            path.display()
        );
    }
    let local_dir = h
        .get("local_dir")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    // Nobody's files are played on our public servers.
    if hosted.is_some() && local_dir.is_some() {
        bail!(
            "{}: local_dir cannot be used in hosted mode (hosted_keys_url)",
            path.display()
        );
    }
    let password = h.get("password").cloned().unwrap_or_default();
    if password.is_empty() && hosted.is_none() {
        bail!("{}: password cannot be empty", path.display());
    }
    let dashboard_password = h
        .get("dashboard_password")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(d) = &dashboard_password
        && !password.is_empty()
        && d == &password
    {
        bail!(
            "{}: dashboard_password must be different from password (use a separate password for the dashboard)",
            path.display()
        );
    }
    let (proxy, ip_block) =
        outbound_keys(&h).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let (ip_excluded, ip_retry_limit) =
        planner_options(&h, ip_block).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let youtube_proxy = youtube_proxy_key(&h, proxy.is_some() || ip_block.is_some())
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(Settings {
        listen: h
            .get("listen")
            .map(String::as_str)
            .unwrap_or("127.0.0.1:2334")
            .parse()
            .context("listen is not a valid address")?,
        password,
        dashboard_password,
        signature_solver: match h
            .get("signature_solver")
            .map(String::as_str)
            .unwrap_or("local")
        {
            "local" | "" => SolverChoice::Local,
            "yt-cipher" => SolverChoice::YtCipher,
            v => bail!("signature_solver must be \"local\" or \"yt-cipher\": {v}"),
        },
        player_script_cache: h
            .get("player_script_cache")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        cipher_env: h
            .get("cipher_env")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        cipher_url: h
            .get("cipher_url")
            .cloned()
            .unwrap_or_else(|| "http://127.0.0.1:8001".into()),
        queue_depth: h
            .get("queue_depth")
            .map(|s| s.parse())
            .transpose()
            .context("queue_depth must be a number")?
            .unwrap_or(15),
        spotify: spotify_credentials(&h)?,
        spotify_token_url: h
            .get("spotify_token_url")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        spotify_web: flag(&h, "spotify_web", false)?,
        spotify_market: h
            .get("spotify_market")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "US".into()),
        soundcloud: flag(&h, "soundcloud", false)?,
        soundcloud_client_id: h
            .get("soundcloud_client_id")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        bandcamp: flag(&h, "bandcamp", false)?,
        twitch: flag(&h, "twitch", false)?,
        sponsorblock: flag(&h, "sponsorblock", false)?,
        lyrics: flag(&h, "lyrics", false)?,
        deezer: flag(&h, "deezer", false)?,
        applemusic: flag(&h, "applemusic", false)?,
        http: flag(&h, "http", false)?,
        http_allow_private: flag(&h, "http_allow_private", false)?,
        plugins_dir,
        local_dir,
        plugin_settings,
        loudness_normalization: flag(&h, "loudness_normalization", false)?,
        track_encoding: match h.get("track_encoding").map(|s| s.trim()).unwrap_or("") {
            "" | "rl1" => rl_api::track::TrackEncoding::Rl1,
            "lavalink" => rl_api::track::TrackEncoding::Lavalink,
            v => bail!(
                "{}: track_encoding must be \"rl1\" or \"lavalink\": {v}",
                path.display()
            ),
        },
        update_check: flag(&h, "update_check", true)?,
        proxy,
        youtube_proxy,
        ip_block,
        ip_excluded,
        ip_retry_limit,
        youtube_tv_refresh_tokens: csv_list(&h, "youtube_tv_refresh_tokens"),
        youtube_android_vr_refresh_tokens: csv_list(&h, "youtube_android_vr_refresh_tokens"),
        youtube_cookies: h
            .get("youtube_cookies")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        youtube_cookie_file: h
            .get("youtube_cookie_file")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        state_file: h
            .get("state_file")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        hosted,
    })
}

type OutboundKeys = (
    Option<rl_youtube::outbound::Proxy>,
    Option<(rl_youtube::route::IpBlock, rl_youtube::route::Strategy)>,
);

/// `proxy`, `ip_block` and `ip_strategy`.
fn outbound_keys(h: &HashMap<String, String>) -> Result<OutboundKeys, String> {
    use rl_youtube::route::{IpBlock, RoutePlanner, Strategy};
    let get = |k: &str| h.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let proxy = get("proxy")
        .map(rl_youtube::outbound::Proxy::parse)
        .transpose()
        .map_err(|e| format!("proxy: {e}"))?;
    let strategy = match get("ip_strategy") {
        None => None,
        Some(s) => Some(Strategy::parse(s).ok_or_else(|| {
            format!("ip_strategy must be rotate_on_ban, load_balance, nano_switch or rotating_nano_switch, not {s:?}")
        })?),
    };
    let ip_block = match get("ip_block") {
        None if strategy.is_some() => return Err("ip_strategy is set but ip_block is not".into()),
        None => None,
        Some(b) => {
            let block = IpBlock::parse(b).map_err(|e| format!("ip_block: {e}"))?;
            let strategy = strategy.unwrap_or(Strategy::RotateOnBan);
            RoutePlanner::new(block, strategy)?;
            Some((block, strategy))
        }
    };
    if proxy.is_some() && ip_block.is_some() {
        return Err("proxy and ip_block cannot be used together (pick one)".into());
    }
    Ok((proxy, ip_block))
}

/// `youtube_proxy`: same syntax as `proxy`; not together with `proxy` or `ip_block`
/// (`other_outbound`: one of them is set).
fn youtube_proxy_key(
    h: &HashMap<String, String>,
    other_outbound: bool,
) -> Result<Option<rl_youtube::outbound::Proxy>, String> {
    let Some(value) = h
        .get("youtube_proxy")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let proxy =
        rl_youtube::outbound::Proxy::parse(value).map_err(|e| format!("youtube_proxy: {e}"))?;
    if other_outbound {
        return Err(
            "youtube_proxy cannot be used together with proxy or ip_block (pick one: proxy sends every source request through the proxy, youtube_proxy only YouTube audio the direct address cannot get)".into(),
        );
    }
    Ok(Some(proxy))
}

/// `ip_excluded` and `ip_retry_limit` (Lavalink's `excludedIps` and `retryLimit`); only with
/// `ip_block`.
fn planner_options(
    h: &HashMap<String, String>,
    block: Option<(rl_youtube::route::IpBlock, rl_youtube::route::Strategy)>,
) -> Result<(Vec<std::net::IpAddr>, u32), String> {
    let get = |k: &str| h.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let excluded = match get("ip_excluded") {
        None => Vec::new(),
        Some(list) => list
            .split(',')
            .map(|x| x.trim().trim_start_matches('/'))
            .filter(|x| !x.is_empty())
            .map(|x| {
                x.parse()
                    .map_err(|_| format!("ip_excluded: not an address: {x:?}"))
            })
            .collect::<Result<_, _>>()?,
    };
    let retry =
        match get("ip_retry_limit") {
            None => rl_youtube::route::DEFAULT_RETRY_LIMIT,
            Some(n) => n.parse::<u32>().ok().filter(|n| *n <= 20).ok_or_else(|| {
                format!("ip_retry_limit must be a number from 0 to 20, not {n:?}")
            })?,
        };
    match block {
        None if !excluded.is_empty() || get("ip_retry_limit").is_some() => {
            Err("ip_excluded / ip_retry_limit need ip_block".into())
        }
        None => Ok((excluded, retry)),
        Some((b, s)) => {
            rl_youtube::route::RoutePlanner::new(b, s)?.with_excluded(excluded.iter().copied())?;
            Ok((excluded, retry))
        }
    }
}

/// Applies `proxy` / `ip_block` / `youtube_proxy` to every source client made after this.
pub(crate) fn install_outbound(a: &Settings) -> anyhow::Result<()> {
    let planner = match a.ip_block {
        Some((b, s)) => Some(
            rl_youtube::route::RoutePlanner::new(b, s)
                .and_then(|p| p.with_excluded(a.ip_excluded.iter().copied()))
                .map_err(anyhow::Error::msg)?
                .with_retry_limit(a.ip_retry_limit),
        ),
        None => None,
    };
    rl_youtube::outbound::install(rl_youtube::outbound::Settings {
        proxy: a.proxy.clone(),
        planner,
        all_hosts: false,
    })
    .map_err(anyhow::Error::msg)?;
    if let Some(p) = &a.youtube_proxy {
        rl_youtube::outbound::install_youtube_proxy(p.clone()).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// `hosted_keys_url` turns hosted mode on; it then needs `hosted_token_file`.
fn hosted_settings(
    h: &HashMap<String, String>,
    path: &Path,
) -> anyhow::Result<Option<hosted::Settings>> {
    let get = |k: &str| h.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let Some(url) = get("hosted_keys_url") else {
        if get("hosted_token_file").is_some() || get("hosted_cache_file").is_some() {
            bail!(
                "{}: hosted_token_file/hosted_cache_file need hosted_keys_url",
                path.display()
            );
        }
        return Ok(None);
    };
    let Some(token_file) = get("hosted_token_file") else {
        bail!(
            "{}: hosted_keys_url needs hosted_token_file",
            path.display()
        );
    };
    let token = std::fs::read_to_string(token_file)
        .with_context(|| format!("cannot read hosted_token_file {token_file}"))?
        .trim()
        .to_owned();
    if token.is_empty() {
        bail!("hosted_token_file {token_file} is empty");
    }
    Ok(Some(hosted::Settings {
        keys_url: url.to_owned(),
        token,
        cache_file: get("hosted_cache_file").map(PathBuf::from),
        node: get("hosted_node_name").unwrap_or("main").to_owned(),
    }))
}

/// `spotify_client_id` + `spotify_client_secret`: Spotify is on if both are set; only one of them
/// is an error (so a half config does not silently stay off).
fn spotify_credentials(h: &HashMap<String, String>) -> anyhow::Result<Option<(String, String)>> {
    let get = |k: &str| {
        h.get(k)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    match (get("spotify_client_id"), get("spotify_client_secret")) {
        (Some(i), Some(s)) => Ok(Some((i, s))),
        (None, None) => Ok(None),
        _ => bail!("spotify_client_id and spotify_client_secret must be given together"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn planner_options_need_a_block() {
        use rl_youtube::route::{IpBlock, Strategy};
        let block = Some((
            IpBlock::parse("2001:db8::/120").unwrap(),
            Strategy::RotateOnBan,
        ));
        assert_eq!(planner_options(&keys(&[]), None).unwrap(), (vec![], 3));
        let (ex, n) = planner_options(
            &keys(&[
                ("ip_excluded", "2001:db8::1, /2001:db8::2"),
                ("ip_retry_limit", "0"),
            ]),
            block,
        )
        .unwrap();
        assert_eq!(ex.len(), 2);
        assert_eq!(n, 0);
        for bad in [
            vec![("ip_excluded", "2001:db8::1")],
            vec![("ip_retry_limit", "2")],
        ] {
            assert!(planner_options(&keys(&bad), None).is_err(), "{bad:?}");
        }
        for bad in [
            vec![("ip_excluded", "10.0.0.1")],
            vec![("ip_excluded", "nope")],
            vec![("ip_retry_limit", "-1")],
            vec![("ip_retry_limit", "99")],
        ] {
            assert!(planner_options(&keys(&bad), block).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn outbound_config() {
        let (p, b) = outbound_keys(&keys(&[])).unwrap();
        assert!(p.is_none() && b.is_none());
        let (p, _) = outbound_keys(&keys(&[("proxy", "socks5://u:p@10.0.0.2:1080")])).unwrap();
        assert_eq!(p.unwrap().to_string(), "socks5://10.0.0.2:1080");
        let (_, b) = outbound_keys(&keys(&[("ip_block", "2001:db8::/48")])).unwrap();
        assert_eq!(b.unwrap().1, rl_youtube::route::Strategy::RotateOnBan);
        let (_, b) = outbound_keys(&keys(&[
            ("ip_block", "2001:db8::/64"),
            ("ip_strategy", "NanoSwitch"),
        ]))
        .unwrap();
        assert_eq!(b.unwrap().1, rl_youtube::route::Strategy::NanoSwitch);
        for bad in [
            vec![("proxy", "1.2.3.4:80")],
            vec![("ip_strategy", "load_balance")],
            vec![("ip_block", "2001:db8::/48"), ("ip_strategy", "random")],
            vec![
                ("ip_block", "203.0.113.0/29"),
                ("ip_strategy", "rotating_nano_switch"),
            ],
            vec![("ip_block", "2001:db8::/48"), ("proxy", "http://p:3128")],
        ] {
            assert!(outbound_keys(&keys(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn youtube_proxy_config() {
        assert!(youtube_proxy_key(&keys(&[]), false).unwrap().is_none());
        let p = youtube_proxy_key(
            &keys(&[("youtube_proxy", "socks5h://u:p@192.168.0.10:1080")]),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.kind, rl_youtube::outbound::ProxyKind::Socks5h);
        assert_eq!(p.to_string(), "socks5h://192.168.0.10:1080");
        assert!(youtube_proxy_key(&keys(&[("youtube_proxy", "1.2.3.4:80")]), false).is_err());

        let dir = std::env::temp_dir().join(format!("rl-config-ytproxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.toml");
        let base = "password = \"x\"\nyoutube_proxy = \"socks5h://192.168.0.10:1080\"\n";
        std::fs::write(&path, base).unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(
            a.youtube_proxy.map(|p| p.to_string()).as_deref(),
            Some("socks5h://192.168.0.10:1080")
        );
        assert!(a.proxy.is_none() && a.ip_block.is_none());
        assert!(unknown_keys(&path).is_empty());
        for other in [
            "proxy = \"socks5://10.0.0.2:1080\"",
            "ip_block = \"2001:db8::/48\"",
        ] {
            std::fs::write(&path, format!("{base}{other}\n")).unwrap();
            let e = read_settings(&path).err().unwrap().to_string();
            assert!(
                e.contains("youtube_proxy cannot be used together with proxy or ip_block"),
                "{e}"
            );
        }
        // Without the key nothing changes.
        std::fs::write(&path, "password = \"x\"\n").unwrap();
        assert!(read_settings(&path).unwrap().youtube_proxy.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_file() {
        let h = parse_config(
            "\u{feff}# comment\n[server]\nlisten = \"0.0.0.0:2334\"\npassword = \"a#b\"  # comment\nqueue_depth = 20 # x\n",
        )
        .unwrap();
        assert_eq!(h["listen"], "0.0.0.0:2334");
        assert_eq!(h["password"], "a#b");
        assert_eq!(h["queue_depth"], "20");
        assert!(parse_config("broken line").is_err());
    }

    #[test]
    fn hosted_mode_refuses_plugins() {
        let dir = std::env::temp_dir().join(format!("rl-config-plugins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("token");
        std::fs::write(&token, "t").unwrap();
        let path = dir.join("a.toml");
        let hosted = format!(
            "hosted_keys_url = \"http://127.0.0.1:1/keys\"\nhosted_token_file = \"{}\"\n",
            token.display().to_string().replace('\\', "/")
        );
        std::fs::write(&path, &hosted).unwrap();
        assert!(read_settings(&path).is_ok());
        std::fs::write(&path, format!("{hosted}plugins_dir = \"plugins\"\n")).unwrap();
        let Err(e) = read_settings(&path) else {
            panic!("hosted mode with plugins_dir was accepted")
        };
        let e = e.to_string();
        assert!(e.contains("hosted mode"), "{e}");
        std::fs::write(&path, format!("{hosted}local_dir = \"music\"\n")).unwrap();
        let e = read_settings(&path).err().unwrap().to_string();
        assert!(e.contains("local_dir cannot be used in hosted mode"), "{e}");
        // Plugin settings: read per plugin, not reported as unknown keys.
        std::fs::write(
            &path,
            "password = \"x\"\nplugin.radio.limit = \"5\"\nplugin.bad = \"x\"\n",
        )
        .unwrap();
        assert!(read_settings(&path).is_err());
        std::fs::write(&path, "password = \"x\"\nplugin.radio.limit = \"5\"\n").unwrap();
        assert_eq!(
            read_settings(&path).unwrap().plugin_settings["radio"]["limit"],
            "5"
        );
        assert!(unknown_keys(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_encoding_key() {
        use rl_api::track::TrackEncoding;
        let dir = std::env::temp_dir().join(format!("rl-config-encoding-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.toml");
        for (line, want) in [
            ("", Some(TrackEncoding::Rl1)),
            ("track_encoding = \"rl1\"\n", Some(TrackEncoding::Rl1)),
            (
                "track_encoding = \"lavalink\"\n",
                Some(TrackEncoding::Lavalink),
            ),
            ("track_encoding = \"java\"\n", None),
        ] {
            std::fs::write(&path, format!("password = \"x\"\n{line}")).unwrap();
            assert_eq!(
                read_settings(&path).ok().map(|s| s.track_encoding),
                want,
                "{line}"
            );
        }
        assert!(unknown_keys(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn solver_choice() {
        let dir = std::env::temp_dir().join(format!("rl-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.toml");
        std::fs::write(
            &path,
            "password = \"x\"
",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(a.signature_solver, SolverChoice::Local);
        assert!(a.player_script_cache.is_none());
        std::fs::write(
            &path,
            "password = \"x\"
signature_solver = \"yt-cipher\"
player_script_cache = \"o\"
",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(a.signature_solver, SolverChoice::YtCipher);
        assert_eq!(a.player_script_cache, Some(PathBuf::from("o")));
        std::fs::write(
            &path,
            "password = \"x\"
signature_solver = \"other\"
",
        )
        .unwrap();
        assert!(read_settings(&path).is_err());
        // Spotify: both together; only one is an error; the market defaults to US.
        assert!(a.spotify.is_none());
        std::fs::write(
            &path,
            "password = \"x\"
spotify_client_id = \"id\"
spotify_client_secret = \"secret\"
",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(a.spotify, Some(("id".into(), "secret".into())));
        assert_eq!(a.spotify_market, "US");
        std::fs::write(
            &path,
            "password = \"x\"
spotify_client_id = \"id\"
",
        )
        .unwrap();
        assert!(read_settings(&path).is_err());
        // A token endpoint alone enables Spotify too.
        std::fs::write(
            &path,
            "password = \"x\"\nspotify_token_url = \"https://example.test/token\"\n",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(
            a.spotify_token_url.as_deref(),
            Some("https://example.test/token")
        );
        assert!(a.spotify.is_none());
        // `spotify_web`: links without any account (off by default).
        assert!(!a.spotify_web);
        std::fs::write(&path, "password = \"x\"\nspotify_web = true\n").unwrap();
        assert!(read_settings(&path).unwrap().spotify_web);
        // SoundCloud: off by default; a fixed client_id is optional.
        std::fs::write(&path, "password = \"x\"\n").unwrap();
        let a = read_settings(&path).unwrap();
        assert!(a.spotify_token_url.is_none());
        assert!(!a.soundcloud && a.soundcloud_client_id.is_none());
        std::fs::write(
            &path,
            "password = \"x\"\nsoundcloud = true\nsoundcloud_client_id = \"abc\"\n",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert!(a.soundcloud);
        assert_eq!(a.soundcloud_client_id.as_deref(), Some("abc"));
        std::fs::write(&path, "password = \"x\"\nsoundcloud = yes\n").unwrap();
        assert!(read_settings(&path).is_err());
        std::fs::write(&path, "password = \"x\"\nbandcamp = true\n").unwrap();
        assert!(read_settings(&path).unwrap().bandcamp);
        std::fs::write(&path, "password = \"x\"\ntwitch = true\n").unwrap();
        assert!(read_settings(&path).unwrap().twitch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dashboard_password_config() {
        let dir = std::env::temp_dir().join(format!("rl-config-dash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.toml");
        std::fs::write(&path, "password = \"node-secret\"\n").unwrap();
        assert!(read_settings(&path).unwrap().dashboard_password.is_none());
        std::fs::write(
            &path,
            "password = \"node-secret\"\ndashboard_password = \"dash-secret\"\n",
        )
        .unwrap();
        let a = read_settings(&path).unwrap();
        assert_eq!(a.dashboard_password.as_deref(), Some("dash-secret"));
        assert!(unknown_keys(&path).is_empty());
        // Same as the node password: refused.
        std::fs::write(
            &path,
            "password = \"same\"\ndashboard_password = \"same\"\n",
        )
        .unwrap();
        let e = read_settings(&path).err().unwrap().to_string();
        assert!(
            e.contains("dashboard_password must be different from password"),
            "{e}"
        );
        // Empty: dashboard off.
        std::fs::write(
            &path,
            "password = \"node-secret\"\ndashboard_password = \"\"\n",
        )
        .unwrap();
        assert!(read_settings(&path).unwrap().dashboard_password.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_keys_rejected() {
        let dir = std::env::temp_dir().join(format!("rl-config-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.toml");
        for (old, new) in RENAMED_KEYS {
            // Together with a valid new config, so the old key alone causes the error.
            std::fs::write(&path, format!("password = \"x\"\n{old} = \"1\"\n")).unwrap();
            let e = read_settings(&path).err().unwrap().to_string();
            assert!(e.contains(old) && e.contains(new), "{e}");
        }
        // An old file starting with `parola` names the new key, not "password cannot be empty".
        std::fs::write(&path, "parola = \"x\"\ncozucu = \"yerel\"\n").unwrap();
        let e = read_settings(&path).err().unwrap().to_string();
        assert!(e.contains("password") && e.contains("renamed"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_keys_and_typos() {
        let dir = std::env::temp_dir().join(format!("rl-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rezaletlink.toml");
        std::fs::write(
            &path,
            "password = \"x\"
soundclod = true
listen = \"127.0.0.1:1\"
weird_thing = 1
parola = \"y\"
",
        )
        .unwrap();
        let u = unknown_keys(&path);
        assert_eq!(
            u,
            [
                ("soundclod".to_owned(), Some("soundcloud")),
                ("weird_thing".to_owned(), None)
            ]
        );
        assert_eq!(distance("twich", "twitch"), 1);
        assert_eq!(distance("", "http"), 4);
        // Every key the parser reads is known.
        for k in KEYS {
            assert!(
                include_str!("config.rs").contains(&format!("\"{k}\"")),
                "{k}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
