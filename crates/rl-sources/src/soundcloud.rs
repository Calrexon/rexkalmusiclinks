//! SoundCloud source (like Lavalink's built-in one): no API key. The public `client_id` of the
//! SoundCloud web player is read from its JavaScript bundles and used with `api-v2`.
//!
//! - `client_id`: `https://soundcloud.com/` lists the bundles (`a-v2.sndcdn.com/assets/*.js`);
//!   they are searched from the last one for `client_id`. Kept in memory; on 401/403 it is read
//!   again (once per call). Concurrent calls make a single scrape: a call whose rejected id was
//!   already replaced uses the new one, and an id read less than [`MIN_REREAD`] ago is not read
//!   again (the refusal is then about the track, not the id). A fixed one can be configured
//!   instead (`soundcloud_client_id`).
//! - Loading: `scsearch:` → `/search/tracks`; a track or set URL → `/resolve`. A profile
//!   (`soundcloud.com/<user>`, `/tracks`), `/popular-tracks`, `/likes` or `/reposts` page → that
//!   list of the user as a playlist (liked or reposted sets are left out), at most
//!   [`MAX_USER_TRACKS`] tracks. Set entries that
//!   come as stubs are fetched with `/tracks?ids=` (at most [`IDS_PER_REQUEST`] at a time) and put
//!   back in the set's order. `on.soundcloud.com` short links are followed only to soundcloud.com.
//! - Playing ([`SoundCloud::stream`]): the track is resolved again (its `track_authorization` and
//!   the signed urls are per response), an HLS AAC transcoding is chosen (160 kbps, else 96 kbps;
//!   older uploads that only have MP3: the progressive MP3 file) and its url asked for. Go+
//!   previews (`SNIP`) and blocked tracks are not playable; search results and sets leave them
//!   out.
//!
//! The `client_id`, `track_authorization` and signed urls never go to a log or an error message;
//! the `client_id` is only sent to `api-v2.soundcloud.com`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::cache::TtlCache;
use crate::encoding::percent_encode;
use crate::transport::{Transport, TransportResponse};

pub const API: &str = "https://api-v2.soundcloud.com";
const HOME: &str = "https://soundcloud.com/";
const SCRIPTS: &str = "https://a-v2.sndcdn.com/assets/";
/// The web player's bundles are asked for as a browser.
const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
     Gecko) Chrome/130.0.0.0 Safari/537.36";
/// `scsearch:` results asked for (unplayable ones are then left out).
pub const SEARCH_LIMIT: u32 = 20;
/// At most this many tracks are read from a set.
pub const MAX_TRACKS: usize = 1000;
/// At most this many tracks are read from a user's page (tracks, likes, reposts).
pub const MAX_USER_TRACKS: usize = 500;
/// Pages read from a user's list (200 entries each).
const MAX_USER_PAGES: usize = 5;
/// Track ids per `/tracks?ids=` request.
pub const IDS_PER_REQUEST: usize = 50;
/// At most this many bundles are searched for the `client_id`.
const MAX_SCRIPTS: usize = 12;
/// Upper limit of a single request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper limit of one API call including retries (the bot waits 10 s for `loadtracks`).
const TOTAL_TIMEOUT: Duration = Duration::from_secs(9);
/// Upper limit of reading the `client_id` from the web player.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(8);
const RETRY_DELAY: Duration = Duration::from_millis(300);
/// A `client_id` read less than this long ago is not read again when it is refused.
pub const MIN_REREAD: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 3;
const CACHE_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundCloudError {
    NotFound,
    /// The track exists but cannot be played (the reason, for the user).
    Unplayable(String),
    Other(String),
}

impl fmt::Display for SoundCloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SoundCloudError::NotFound => f.write_str("not found on SoundCloud"),
            SoundCloudError::Unplayable(m) | SoundCloudError::Other(m) => f.write_str(m),
        }
    }
}

use SoundCloudError::{NotFound, Other, Unplayable};

/// What a `loadtracks` identifier is for SoundCloud.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `scsearch:` (trimmed query).
    Search(String),
    /// A track or set URL, normalized: `https://soundcloud.com/<path>` without query, or an
    /// `https://on.soundcloud.com/<code>` short link.
    Url(String),
}

/// `scsearch:…` or a soundcloud.com URL (`www.`, `m.`, `on.`); anything else `None`.
pub fn identify(identifier: &str) -> Option<Target> {
    let s = identifier.trim();
    if let Some(q) = s.strip_prefix("scsearch:") {
        return Some(Target::Search(q.trim().to_owned()));
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    if path.is_empty() || path.contains("..") || !path.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    match host.to_ascii_lowercase().as_str() {
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" => {
            Some(Target::Url(format!("https://soundcloud.com/{path}")))
        }
        "on.soundcloud.com" => Some(Target::Url(format!("https://on.soundcloud.com/{path}"))),
        _ => None,
    }
}

/// A SoundCloud track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundCloudTrack {
    /// Numeric track id.
    pub id: String,
    /// Permalink (with the secret token for private tracks): what is resolved when playing.
    pub url: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
}

/// A SoundCloud set (playlist or album).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundCloudPlaylist {
    pub name: String,
    pub url: String,
    pub author: String,
    pub artwork_url: Option<String>,
    /// Playable tracks in the set's order.
    pub tracks: Vec<SoundCloudTrack>,
    /// Tracks in the set according to SoundCloud (including unplayable ones).
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    Track(SoundCloudTrack),
    Playlist(SoundCloudPlaylist),
}

