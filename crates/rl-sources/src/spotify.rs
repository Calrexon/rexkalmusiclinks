//! Spotify Web API client (client credentials flow, or a custom token endpoint).
//!
//! - Token: `POST https://accounts.spotify.com/api/token` (`grant_type=client_credentials`,
//!   `Authorization: Basic base64(id:secret)`), or `GET <token_url>` when a custom endpoint is
//!   set (`accessToken` + `accessTokenExpirationTimestampMs`, like the web player's anonymous
//!   token; `access_token` + `expires_in` also works); kept in memory until it expires (with a
//!   60 s margin).
//! - 401: the token is refreshed once and the request retried. 429: waited if `Retry-After` is at
//!   most [`MAX_RETRY_AFTER_SECS`] s, an error if longer. Transient errors (connection error,
//!   [`REQUEST_TIMEOUT`] exceeded, 500/502/503/504) are retried after a short delay; the total of
//!   one call does not exceed [`TOTAL_TIMEOUT`] (the bot waits 10 s for `loadtracks`).
//! - Optional result cache ([`Spotify::with_cache`]): the bot loads the same link first in
//!   autocomplete, right after in `/play`; the second does not go to Spotify. 404:
//!   [`SpotifyError::NotFound`]; for playlists [`SpotifyError::Editorial`] (Spotify returns 404
//!   for its own playlists) or [`SpotifyError::Hidden`] (also 404 for a private or deleted one;
//!   told apart by the public page at `open.spotify.com`, which only Spotify's own lists have).
//! - On paged endpoints `next` is followed only if it is `api.spotify.com` (so the token does not
//!   go to another address); at most [`MAX_TRACKS`] tracks.
//!
//! The secret key and token are never written to the log, an error message or `Debug`.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha1::Sha1;
use tracing::{debug, warn};

use crate::cache::TtlCache;
use crate::encoding::{base64, percent_encode};
use crate::parse::{self, PlaylistKind, SpotifyPlaylist, SpotifyTrack};
use crate::transport::Transport;

pub const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
pub const API: &str = "https://api.spotify.com/v1";
/// Anonymous web-player auth (no account, no Premium).
const WEB_TOKEN_URL: &str = "https://open.spotify.com/api/token";
const SERVER_TIME_URL: &str = "https://open.spotify.com/api/server-time";
const PATHFINDER_URL: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const SEARCH_HASH: &str = "db61238974d27839a136c9dc02bfdbe3fab7635f21cf85976ebff9a1ee281345";
const TOTP_VER: &str = "61";
const TOTP_SECRET: &str = ",7/*F(\"rLJ2oxaKL^f+E1xvP@N";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
/// At most this many tracks are read from an album / playlist.
pub const MAX_TRACKS: usize = 1000;
/// `spsearch:` results (Spotify's upper limit in development mode is also 10).
pub const SEARCH_LIMIT: u32 = 10;
/// On 429, at most this long is waited; a longer `Retry-After` is an error.
pub const MAX_RETRY_AFTER_SECS: u64 = 5;
const MAX_ATTEMPTS: usize = 4;
/// Upper limit of a single Spotify request (connection + body).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
/// Upper limit of one API call including retries.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(9);
/// Wait before retrying on a transient error.
const RETRY_DELAY: Duration = Duration::from_millis(300);
/// At most this many results in the cache (when full, expired ones are dropped, and if still
/// full, all).
const CACHE_LIMIT: usize = 512;
/// Most pages in one request (MAX_TRACKS / 50 + margin).
const MAX_PAGES: usize = 25;

/// Error for Spotify's own playlists. The bot looks for
/// `/generated playlists|anonymous token/i` in `exception.message` (`docs/lavalink-trafik.md`
/// §2.1).
pub const EDITORIAL_MESSAGE: &str = "This Spotify playlist could not be opened: Spotify's own \
     (editorial/algorithmic) playlists, i.e. Spotify generated playlists, cannot be read from \
     the Spotify Web API (or the playlist does not exist).";

/// Error for a playlist that is private or was deleted. No "generated playlists" in it, so the bot
/// does not take it for Spotify's own list.
pub const HIDDEN_MESSAGE: &str = "This Spotify playlist is private or does not exist: only public \
     playlists can be opened. Make it public on Spotify, or check the link.";

/// Spotify's own lists (editorial, "This Is", mixes) have ids starting with this.
const SPOTIFY_OWN_PREFIX: &str = "37i9dQZ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpotifyError {
    NotFound,
    /// Spotify's own (editorial / algorithmic) playlist.
    Editorial,
    /// A private or deleted playlist.
    Hidden,
    Other(String),
}

impl fmt::Display for SpotifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpotifyError::NotFound => f.write_str("not found on Spotify"),
            SpotifyError::Editorial => f.write_str(EDITORIAL_MESSAGE),
            SpotifyError::Hidden => f.write_str(HIDDEN_MESSAGE),
            SpotifyError::Other(m) => f.write_str(m),
        }
    }
}

use SpotifyError::{Editorial, Hidden, NotFound, Other};

struct Token {
    value: String,
    expires: Instant,
}

/// Where the access token comes from.
enum Credentials {
    /// `Basic base64(id:secret)`: the secret key only here, in encoded form.
    Client(String),
    /// A service that hands out anonymous tokens (LavaSrc's `customTokenEndpoint`).
    Endpoint(String),
    /// No account at all: links use the public embed pages (`open.spotify.com/embed/...`),
    /// search uses the anonymous web player's token.
    Web,
}

/// Anonymous web search failed; links still work from the embed pages.
pub const NO_SEARCH_MESSAGE: &str = "anonymous Spotify web search is unavailable; if it keeps \
     failing, set spotify_token_url in rezaletlink.toml ";

/// Public embed pages (metadata without an account).
pub const EMBED: &str = "https://open.spotify.com/embed";

/// Spotify Web API client.
pub struct Spotify {
    transport: Arc<dyn Transport>,
    credentials: Credentials,
    /// Optional token service used when the main token source fails (LavaSrc's `customTokenEndpoint`).
    fallback_token_url: Option<String>,
    market: String,
    token: tokio::sync::Mutex<Option<Token>>,
    /// Lifetime of successful results; `None`: cache off.
    cache: TtlCache<Cached>,
}

/// Result in the cache.
#[derive(Clone)]
enum Cached {
    Track(SpotifyTrack),
    Tracks(Vec<SpotifyTrack>),
    Playlist(SpotifyPlaylist),
}

impl fmt::Debug for Spotify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spotify")
            .field("market", &self.market)
            .finish_non_exhaustive()
    }
}

impl Spotify {
    /// `market`: ISO 3166-1 country code (`market`; LavaSrc `countryCode`).
    pub fn new(transport: Arc<dyn Transport>, client_id: &str, secret: &str, market: &str) -> Self {
        let auth = format!(
            "Basic {}",
            base64(format!("{client_id}:{secret}").as_bytes())
        );
        Self::with_credentials(transport, Credentials::Client(auth), market)
    }

    /// No account and no token: links come from embed pages, search from the anonymous web player.
    pub fn new_web(transport: Arc<dyn Transport>, market: &str) -> Self {
        Self::with_credentials(transport, Credentials::Web, market)
    }

    /// No client id/secret: the token is fetched from `token_url` (no Premium account needed).
    pub fn new_with_token_url(
        transport: Arc<dyn Transport>,
        token_url: &str,
        market: &str,
    ) -> Self {
        Self::with_credentials(
            transport,
            Credentials::Endpoint(token_url.trim().to_owned()),
            market,
        )
    }

    fn with_credentials(
        transport: Arc<dyn Transport>,
        credentials: Credentials,
        market: &str,
    ) -> Self {
        let market = market.trim().to_ascii_uppercase();
        Spotify {
            transport,
            credentials,
            fallback_token_url: None,
            market: if market.len() == 2 {
                market
            } else {
                "US".into()
            },
            token: tokio::sync::Mutex::new(None),
            cache: TtlCache::new(CACHE_LIMIT),
        }
    }

    /// Keeps successful results for `ttl` (errors are not kept).
    pub fn with_cache(mut self, ttl: Duration) -> Self {
        self.cache.set_ttl(ttl);
        self
    }