/// The audio of a track: an HLS media playlist with fMP4 AAC segments, or (MP3-only uploads) a
/// plain MP3 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// Signed; never logged.
    pub url: String,
    /// `aac_160k`, `aac_96k` or e.g. `mp3_0_1`.
    pub preset: String,
    /// `url` is a progressive MP3 file (not an HLS playlist).
    pub mp3: bool,
}

impl fmt::Display for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.mp3 { "MP3" } else { "HLS" };
        write!(f, "SoundCloud {kind} {}", self.preset)
    }
}

/// SoundCloud `api-v2` client.
pub struct SoundCloud {
    transport: Arc<dyn Transport>,
    /// Configured `client_id` (then none is scraped).
    fixed: Option<String>,
    /// The scraped `client_id` and when it was read.
    client_id: tokio::sync::Mutex<Option<(String, Instant)>>,
    min_reread: Duration,
    cache: TtlCache<Loaded>,
}

impl fmt::Debug for SoundCloud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SoundCloud")
            .field("fixed_client_id", &self.fixed.is_some())
            .finish_non_exhaustive()
    }
}

/// The first 32-character alphanumeric value after a `client_id` key in a bundle.
pub fn find_client_id(text: &str) -> Option<String> {
    for key in [
        "client_id:\"",
        "client_id=\"",
        "\"client_id\":\"",
        "client_id=",
    ] {
        for (i, _) in text.match_indices(key) {
            let value: String = text[i + key.len()..]
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .take(33)
                .collect();
            if value.len() == 32 {
                return Some(value);
            }
        }
    }
    None
}

/// Bundle urls in the web player's page, in page order.
fn script_urls(html: &str) -> Vec<String> {
    html.match_indices(SCRIPTS)
        .filter_map(|(i, _)| {
            let rest = &html[i..];
            let end = rest.find(['"', '\'', ' ', '>'])?;
            let u = &rest[..end];
            u.ends_with(".js").then(|| u.to_owned())
        })
        .collect()
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A larger artwork (`-large` is 100×100).
fn artwork(v: &Value) -> Option<String> {
    text(&v["artwork_url"])
        .or_else(|| text(&v["user"]["avatar_url"]))
        .map(|u| u.replace("-large.", "-t500x500."))
}

/// The transcoding to play: HLS fMP4 AAC, not a preview, 160 kbps first; else a progressive MP3.
fn pick_transcoding(v: &Value) -> Option<&Value> {
    let list = v["media"]["transcodings"].as_array()?;
    let usable = |t: &&Value| {
        t["format"]["protocol"] == "hls"
            && t["format"]["mime_type"]
                .as_str()
                .is_some_and(|m| m.starts_with("audio/mp4"))
            && t["snipped"] != true
            && t["url"].as_str().is_some()
    };
    let preset = |t: &Value| t["preset"].as_str().unwrap_or("").to_owned();
    list.iter()
        .filter(usable)
        .find(|t| preset(t) == "aac_160k")
        .or_else(|| list.iter().filter(usable).find(|t| preset(t) == "aac_96k"))
        .or_else(|| list.iter().find(usable))
        .or_else(|| {
            list.iter().find(|t| {
                t["format"]["protocol"] == "progressive"
                    && t["format"]["mime_type"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("audio/mpeg"))
                    && t["snipped"] != true
                    && t["url"].as_str().is_some()
            })
        })
}

/// Why a track cannot be played, if it cannot.
fn unplayable(v: &Value) -> Option<String> {
    match v["policy"].as_str() {
        Some("SNIP") => {
            return Some(
                "this is a SoundCloud Go+ track: SoundCloud only gives a 30-second preview".into(),
            );
        }
        Some("BLOCK") => return Some("this SoundCloud track is not available here".into()),
        _ => {}
    }
    if v["streamable"] == false {
        return Some("this SoundCloud track cannot be streamed".into());
    }
    if pick_transcoding(v).is_none() {
        return Some("this SoundCloud track has no format RezaletLink can play".into());
    }
    None
}

/// A list on a user's profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserPage {
    Tracks,
    Popular,
    Likes,
    Reposts,
}

/// `https://soundcloud.com/<user>/<tab>` → (the profile URL, the tab), for the profile tabs that
/// are track lists. (A bare profile URL resolves to a user by itself.)
fn user_page(url: &str) -> Option<(String, UserPage)> {
    let path = url.strip_prefix("https://soundcloud.com/")?;
    let (user, tab) = path.split_once('/')?;
    let page = match tab {
        "tracks" => UserPage::Tracks,
        "popular-tracks" => UserPage::Popular,
        "likes" => UserPage::Likes,
        "reposts" => UserPage::Reposts,
        _ => return None,
    };
    Some((format!("https://soundcloud.com/{user}"), page))
}

/// A `next_href` without its own `client_id` (the current one is added when it is asked for).
fn without_client_id(u: &str) -> String {
    let Some((base, query)) = u.split_once('?') else {
        return u.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.starts_with("client_id="))
        .collect();
    if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

/// A full track object (`None` for a stub or something else).
fn parse_track(v: &Value) -> Option<SoundCloudTrack> {
    if v["kind"] != "track" {
        return None;
    }
    let id = v["id"].as_u64()?;
    let mut url = text(&v["permalink_url"]).filter(|u| u.starts_with("https://soundcloud.com/"))?;
    if v["sharing"] == "private"
        && let Some(secret) = text(&v["secret_token"])
    {
        url = format!("{url}/{secret}");
    }
    Some(SoundCloudTrack {
        id: id.to_string(),
        url,
        title: text(&v["title"])?,
        author: text(&v["user"]["username"]).unwrap_or_else(|| "Unknown artist".into()),
        duration_ms: v["duration"].as_u64().unwrap_or(0),
        artwork_url: artwork(v),
        isrc: text(&v["publisher_metadata"]["isrc"]),
    })
}

/// Playable tracks of a search or `/tracks` response.
fn playable_tracks<'a>(list: impl Iterator<Item = &'a Value>) -> Vec<SoundCloudTrack> {
    list.filter(|v| unplayable(v).is_none())
        .filter_map(parse_track)
        .collect()
}