    /// Uses `token_url` as a fallback when the main token source fails (like WhimsLink's
    /// external token service / LavaSrc's `customTokenEndpoint`).
    pub fn with_token_fallback(mut self, token_url: &str) -> Self {
        let url = token_url.trim();
        if !url.is_empty() {
            self.fallback_token_url = Some(url.to_owned());
        }
        self
    }

    pub fn market(&self) -> &str {
        &self.market
    }

    /// The valid token (a new one if there is none or `force`). The lock is held during the
    /// fetch: concurrent requests make a single token request.
    async fn token(&self, force: bool) -> Result<String, SpotifyError> {
        let mut t = self.token.lock().await;
        if !force
            && let Some(t) = t.as_ref()
            && t.expires > Instant::now()
        {
            return Ok(t.value.clone());
        }
        let (value, duration) = match self.primary_token().await {
            Ok(v) => v,
            Err(primary) => match self.fallback_token_url.as_deref() {
                None => {
                    *t = None;
                    return Err(primary);
                }
                Some(url) => match self.endpoint_token(url).await {
                    Ok(v) => {
                        debug!("Spotify token received from fallback token service");
                        v
                    }
                    Err(fallback) => {
                        *t = None;
                        return Err(Other(format!(
                            "{primary}; fallback token service failed: {fallback}"
                        )));
                    }
                },
            },
        };
        // 60 s margin; for very short-lived ones still use at least 10 s.
        let ttl = Duration::from_secs(duration.saturating_sub(60).max(10));
        *t = Some(Token {
            value: value.clone(),
            expires: Instant::now() + ttl,
        });
        debug!(ttl_secs = ttl.as_secs(), "Spotify token received");
        Ok(value)
    }

    /// Token from client credentials, `spotify_token_url`, or the anonymous web player.
    async fn primary_token(&self) -> Result<(String, u64), SpotifyError> {
        // Anonymous web-player token: TOTP from Spotify's server time, no account needed.
        let web_url = match &self.credentials {
            Credentials::Web => {
                let totp = web_totp(self.server_time_ms().await);
                Some(format!(
                    "{WEB_TOKEN_URL}?reason=init&productType=web-player&totp={totp}&totpServer={totp}&totpVer={TOTP_VER}"
                ))
            }
            _ => None,
        };
        let (headers, body, url, post) = match &self.credentials {
            Credentials::Client(auth) => (
                vec![
                    ("authorization", auth.as_str()),
                    ("content-type", "application/x-www-form-urlencoded"),
                    ("accept", "application/json"),
                ],
                Some(b"grant_type=client_credentials".to_vec()),
                TOKEN_URL,
                true,
            ),
            Credentials::Endpoint(url) => (
                vec![
                    ("accept", "application/json"),
                    ("user-agent", "RezaletLink"),
                ],
                None,
                url.as_str(),
                false,
            ),
            Credentials::Web => (
                vec![
                    ("user-agent", WEB_UA),
                    ("origin", "https://open.spotify.com"),
                    ("referer", "https://open.spotify.com/"),
                    ("accept", "application/json"),
                ],
                None,
                web_url.as_deref().unwrap_or(""),
                false,
            ),
        };
        let request = self.transport.request(post, url, &headers, body);
        let c = tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| Other("Spotify token request timed out".into()))?
            .map_err(|e| Other(format!("Spotify token request failed: {e}")))?;
        if c.status != 200 {
            // The body is not written (the client id may be echoed); the status code is enough.
            return Err(match &self.credentials {
                Credentials::Client(_) => Other(format!(
                    "could not get Spotify token (HTTP {}); are spotify_client_id / \
                     spotify_client_secret correct?",
                    c.status
                )),
                Credentials::Endpoint(_) => Other(format!(
                    "could not get a Spotify token from spotify_token_url (HTTP {})",
                    c.status
                )),
                Credentials::Web => Other(format!(
                    "could not get an anonymous Spotify web token (HTTP {})",
                    c.status
                )),
            });
        }
        let v: Value = serde_json::from_slice(&c.body)
            .map_err(|_| Other("Spotify token response is not JSON".into()))?;
        parse::parse_token(&v).map_err(Other)
    }

    /// Token from an external service (`spotify_token_url` / WhimsLink gettoken).
    async fn endpoint_token(&self, url: &str) -> Result<(String, u64), SpotifyError> {
        let headers = [
            ("accept", "application/json"),
            ("user-agent", "RezaletLink"),
        ];
        let request = self.transport.request(false, url, &headers, None);
        let c = tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| Other("Spotify token request timed out".into()))?
            .map_err(|e| Other(format!("Spotify token request failed: {e}")))?;
        if c.status != 200 {
            return Err(Other(format!(
                "could not get a Spotify token from spotify_token_url (HTTP {})",
                c.status
            )));
        }
        let v: Value = serde_json::from_slice(&c.body)
            .map_err(|_| Other("Spotify token response is not JSON".into()))?;
        parse::parse_token(&v).map_err(Other)
    }

    /// Spotify's server time in milliseconds; local clock if the endpoint is unreachable.
    async fn server_time_ms(&self) -> u64 {
        let headers = [("user-agent", WEB_UA), ("accept", "application/json")];
        let request = self
            .transport
            .request(false, SERVER_TIME_URL, &headers, None);
        let Ok(Ok(c)) = tokio::time::timeout(REQUEST_TIMEOUT, request).await else {
            return now_ms();
        };
        if c.status != 200 {
            return now_ms();
        }
        serde_json::from_slice::<Value>(&c.body)
            .ok()
            .and_then(|v| v["serverTime"].as_f64())
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(|s| (s * 1000.0) as u64)
            .unwrap_or_else(now_ms)
    }

    /// The `__NEXT_DATA__` JSON of `open.spotify.com/embed/<kind>/<id>` (no account needed).
    async fn embed_page(&self, kind: &str, id: &str) -> Result<Value, SpotifyError> {
        let url = format!("{EMBED}/{kind}/{}", percent_encode(id));
        // The pages are the web player's: ask like a browser.
        let headers = [
            (
                "user-agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            ),
            ("accept", "text/html,application/xhtml+xml"),
            ("accept-language", "en"),
        ];
        let c = tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.transport.request(false, &url, &headers, None),
        )
        .await
        .map_err(|_| Other("Spotify embed page did not respond in time".into()))?
        .map_err(|e| Other(format!("Spotify embed page request failed: {e}")))?;
        match c.status {
            200..=299 => {}
            404 => return Err(NotFound),
            s => return Err(Other(format!("Spotify embed page HTTP {s}"))),
        }
        let html = String::from_utf8_lossy(&c.body);
        parse::embed_json(&html)
            .ok_or_else(|| Other("could not read the Spotify embed page".into()))
    }

    /// JSON from the API. If `path` starts with `/` it is appended to the API root; a full url
    /// may only be `api.spotify.com`.
    async fn get(&self, path: &str) -> Result<Value, SpotifyError> {
        let url = if path.starts_with('/') {
            format!("{API}{path}")
        } else if path.starts_with("https://api.spotify.com/") {
            path.to_owned()
        } else {
            return Err(Other("unexpected Spotify url".into()));
        };
        let start = Instant::now();
        let mut refreshed = false;
        let mut last_error = String::new();
        for attempt in 1..=MAX_ATTEMPTS {
            // Time left for this attempt; if less than a second, a new attempt is pointless.
            let timeout = TOTAL_TIMEOUT
                .saturating_sub(start.elapsed())
                .min(REQUEST_TIMEOUT);
            if attempt > 1 && timeout < Duration::from_secs(1) {
                break;
            }
            let token = self.token(false).await?;
            let auth = format!("Bearer {token}");
            let headers = [
                ("authorization", auth.as_str()),
                ("accept", "application/json"),
            ];
            let c = match tokio::time::timeout(
                timeout,
                self.transport.request(false, &url, &headers, None),
            )
            .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    last_error = format!("Spotify request failed: {e}");
                    warn!(attempt, "{last_error}");
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
                Err(_) => {
                    last_error = format!(
                        "Spotify did not respond within {:.1} s",
                        timeout.as_secs_f32()
                    );
                    warn!(attempt, "{last_error}");
                    continue;
                }
            };
            match c.status {
                200..=299 => {
                    return serde_json::from_slice(&c.body)
                        .map_err(|e| Other(format!("Spotify response is not JSON: {e}")));
                }
                401 if !refreshed => {
                    debug!("Spotify 401: refreshing token");
                    refreshed = true;
                    self.token(true).await?;
                }
                429 => {
                    let secs = c.retry_after_secs.unwrap_or(1);
                    if secs > MAX_RETRY_AFTER_SECS || attempt == MAX_ATTEMPTS {
                        return Err(Other(format!(
                            "Spotify rate limit hit (Retry-After {secs} s)"
                        )));
                    }
                    warn!(secs, "Spotify rate limit, waiting");
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
                404 => return Err(NotFound),
                s => {
                    let message = serde_json::from_slice::<Value>(&c.body)
                        .ok()
                        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                        .unwrap_or_default();
                    last_error = format!("Spotify API HTTP {s} {message}").trim().to_owned();
                    if matches!(s, 500 | 502 | 503 | 504) {
                        warn!(attempt, "{last_error}; retrying");
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    return Err(Other(last_error));
                }
            }
        }
        if last_error.is_empty() {
            last_error = "Spotify request failed (attempt limit)".into();
        }
        Err(Other(last_error))
    }

    /// `spsearch:`: track search (at most [`SEARCH_LIMIT`]).
    pub async fn search(&self, query: &str) -> Result<Vec<SpotifyTrack>, SpotifyError> {
        let key = format!("q:{query}");
        if let Some(Cached::Tracks(v)) = self.cache.get(&key) {
            return Ok(v);
        }
        let v = self.search_api(query).await?;
        self.cache.put(key, Cached::Tracks(v.clone()));
        Ok(v)
    }

    async fn search_api(&self, query: &str) -> Result<Vec<SpotifyTrack>, SpotifyError> {
        if matches!(self.credentials, Credentials::Web) {
            return self.web_search(query).await;
        }
        let v = self
            .get(&format!(
                "/search?q={}&type=track&limit={SEARCH_LIMIT}&market={}",
                percent_encode(query),
                self.market
            ))
            .await?;
        Ok(parse::parse_search(&v))
    }

    /// Search through the Spotify web player's Pathfinder GraphQL API with an anonymous token.
    async fn web_search(&self, query: &str) -> Result<Vec<SpotifyTrack>, SpotifyError> {
        let body = serde_json::json!({
            "variables": {
                "searchTerm": query,
                "offset": 0,
                "limit": SEARCH_LIMIT,
                "numberOfTopResults": 5,
                "includeAudiobooks": false,
                "includeArtistHasConcertsField": false,
                "includePreReleases": false
            },
            "operationName": "searchDesktop",
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": SEARCH_HASH } }
        })
        .to_string()
        .into_bytes();
        let mut force = false;
        for attempt in 1..=2 {
            let token = self.token(force).await?;
            let auth = format!("Bearer {token}");
            let headers = [
                ("authorization", auth.as_str()),
                ("content-type", "application/json; charset=utf-8"),
                ("accept", "application/json"),
                ("user-agent", WEB_UA),
                ("referer", "https://open.spotify.com/"),
                ("app-platform", "WebPlayer"),
                ("spotify-app-version", "1.2.87.221.ge160d899"),
            ];
            let request =
                self.transport
                    .request(true, PATHFINDER_URL, &headers, Some(body.clone()));
            let c = tokio::time::timeout(REQUEST_TIMEOUT, request)
                .await
                .map_err(|_| Other("Spotify web search timed out".into()))?
                .map_err(|e| Other(format!("Spotify web search failed: {e}")))?;
            match c.status {
                200..=299 => {
                    let v: Value = serde_json::from_slice(&c.body)
                        .map_err(|e| Other(format!("Spotify web search is not JSON: {e}")))?;
                    if v.get("errors").is_some() {
                        return Err(Other(NO_SEARCH_MESSAGE.into()));
                    }
                    return Ok(parse::parse_web_search(&v));
                }
                401 if attempt == 1 => force = true,
                s => {
                    return Err(Other(format!("Spotify web search HTTP {s}")));
                }
            }
        }
        Err(Other(NO_SEARCH_MESSAGE.into()))
    }

    pub async fn track(&self, id: &str) -> Result<SpotifyTrack, SpotifyError> {
        let key = format!("t:{id}");
        if let Some(Cached::Track(p)) = self.cache.get(&key) {
            return Ok(p);
        }
        let p = if matches!(self.credentials, Credentials::Web) {
            parse::parse_embed_track(&self.embed_page("track", id).await?).ok_or(NotFound)?
        } else {
            let v = self.get(&format!("/tracks/{id}")).await?;
            parse::parse_track(&v, None).ok_or(NotFound)?
        };
        self.cache.put(key, Cached::Track(p.clone()));
        Ok(p)
    }

    /// Cached playlist-kind call. A result without tracks (Spotify did not give them at that
    /// moment) is not kept.
    async fn cached_playlist<F>(&self, key: String, f: F) -> Result<SpotifyPlaylist, SpotifyError>
    where
        F: Future<Output = Result<SpotifyPlaylist, SpotifyError>>,
    {
        if let Some(Cached::Playlist(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let l = f.await?;
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::Playlist(l.clone()));
        }
        Ok(l)
    }

    /// Album (with its pages). Simplified album tracks have no ISRC, so it is completed from the
    /// several-tracks endpoint (like LavaSrc); if that endpoint fails, it continues without ISRC.
    pub async fn album(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        self.cached_playlist(format!("a:{id}"), self.album_api(id))
            .await
    }

    async fn album_api(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        if matches!(self.credentials, Credentials::Web) {
            let v = self.embed_page("album", id).await?;
            return parse::parse_embed_list(&v, PlaylistKind::Album, id).ok_or(NotFound);
        }
        let v = self.get(&format!("/albums/{id}")).await?;
        let (mut playlist, mut tracks, next) = parse::parse_album(&v).ok_or(NotFound)?;
        self.follow_pages(&mut tracks, next, playlist.artwork_url.as_deref())
            .await;
        self.fill_isrc(&mut tracks).await;
        playlist.tracks = tracks;
        Ok(playlist)
    }

    /// User playlist (with its pages). Spotify returns 404 for its own playlists →
    /// [`SpotifyError::Editorial`] (also one owned by `spotify` that gives no tracks), and for a
    /// private or deleted one → [`SpotifyError::Hidden`] ([`Spotify::why_missing`]).
    pub async fn playlist(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        self.cached_playlist(format!("p:{id}"), self.playlist_api(id))
            .await
    }

    async fn playlist_api(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        if matches!(self.credentials, Credentials::Web) {
            // Works for Spotify's own (editorial) playlists too.
            let v = self.embed_page("playlist", id).await?;
            return parse::parse_embed_list(&v, PlaylistKind::Playlist, id).ok_or(NotFound);
        }
        let v = match self.get(&format!("/playlists/{id}")).await {
            Err(NotFound) => return Err(self.why_missing(id).await),
            s => s?,
        };
        let (mut playlist, mut tracks, next) = parse::parse_playlist(&v).ok_or(NotFound)?;
        self.follow_pages(&mut tracks, next, None).await;
        if tracks.is_empty() && playlist.owner.as_deref() == Some("spotify") {
            return Err(Editorial);
        }
        playlist.tracks = tracks;
        Ok(playlist)
    }

    /// Why the API has no playlist `id`: Spotify's own lists have a public page, a private or
    /// deleted one does not (404 there too). If the page cannot be read, Spotify's own list (the
    /// answer before this check).
    async fn why_missing(&self, id: &str) -> SpotifyError {
        if id.starts_with(SPOTIFY_OWN_PREFIX) {
            return Editorial;
        }
        let url = format!("https://open.spotify.com/playlist/{}", percent_encode(id));
        let headers = [("user-agent", "Mozilla/5.0")];
        match tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.transport.request(false, &url, &headers, None),
        )
        .await
        {
            Ok(Ok(r)) if r.status == 404 => Hidden,
            Ok(Ok(r)) => {
                debug!(status = r.status, "Spotify playlist page answered");
                Editorial
            }
            Ok(Err(e)) => {
                debug!("Spotify playlist page: {e}");
                Editorial
            }
            Err(_) => Editorial,
        }
    }

    /// The artist's top tracks (LavaSrc: `<name>'s Top Tracks`). If that endpoint is closed, with
    /// an `artist:"<name>"` search.
    pub async fn artist(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        self.cached_playlist(format!("s:{id}"), self.artist_api(id))
            .await
    }

    async fn artist_api(&self, id: &str) -> Result<SpotifyPlaylist, SpotifyError> {
        if matches!(self.credentials, Credentials::Web) {
            // The artist's embed page has the same top tracks.
            let v = self.embed_page("artist", id).await?;
            return parse::parse_embed_list(&v, PlaylistKind::Artist, id).ok_or(NotFound);
        }
        let v = self.get(&format!("/artists/{id}")).await?;
        let (name, artwork_url, url) = parse::parse_artist(&v).ok_or(NotFound)?;
        let tracks = match self
            .get(&format!("/artists/{id}/top-tracks?market={}", self.market))
            .await
        {
            Ok(v) => parse::parse_track_array(&v),
            Err(e) => {
                debug!("could not get Spotify top tracks ({e}); using search");
                self.search(&format!("artist:\"{name}\"")).await?
            }
        };
        Ok(SpotifyPlaylist {
            kind: PlaylistKind::Artist,
            name: format!("{name}'s Top Tracks"),
            url,
            artwork_url,
            author: Some(name),
            total: tracks.len() as u64,
            tracks,
            owner: None,
        })
    }

    /// Follows the `next` pages. On an intermediate page error, what is at hand is kept (a
    /// warning is logged).
    async fn follow_pages(
        &self,
        tracks: &mut Vec<SpotifyTrack>,
        mut next: Option<String>,
        artwork_url: Option<&str>,
    ) {
        let mut page = 0;
        while let Some(url) = next.take() {
            if tracks.len() >= MAX_TRACKS || page >= MAX_PAGES {
                break;
            }
            if !url.starts_with("https://api.spotify.com/") {
                warn!("Spotify 'next' goes to another address, not followed");
                break;
            }
            match self.get(&url).await {
                Ok(v) => {
                    let (p, s) = parse::parse_page(&v, artwork_url);
                    tracks.extend(p);
                    next = s;
                    page += 1;
                }
                Err(e) => {
                    warn!(have = tracks.len(), "could not get Spotify page: {e}");
                    break;
                }
            }
        }
        tracks.truncate(MAX_TRACKS);
    }

    /// `GET /v1/tracks?ids=` for those without ISRC (50 at a time). The response array is
    /// aligned with the request order (not found = `null`).
    async fn fill_isrc(&self, tracks: &mut [SpotifyTrack]) {
        let missing: Vec<usize> = (0..tracks.len())
            .filter(|&i| tracks[i].isrc.is_none())
            .collect();
        for group in missing.chunks(50) {
            let ids = group
                .iter()
                .map(|&i| tracks[i].id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            match self.get(&format!("/tracks?ids={ids}")).await {
                Ok(v) => {
                    let array = v["tracks"].as_array().cloned().unwrap_or_default();
                    for (&i, full) in group.iter().zip(array.iter()) {
                        if let Some(t) = parse::parse_track(full, None) {
                            tracks[i].isrc = t.isrc;
                            if tracks[i].artwork_url.is_none() {
                                tracks[i].artwork_url = t.artwork_url;
                            }
                        }
                    }
                }
                Err(e) => {
                    debug!(
                        "could not get Spotify several-tracks info, continuing without ISRC: {e}"
                    );
                    return;
                }
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// RFC 6238 TOTP (6 digits, HMAC-SHA1, 30 s step) for Spotify's anonymous web player.
fn web_totp(timestamp_ms: u64) -> String {
    // XOR each byte, then join the decimal byte values (the web player's bootstrap secret).
    let key: String = TOTP_SECRET
        .bytes()
        .enumerate()
        .map(|(i, b)| (b ^ ((i % 33) + 9) as u8).to_string())
        .collect();
    let counter = timestamp_ms / 1000 / 30;
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(&counter.to_be_bytes());
    let d = mac.finalize().into_bytes();
    let off = (d[d.len() - 1] & 0x0f) as usize;
    let n = (u32::from(d[off] & 0x7f) << 24)
        | (u32::from(d[off + 1]) << 16)
        | (u32::from(d[off + 2]) << 8)
        | u32::from(d[off + 3]);
    format!("{:06}", n % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_totp_matches_rfc6238() {
        assert_eq!(web_totp(1_700_000_000_000), "371599");
    }
}