impl SoundCloud {
    /// `client_id`: a fixed one (from the config); `None`: read from the web player.
    pub fn new(transport: Arc<dyn Transport>, client_id: Option<&str>) -> Self {
        SoundCloud {
            transport,
            fixed: client_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            client_id: tokio::sync::Mutex::new(None),
            min_reread: MIN_REREAD,
            cache: TtlCache::new(CACHE_LIMIT),
        }
    }

    /// Keeps loaded tracks and sets for `ttl` (the bot loads the same URL in autocomplete and
    /// right after in `/play`). Playing never uses the cache.
    pub fn with_cache(mut self, ttl: Duration) -> Self {
        self.cache.set_ttl(ttl);
        self
    }

    /// Reads the `client_id` in the background (so the first load does not wait for it).
    pub fn warm(self: &Arc<Self>) {
        let s = self.clone();
        tokio::spawn(async move {
            match s.client_id(None).await {
                Ok(_) => info!("SoundCloud: client_id ready"),
                Err(e) => warn!("SoundCloud: could not read client_id yet: {e}"),
            }
        });
    }

    async fn send(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<TransportResponse, String> {
        tokio::time::timeout(timeout, self.transport.request(false, url, headers, None))
            .await
            .map_err(|_| format!("no response within {:.1} s", timeout.as_secs_f32()))?
    }

    /// The `client_id`. `rejected`: the id SoundCloud just refused; it is read again unless
    /// another call already did, or it was read less than `min_reread` ago (then the same id comes
    /// back). The lock is held while reading: concurrent calls make a single scrape.
    async fn client_id(&self, rejected: Option<&str>) -> Result<String, SoundCloudError> {
        if let Some(id) = &self.fixed {
            return Ok(id.clone());
        }
        let mut current = self.client_id.lock().await;
        if let Some((id, read_at)) = current.as_ref() {
            match rejected {
                None => return Ok(id.clone()),
                Some(r) if r != id => return Ok(id.clone()),
                Some(_) if read_at.elapsed() < self.min_reread => return Ok(id.clone()),
                Some(_) => {}
            }
        }
        let id = tokio::time::timeout(SCRAPE_TIMEOUT, self.scrape())
            .await
            .map_err(|_| Other("SoundCloud: reading client_id timed out".into()))??;
        debug!("SoundCloud client_id read from the web player");
        *current = Some((id.clone(), Instant::now()));
        Ok(id)
    }

    async fn scrape(&self) -> Result<String, SoundCloudError> {
        let headers = [("user-agent", BROWSER), ("accept", "text/html")];
        let page = self
            .send(HOME, &headers, REQUEST_TIMEOUT)
            .await
            .map_err(|e| Other(format!("SoundCloud page: {e}")))?;
        if page.status != 200 {
            return Err(Other(format!("SoundCloud page: HTTP {}", page.status)));
        }
        let html = String::from_utf8_lossy(&page.body);
        let scripts = script_urls(&html);
        let headers = [("user-agent", BROWSER), ("accept", "*/*")];
        for u in scripts.iter().rev().take(MAX_SCRIPTS) {
            let Ok(c) = self.send(u, &headers, REQUEST_TIMEOUT).await else {
                continue;
            };
            if c.status == 200
                && let Some(id) = find_client_id(&String::from_utf8_lossy(&c.body))
            {
                return Ok(id);
            }
        }
        Err(Other(format!(
            "SoundCloud: client_id not found in the web player ({} scripts)",
            scripts.len()
        )))
    }

    /// JSON from `api-v2` (`path` from the root, e.g. `/resolve?url=…`, or a full `api-v2` url).
    async fn api(&self, path: &str) -> Result<Value, SoundCloudError> {
        let base = if path.starts_with('/') {
            format!("{API}{path}")
        } else if path.starts_with(&format!("{API}/")) {
            path.to_owned()
        } else {
            return Err(Other("unexpected SoundCloud url".into()));
        };
        let separator = if base.contains('?') { '&' } else { '?' };
        let start = Instant::now();
        let mut refreshed = false;
        let mut last_error = String::new();
        for attempt in 1..=MAX_ATTEMPTS {
            let timeout = TOTAL_TIMEOUT
                .saturating_sub(start.elapsed())
                .min(REQUEST_TIMEOUT);
            if attempt > 1 && timeout < Duration::from_secs(1) {
                break;
            }
            let id = self.client_id(None).await?;
            let url = format!("{base}{separator}client_id={id}");
            let headers = [("user-agent", BROWSER), ("accept", "application/json")];
            let c = match self.send(&url, &headers, timeout).await {
                Ok(c) => c,
                Err(e) => {
                    last_error = format!("SoundCloud request failed: {e}");
                    warn!(attempt, "{last_error}");
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
            };
            match c.status {
                200..=299 => {
                    return serde_json::from_slice(&c.body)
                        .map_err(|_| Other("SoundCloud response is not JSON".into()));
                }
                401 | 403 if !refreshed && self.fixed.is_none() => {
                    debug!(
                        status = c.status,
                        "SoundCloud rejected the client_id; reading it again"
                    );
                    refreshed = true;
                    if self.client_id(Some(&id)).await? == id {
                        // The id is still the current one: the refusal is about the request.
                        return Err(Other(format!(
                            "SoundCloud refused the request (HTTP {})",
                            c.status
                        )));
                    }
                }
                401 | 403 if self.fixed.is_some() => {
                    return Err(Other(format!(
                        "SoundCloud rejected the configured soundcloud_client_id (HTTP {})",
                        c.status
                    )));
                }
                404 => return Err(NotFound),
                429 => return Err(Other("SoundCloud rate limit hit; try again later".into())),
                s if matches!(s, 500 | 502 | 503 | 504) => {
                    last_error = format!("SoundCloud API HTTP {s}");
                    warn!(attempt, "{last_error}; retrying");
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                s => return Err(Other(format!("SoundCloud API HTTP {s}"))),
            }
        }
        if last_error.is_empty() {
            last_error = "SoundCloud request failed (attempt limit)".into();
        }
        Err(Other(last_error))
    }

    /// `on.soundcloud.com` short link → the soundcloud.com URL it points to (only that host).
    async fn expand(&self, url: &str) -> Result<String, SoundCloudError> {
        if !url.starts_with("https://on.soundcloud.com/") {
            return Ok(url.to_owned());
        }
        let mut current = url.to_owned();
        for _ in 0..3 {
            let c = self
                .send(&current, &[("user-agent", BROWSER)], REQUEST_TIMEOUT)
                .await
                .map_err(|e| Other(format!("SoundCloud short link: {e}")))?;
            let Some(location) = c.location.filter(|_| (300..400).contains(&c.status)) else {
                return Err(NotFound);
            };
            match identify(&location) {
                Some(Target::Url(u)) if u.starts_with("https://soundcloud.com/") => return Ok(u),
                Some(Target::Url(u)) => current = u,
                _ => return Err(Other("SoundCloud short link points elsewhere".into())),
            }
        }
        Err(Other("SoundCloud short link: too many redirects".into()))
    }

    /// The `/resolve` object of a soundcloud.com URL.
    async fn resolve(&self, url: &str) -> Result<Value, SoundCloudError> {
        let url = self.expand(url).await?;
        self.api(&format!("/resolve?url={}", percent_encode(&url)))
            .await
    }

    /// `scsearch:`: playable tracks.
    pub async fn search(&self, query: &str) -> Result<Vec<SoundCloudTrack>, SoundCloudError> {
        let v = self
            .api(&format!(
                "/search/tracks?q={}&limit={SEARCH_LIMIT}&offset=0",
                percent_encode(query)
            ))
            .await?;
        let list = v["collection"]
            .as_array()
            .map(|a| a.iter())
            .unwrap_or_default();
        Ok(playable_tracks(list))
    }

    /// A track, set or user page URL (from [`identify`]).
    pub async fn load(&self, url: &str) -> Result<Loaded, SoundCloudError> {
        if let Some(l) = self.cache.get(url) {
            return Ok(l);
        }
        let (resolve_url, page) = match user_page(url) {
            Some((user, page)) => (user, Some(page)),
            None => (url.to_owned(), None),
        };
        let v = self.resolve(&resolve_url).await?;
        let l = match v["kind"].as_str() {
            Some("user") => Loaded::Playlist(
                self.user_list(&v, page.unwrap_or(UserPage::Tracks), url)
                    .await?,
            ),
            _ if page.is_some() => return Err(NotFound),
            Some("track") => {
                if let Some(why) = unplayable(&v) {
                    return Err(Unplayable(why));
                }
                Loaded::Track(
                    parse_track(&v).ok_or(Other("SoundCloud track is incomplete".into()))?,
                )
            }
            Some("playlist") => Loaded::Playlist(self.playlist(&v).await?),
            Some(kind) => {
                return Err(Other(format!(
                    "SoundCloud {kind} links are not supported; use a track, set or profile link"
                )));
            }
            None => return Err(NotFound),
        };
        self.cache.put(url, l.clone());
        Ok(l)
    }

    /// A user's tracks / popular tracks / likes / reposts as a playlist (liked or reposted sets
    /// are left out). `url`: the page that was loaded.
    async fn user_list(
        &self,
        user: &Value,
        page: UserPage,
        url: &str,
    ) -> Result<SoundCloudPlaylist, SoundCloudError> {
        let id = user["id"].as_u64().ok_or(NotFound)?;
        let name = text(&user["username"]).unwrap_or_else(|| "SoundCloud user".into());
        let (path, title) = match page {
            UserPage::Tracks => (format!("/users/{id}/tracks"), name.clone()),
            UserPage::Popular => (
                format!("/users/{id}/toptracks"),
                format!("Popular tracks of {name}"),
            ),
            UserPage::Likes => (format!("/users/{id}/likes"), format!("Likes of {name}")),
            UserPage::Reposts => (
                format!("/stream/users/{id}/reposts"),
                format!("Reposts of {name}"),
            ),
        };
        let mut next = Some(format!("{path}?limit=200&linked_partitioning=1"));
        let mut tracks: Vec<Value> = Vec::new();
        for _ in 0..MAX_USER_PAGES {
            let Some(p) = next.take() else {
                break;
            };
            let r = self.api(&p).await?;
            for e in r["collection"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                // Tracks come as they are; likes and reposts wrap them (`track` / `playlist`).
                let t = if e["kind"] == "track" { e } else { &e["track"] };
                if t["kind"] == "track" {
                    tracks.push(t.clone());
                }
            }
            if tracks.len() >= MAX_USER_TRACKS {
                tracks.truncate(MAX_USER_TRACKS);
                break;
            }
            next = r["next_href"]
                .as_str()
                .filter(|u| u.starts_with(&format!("{API}/")))
                .map(without_client_id);
        }
        let list = serde_json::json!({
            "title": title,
            "permalink_url": url,
            "user": {"username": name},
            "artwork_url": user["avatar_url"],
            "track_count": tracks.len(),
            "tracks": tracks,
        });
        self.playlist(&list).await
    }

    /// A set: full entries as they are, stubs fetched by id; the set's order is kept.
    async fn playlist(&self, v: &Value) -> Result<SoundCloudPlaylist, SoundCloudError> {
        let entries: Vec<&Value> = v["tracks"]
            .as_array()
            .map(|a| a.iter().take(MAX_TRACKS).collect())
            .unwrap_or_default();
        let mut full: HashMap<u64, Value> = HashMap::new();
        let mut missing = Vec::new();
        for e in &entries {
            let Some(id) = e["id"].as_u64() else {
                continue;
            };
            if e["media"].is_object() && e["title"].is_string() {
                full.insert(id, (*e).clone());
            } else {
                missing.push(id);
            }
        }
        for ids in missing.chunks(IDS_PER_REQUEST) {
            let list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            let r = self
                .api(&format!("/tracks?ids={}", percent_encode(&list)))
                .await?;
            for t in r.as_array().map(Vec::as_slice).unwrap_or_default() {
                if let Some(id) = t["id"].as_u64() {
                    full.insert(id, t.clone());
                }
            }
        }
        let tracks = playable_tracks(
            entries
                .iter()
                .filter_map(|e| e["id"].as_u64())
                .filter_map(|id| full.get(&id)),
        );
        let total = v["track_count"]
            .as_u64()
            .map_or(entries.len(), |n| n as usize);
        if tracks.len() < total {
            debug!(
                total,
                playable = tracks.len(),
                "SoundCloud set: some tracks left out"
            );
        }
        Ok(SoundCloudPlaylist {
            name: text(&v["title"]).unwrap_or_else(|| "SoundCloud set".into()),
            url: text(&v["permalink_url"]).unwrap_or_default(),
            author: text(&v["user"]["username"]).unwrap_or_default(),
            artwork_url: artwork(v),
            tracks,
            total,
        })
    }

    /// The audio of the track at `url` (a track's [`SoundCloudTrack::url`]); always fresh.
    pub async fn stream(&self, url: &str) -> Result<Stream, SoundCloudError> {
        let v = self.resolve(url).await?;
        if v["kind"] != "track" {
            return Err(Other("not a SoundCloud track".into()));
        }
        if let Some(why) = unplayable(&v) {
            return Err(Unplayable(why));
        }
        let t = pick_transcoding(&v).ok_or(Unplayable("no playable format".into()))?;
        let preset = t["preset"].as_str().unwrap_or("hls").to_owned();
        let mp3 = t["format"]["protocol"] == "progressive";
        let transcoding = t["url"].as_str().unwrap_or_default();
        if !transcoding.starts_with(&format!("{API}/")) || transcoding.contains('?') {
            return Err(Other("unexpected SoundCloud transcoding url".into()));
        }
        let path = match text(&v["track_authorization"]) {
            Some(a) => format!("{transcoding}?track_authorization={}", percent_encode(&a)),
            None => transcoding.to_owned(),
        };
        let r = self.api(&path).await?;
        let url = text(&r["url"])
            .filter(|u| u.starts_with("https://"))
            .ok_or(Other("SoundCloud gave no stream url".into()))?;
        Ok(Stream { url, preset, mp3 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeTransport;
    use serde_json::json;

    const ID: &str = "abcdefghijABCDEFGHIJ0123456789xy";

    fn track_json(id: u64, policy: &str, presets: &[(&str, &str)]) -> Value {
        json!({
            "kind": "track",
            "id": id,
            "title": format!("Song {id}"),
            "duration": 213886,
            "permalink_url": format!("https://soundcloud.com/artist/song-{id}"),
            "artwork_url": format!("https://i1.sndcdn.com/artworks-{id}-large.jpg"),
            "user": {"username": "Artist"},
            "policy": policy,
            "streamable": true,
            "track_authorization": "AUTH",
            "publisher_metadata": {"isrc": "USRC17607839"},
            "media": {"transcodings": presets.iter().map(|(preset, mime)| json!({
                "url": format!("{API}/media/soundcloud:tracks:{id}/x/stream/hls"),
                "preset": preset,
                "snipped": policy == "SNIP",
                "format": {"protocol": "hls", "mime_type": mime},
            })).collect::<Vec<_>>()},
        })
    }

    fn aac() -> Vec<(&'static str, &'static str)> {
        vec![
            ("aac_160k", "audio/mp4; codecs=\"mp4a.40.2\""),
            ("aac_96k", "audio/mp4; codecs=\"mp4a.40.2\""),
            ("abr_sq", "audio/mpegurl"),
        ]
    }

    /// A fake SoundCloud web player whose last bundle has the client_id.
    fn fake() -> Arc<FakeTransport> {
        let t = FakeTransport::new();
        t.add(
            HOME,
            200,
            &format!(
                "<script crossorigin src=\"{SCRIPTS}0-a.js\"></script><script crossorigin src=\"{SCRIPTS}1-b.js\"></script>"
            ),
        );
        t.add(&format!("{SCRIPTS}0-a.js"), 200, "nothing here");
        t.add(
            &format!("{SCRIPTS}1-b.js"),
            200,
            &format!("x={{client_id:\"{ID}\",env:\"production\"}}"),
        );
        Arc::new(t)
    }

    fn client(t: &Arc<FakeTransport>) -> SoundCloud {
        let mut s = SoundCloud::new(t.clone(), None);
        s.min_reread = Duration::ZERO;
        s
    }

    fn scrapes(t: &FakeTransport) -> usize {
        t.history().iter().filter(|r| r.contains(HOME)).count()
    }

    #[tokio::test]
    async fn client_id_is_read_once_for_concurrent_refusals() {
        let t = fake();
        let s = client(&t);
        assert_eq!(s.client_id(None).await.unwrap(), ID);
        assert_eq!(scrapes(&t), 1);
        // Another call already replaced the id this one had: no new scrape.
        assert_eq!(s.client_id(Some("an-older-id")).await.unwrap(), ID);
        assert_eq!(scrapes(&t), 1);
        // The current id refused: read again.
        assert_eq!(s.client_id(Some(ID)).await.unwrap(), ID);
        assert_eq!(scrapes(&t), 2);
        // Read moments ago: not read again, the same id comes back.
        let mut s = client(&t);
        s.min_reread = MIN_REREAD;
        s.client_id(None).await.unwrap();
        assert_eq!(s.client_id(Some(ID)).await.unwrap(), ID);
        assert_eq!(scrapes(&t), 3);
        // Ten loads refused at once: one scrape, then each gets the same id back and fails.
        let t = fake();
        t.add(&format!("{API}/resolve"), 403, "");
        let s = Arc::new(client(&t));
        s.client_id(None).await.unwrap();
        let mut s2 = SoundCloud::new(t.clone(), None);
        s2.min_reread = MIN_REREAD;
        let s2 = Arc::new(s2);
        s2.client_id(None).await.unwrap();
        let before = scrapes(&t);
        let calls: Vec<_> = (0..10)
            .map(|i| {
                let s2 = s2.clone();
                tokio::spawn(
                    async move { s2.load(&format!("https://soundcloud.com/a/t{i}")).await },
                )
            })
            .collect();
        for c in calls {
            let e = c.await.unwrap().unwrap_err();
            assert!(e.to_string().contains("refused"), "{e}");
        }
        assert_eq!(scrapes(&t), before, "a fresh id is not read again");
    }

    #[test]
    fn identifies_search_and_urls() {
        assert_eq!(
            identify("scsearch: lofi "),
            Some(Target::Search("lofi".into()))
        );
        assert_eq!(
            identify("https://soundcloud.com/forss/flickermood?si=abc&utm_source=x"),
            Some(Target::Url(
                "https://soundcloud.com/forss/flickermood".into()
            ))
        );
        assert_eq!(
            identify("https://m.soundcloud.com/forss/sets/soulhack/"),
            Some(Target::Url(
                "https://soundcloud.com/forss/sets/soulhack".into()
            ))
        );
        assert_eq!(
            identify("https://on.soundcloud.com/AbC12"),
            Some(Target::Url("https://on.soundcloud.com/AbC12".into()))
        );
        assert_eq!(identify("https://soundcloud.com/"), None);
        assert_eq!(identify("https://evil.com/soundcloud.com/x"), None);
        assert_eq!(identify("https://soundcloud.com.evil.com/x"), None);
        assert_eq!(identify("ytsearch:x"), None);
    }

    #[test]
    fn client_id_and_scripts() {
        assert_eq!(
            find_client_id(&format!("a,client_id:\"{ID}\",b")),
            Some(ID.into())
        );
        assert_eq!(
            find_client_id(&format!("?client_id={ID}&x")),
            Some(ID.into())
        );
        assert_eq!(find_client_id("client_id:\"short\""), None);
        assert_eq!(find_client_id(&format!("client_id:\"{ID}z\"")), None);
        let html = format!("<script src=\"{SCRIPTS}1.js\"></script><link href=\"{SCRIPTS}x.css\">");
        assert_eq!(script_urls(&html), vec![format!("{SCRIPTS}1.js")]);
    }

    #[test]
    fn transcoding_choice_and_playability() {
        let v = track_json(1, "ALLOW", &aac());
        assert_eq!(pick_transcoding(&v).unwrap()["preset"], "aac_160k");
        let v = track_json(1, "ALLOW", &aac()[1..]);
        assert_eq!(pick_transcoding(&v).unwrap()["preset"], "aac_96k");
        assert!(unplayable(&v).is_none());
        let snip = track_json(1, "SNIP", &[("mp3_1_0", "audio/mpeg")]);
        assert!(unplayable(&snip).unwrap().contains("Go+"));
        // MP3 only as HLS: no format we play.
        let mp3_hls = track_json(1, "ALLOW", &[("mp3_0_1", "audio/mpeg")]);
        assert!(unplayable(&mp3_hls).unwrap().contains("no format"));
        // MP3-only upload with a progressive file: that one is played.
        let mut mp3 = mp3_hls.clone();
        let mut progressive = mp3["media"]["transcodings"][0].clone();
        progressive["format"]["protocol"] = json!("progressive");
        progressive["url"] = json!(format!(
            "{API}/media/soundcloud:tracks:1/x/stream/progressive"
        ));
        mp3["media"]["transcodings"]
            .as_array_mut()
            .unwrap()
            .push(progressive);
        assert!(unplayable(&mp3).is_none());
        assert_eq!(
            pick_transcoding(&mp3).unwrap()["format"]["protocol"],
            "progressive"
        );
        // AAC still wins when both exist.
        let mut both = track_json(1, "ALLOW", &aac());
        let p = mp3["media"]["transcodings"][1].clone();
        both["media"]["transcodings"]
            .as_array_mut()
            .unwrap()
            .push(p);
        assert_eq!(pick_transcoding(&both).unwrap()["preset"], "aac_160k");
        let t = parse_track(&track_json(7, "ALLOW", &aac())).unwrap();
        assert_eq!(t.id, "7");
        assert_eq!(t.url, "https://soundcloud.com/artist/song-7");
        assert_eq!(
            t.artwork_url.as_deref(),
            Some("https://i1.sndcdn.com/artworks-7-t500x500.jpg")
        );
        assert_eq!(t.isrc.as_deref(), Some("USRC17607839"));
        let mut private = track_json(8, "ALLOW", &aac());
        private["sharing"] = json!("private");
        private["secret_token"] = json!("s-XyZ");
        assert_eq!(
            parse_track(&private).unwrap().url,
            "https://soundcloud.com/artist/song-8/s-XyZ"
        );
    }

    #[tokio::test]
    async fn search_leaves_out_unplayable_and_scrapes_once() {
        let t = fake();
        t.add(
            &format!("{API}/search/tracks"),
            200,
            &json!({"collection": [
                track_json(1, "ALLOW", &aac()),
                track_json(2, "SNIP", &[("mp3_1_0", "audio/mpeg")]),
                track_json(3, "ALLOW", &aac()[1..]),
            ]})
            .to_string(),
        );
        let s = client(&t);
        let v = s.search("a b").await.unwrap();
        assert_eq!(
            v.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["1", "3"]
        );
        s.search("again").await.unwrap();
        let h = t.history();
        assert_eq!(h.iter().filter(|r| r.contains(HOME)).count(), 1, "{h:?}");
        let api: Vec<_> = h.iter().filter(|r| r.contains(API)).collect();
        assert!(api[0].contains("q=a%20b") && api[0].contains(&format!("client_id={ID}")));
        // The client_id only goes to api-v2.
        assert!(h.iter().filter(|r| r.contains(ID)).all(|r| r.contains(API)));
    }

    #[tokio::test]
    async fn rejected_client_id_is_read_again() {
        let t = fake();
        t.sequence(
            &format!("{API}/resolve"),
            vec![
                (401, None, String::new()),
                (200, None, track_json(5, "ALLOW", &aac()).to_string()),
            ],
        );
        // SoundCloud rotated the id: the second read finds a new one.
        let rotated = "ROTATEDROTATEDROTATEDROTATED0123";
        t.sequence(
            &format!("{SCRIPTS}1-b.js"),
            vec![
                (200, None, format!("x={{client_id:\"{ID}\"}}")),
                (200, None, format!("x={{client_id:\"{rotated}\"}}")),
            ],
        );
        let s = client(&t);
        let Loaded::Track(p) = s
            .load("https://soundcloud.com/artist/song-5")
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(p.title, "Song 5");
        assert_eq!(scrapes(&t), 2);
        let resolves: Vec<_> = t
            .history()
            .into_iter()
            .filter(|r| r.contains("/resolve"))
            .collect();
        assert!(resolves[0].contains(ID) && resolves[1].contains(rotated));
    }

    #[tokio::test]
    async fn set_stubs_are_fetched_in_order() {
        let t = fake();
        // 120 entries: the first full, the rest stubs; the /tracks response is out of order.
        let mut entries = vec![track_json(1000, "ALLOW", &aac())];
        entries
            .extend((1001..1120).map(|id| json!({"id": id, "kind": "track", "policy": "ALLOW"})));
        t.add(
            &format!("{API}/resolve"),
            200,
            &json!({"kind": "playlist", "title": "Set", "permalink_url": "https://soundcloud.com/a/sets/s",
                    "user": {"username": "A"}, "track_count": 120, "tracks": entries})
            .to_string(),
        );
        let reply = |ids: std::ops::Range<u64>| {
            let mut v: Vec<Value> = ids
                .map(|id| track_json(id, if id == 1005 { "SNIP" } else { "ALLOW" }, &aac()))
                .collect();
            v.reverse();
            Value::from(v).to_string()
        };
        t.sequence(
            &format!("{API}/tracks"),
            vec![
                (200, None, reply(1001..1051)),
                (200, None, reply(1051..1101)),
                (200, None, reply(1101..1120)),
            ],
        );
        let s = client(&t);
        let Loaded::Playlist(l) = s.load("https://soundcloud.com/a/sets/s").await.unwrap() else {
            panic!()
        };
        assert_eq!(l.total, 120);
        assert_eq!(l.tracks.len(), 119, "the Go+ track is left out");
        let ids: Vec<u64> = l.tracks.iter().map(|t| t.id.parse().unwrap()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert!(!ids.contains(&1005));
        let requests: Vec<_> = t
            .history()
            .into_iter()
            .filter(|r| r.contains("/tracks?ids="))
            .collect();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains("ids=1001%2C1002"));
    }

    #[tokio::test]
    async fn stream_url_and_unplayable() {
        let t = fake();
        t.add(
            &format!("{API}/resolve"),
            200,
            &track_json(9, "ALLOW", &aac()).to_string(),
        );
        t.add(
            &format!("{API}/media/soundcloud:tracks:9/"),
            200,
            r#"{"url":"https://playback.media-streaming.soundcloud.cloud/x/aac_160k/y/playlist.m3u8?expires=1&Signature=z"}"#,
        );
        let s = client(&t);
        let st = s
            .stream("https://soundcloud.com/artist/song-9")
            .await
            .unwrap();
        assert_eq!(st.preset, "aac_160k");
        assert!(st.url.ends_with("Signature=z"));
        assert_eq!(st.to_string(), "SoundCloud HLS aac_160k");
        let h = t.history();
        let media = h.iter().find(|r| r.contains("/media/")).unwrap();
        assert!(media.contains("track_authorization=AUTH&client_id="));

        t.add(
            &format!("{API}/resolve"),
            200,
            &track_json(9, "SNIP", &[("mp3_1_0", "audio/mpeg")]).to_string(),
        );
        let e = s
            .stream("https://soundcloud.com/artist/song-9")
            .await
            .unwrap_err();
        assert!(matches!(e, Unplayable(_)), "{e:?}");
        let e = s
            .load("https://soundcloud.com/artist/song-9")
            .await
            .unwrap_err();
        assert!(matches!(e, Unplayable(_)), "{e:?}");
    }

    #[tokio::test]
    async fn short_links_and_other_kinds() {
        let t = fake();
        t.redirect(
            "https://on.soundcloud.com/ok",
            302,
            "https://soundcloud.com/artist/song-4?si=1",
        );
        t.redirect(
            "https://on.soundcloud.com/bad",
            302,
            "https://evil.example/x",
        );
        t.add(
            &format!("{API}/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fartist%2Fsong-4&"),
            200,
            &track_json(4, "ALLOW", &aac()).to_string(),
        );
        t.add(
            &format!("{API}/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fartist&"),
            200,
            r#"{"kind":"user","id":1}"#,
        );
        let s = client(&t);
        assert!(matches!(
            s.load("https://on.soundcloud.com/ok").await,
            Ok(Loaded::Track(_))
        ));
        assert!(s.load("https://on.soundcloud.com/bad").await.is_err());
        assert!(
            !t.history()
                .iter()
                .any(|r| r.contains("evil") && r.contains(ID))
        );
        // A kind we do not load (e.g. a station) says so.
        t.add(
            &format!("{API}/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fdiscover&"),
            200,
            r#"{"kind":"system-playlist","id":1}"#,
        );
        let e = s.load("https://soundcloud.com/discover").await.unwrap_err();
        assert!(e.to_string().contains("system-playlist links"), "{e}");
        assert_eq!(
            s.load("https://soundcloud.com/nobody/x").await,
            Err(NotFound)
        );
    }

    #[test]
    fn user_pages() {
        assert_eq!(
            user_page("https://soundcloud.com/forss/likes"),
            Some(("https://soundcloud.com/forss".into(), UserPage::Likes))
        );
        assert_eq!(
            user_page("https://soundcloud.com/forss/popular-tracks").map(|x| x.1),
            Some(UserPage::Popular)
        );
        assert_eq!(user_page("https://soundcloud.com/forss/flickermood"), None);
        assert_eq!(
            user_page("https://soundcloud.com/forss/sets/soulhack"),
            None
        );
        assert_eq!(user_page("https://soundcloud.com/forss"), None);
        assert_eq!(
            without_client_id(&format!(
                "{API}/users/1/likes?offset=x&client_id=abc&limit=200"
            )),
            format!("{API}/users/1/likes?offset=x&limit=200")
        );
    }

    #[tokio::test]
    async fn profile_likes_and_paging() {
        let t = fake();
        let user = json!({"kind": "user", "id": 77, "username": "Artist", "avatar_url": "https://i1.sndcdn.com/avatars-1-large.jpg"});
        t.add(
            &format!("{API}/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fartist&"),
            200,
            &user.to_string(),
        );
        // Profile: two pages of tracks (the second via next_href), one of them a Go+ preview.
        t.add(
            &format!("{API}/users/77/tracks?limit=200"),
            200,
            &json!({"collection": [track_json(1, "ALLOW", &aac()), track_json(2, "SNIP", &[("mp3_1_0", "audio/mpeg")])],
                    "next_href": format!("{API}/users/77/tracks?offset=2&limit=200&client_id=old")}).to_string(),
        );
        t.add(
            &format!("{API}/users/77/tracks?offset=2"),
            200,
            &json!({"collection": [track_json(3, "ALLOW", &aac())], "next_href": null}).to_string(),
        );
        // Likes: a liked set is left out, liked tracks are unwrapped.
        t.add(
            &format!("{API}/users/77/likes"),
            200,
            &json!({"collection": [
                {"kind": "like", "playlist": {"kind": "playlist", "id": 9}},
                {"kind": "like", "track": track_json(4, "ALLOW", &aac())},
            ]})
            .to_string(),
        );
        let s = client(&t);
        let Loaded::Playlist(l) = s.load("https://soundcloud.com/artist").await.unwrap() else {
            panic!()
        };
        assert_eq!(l.name, "Artist");
        assert_eq!(
            l.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["1", "3"]
        );
        let Loaded::Playlist(l) = s.load("https://soundcloud.com/artist/likes").await.unwrap()
        else {
            panic!()
        };
        assert_eq!(l.name, "Likes of Artist");
        assert_eq!(l.tracks.len(), 1);
        assert_eq!(l.tracks[0].id, "4");
        let paged = t
            .history()
            .into_iter()
            .find(|r| r.contains("offset=2"))
            .unwrap();
        assert!(!paged.contains("client_id=old") && paged.contains(&format!("client_id={ID}")));
    }

    #[tokio::test]
    async fn fixed_client_id_is_not_scraped() {
        let t = Arc::new(FakeTransport::new());
        t.add(&format!("{API}/search/tracks"), 403, "");
        let s = SoundCloud::new(t.clone(), Some(ID));
        let e = s.search("x").await.unwrap_err();
        assert!(e.to_string().contains("soundcloud_client_id"), "{e}");
        assert!(!e.to_string().contains(ID));
        assert!(!t.history().iter().any(|r| r.contains(HOME)));
    }
}
