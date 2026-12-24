//! YouTube InnerTube client ([J]): `youtubei/v1/player` (video info + audio formats) and
//! `youtubei/v1/search`. Client identities and versions were read from the
//! `extractor/youtube/_base.py` table of yt-dlp 2026.08.19 (and earlier from youtube-source
//! 2be8e54); the code is ours.
//!
//! Encrypted urls (`signatureCipher` → `s`, and the `n` in every url) are not resolved here; the
//! `cipher` module asks yt-cipher. Which client gives unencrypted urls changes with YouTube;
//! `rl-tools yt` measures it.

use serde_json::{Value, json};

use crate::http::Http;

const PLAYER: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const SEARCH: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const MUSIC_SEARCH: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
const BROWSE: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const NEXT: &str = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";

const DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";

/// An InnerTube client identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Android,
    AndroidVr,
    Ios,
    Web,
    MWeb,
    Tv,
    TvSimply,
    WebEmbedded,
    Music,
    /// Apple Vision Pro app: yt-dlp's default (needs no JS player and no poToken).
    VisionOs,
    /// OAuth-authenticated ANDROID_VR (same wire identity, needs bearer token).
    AndroidVrOauth,
    /// OAuth-authenticated TV (same wire identity, needs bearer token).
    TvOauth,
}

impl Client {
    pub const ALL: [Client; 10] = [
        Client::VisionOs,
        Client::Android,
        Client::AndroidVr,
        Client::Ios,
        Client::Web,
        Client::MWeb,
        Client::Tv,
        Client::TvSimply,
        Client::WebEmbedded,
        Client::Music,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Client::Android => "ANDROID",
            Client::AndroidVr | Client::AndroidVrOauth => "ANDROID_VR",
            Client::Ios => "IOS",
            Client::Web => "WEB",
            Client::MWeb => "MWEB",
            Client::Tv | Client::TvOauth => "TVHTML5",
            Client::TvSimply => "TVHTML5_SIMPLY",
            Client::WebEmbedded => "WEB_EMBEDDED_PLAYER",
            Client::Music => "WEB_REMIX",
            Client::VisionOs => "VISIONOS",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.name().eq_ignore_ascii_case(name))
    }

    pub fn oauth_kind(self) -> Option<crate::auth::OAuthKind> {
        match self {
            Client::AndroidVrOauth => Some(crate::auth::OAuthKind::AndroidVr),
            Client::TvOauth => Some(crate::auth::OAuthKind::Tv),
            _ => None,
        }
    }

    /// `X-YouTube-Client-Name` number.
    fn number(self) -> u32 {
        match self {
            Client::Web => 1,
            Client::MWeb => 2,
            Client::Android => 3,
            Client::Ios => 5,
            Client::Tv | Client::TvOauth => 7,
            Client::AndroidVr | Client::AndroidVrOauth => 28,
            Client::WebEmbedded => 56,
            Client::Music => 67,
            Client::TvSimply => 75,
            Client::VisionOs => 101,
        }
    }

    pub fn version(self) -> &'static str {
        match self {
            Client::Android => "21.26.364",
            Client::AndroidVr | Client::AndroidVrOauth => "1.65.10",
            Client::Ios => "21.26.4",
            Client::Web => "2.20260708.01.00",
            Client::MWeb => "2.20260708.05.00",
            Client::Tv | Client::TvOauth => "7.20260707.07.00",
            Client::TvSimply => "1.0",
            Client::WebEmbedded => "1.20260707.01.00",
            Client::Music => "1.20260707.12.00",
            Client::VisionOs => "1.02",
        }
    }

    /// User agent (versions same as `version`; also sent when downloading from googlevideo).
    pub fn user_agent(self) -> &'static str {
        match self {
            Client::Android => "com.google.android.youtube/21.26.364 (Linux; U; Android 11) gzip",
            Client::AndroidVr | Client::AndroidVrOauth => {
                "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip"
            }
            Client::Ios => {
                "com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)"
            }
            Client::Tv | Client::TvOauth => {
                "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)"
            }
            Client::TvSimply => {
                "Mozilla/5.0 (PlayStation; PlayStation 4/12.00) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.0 Safari/605.1.15"
            }
            Client::MWeb => {
                "Mozilla/5.0 (iPad; CPU OS 16_7_10 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.6 Mobile/15E148 Safari/604.1,gzip(gfe)"
            }
            Client::VisionOs => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15"
            }
            _ => DESKTOP_USER_AGENT,
        }
    }

    /// Must this client's urls be resolved with the player script (s/n)? (Mobile app clients
    /// usually give plain urls; `n` may still come, `cipher` checks every url.)
    pub fn needs_player_script(self) -> bool {
        matches!(
            self,
            Client::Web
                | Client::MWeb
                | Client::Tv
                | Client::TvOauth
                | Client::TvSimply
                | Client::WebEmbedded
                | Client::Music
        )
    }

    fn context(self) -> Value {
        let mut c = json!({
            "clientName": self.name(),
            "clientVersion": self.version(),
            "hl": "en",
            "gl": "US",
            "userAgent": self.user_agent(),
        });
        let extra = match self {
            Client::Android => {
                json!({ "androidSdkVersion": 30, "osName": "Android", "osVersion": "11", "platform": "MOBILE" })
            }
            Client::AndroidVr | Client::AndroidVrOauth => {
                json!({ "androidSdkVersion": 32, "osName": "Android", "osVersion": "12L",
                "deviceMake": "Oculus", "deviceModel": "Quest 3", "platform": "MOBILE" })
            }
            Client::Ios => {
                json!({ "deviceMake": "Apple", "deviceModel": "iPhone16,2", "osName": "iPhone",
                "osVersion": "18.3.2.22D82", "platform": "MOBILE" })
            }
            Client::VisionOs => {
                json!({ "deviceMake": "Apple", "deviceModel": "RealityDevice17,1", "osName": "visionOS",
                "osVersion": "26.5.23O471" })
            }
            Client::Web | Client::Music => json!({ "platform": "DESKTOP" }),
            Client::MWeb => json!({ "platform": "MOBILE" }),
            Client::Tv | Client::TvOauth | Client::TvSimply => json!({ "platform": "TV" }),
            Client::WebEmbedded => json!({ "platform": "DESKTOP", "clientScreen": "EMBED" }),
        };
        if let (Some(c), Some(extra)) = (c.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                c.insert(k.clone(), v.clone());
            }
        }
        let mut b = json!({ "client": c });
        if self == Client::WebEmbedded {
            b["thirdParty"] = json!({ "embedUrl": "https://www.youtube.com/" });
        }
        b
    }

    fn headers(self) -> Vec<(&'static str, String)> {
        vec![
            ("user-agent", self.user_agent().to_owned()),
            ("x-youtube-client-name", self.number().to_string()),
            ("x-youtube-client-version", self.version().to_string()),
            ("origin", "https://www.youtube.com".into()),
        ]
    }
}

/// An audio/video format.
#[derive(Debug, Clone, PartialEq)]
pub struct Format {
    pub itag: u64,
    pub mime: String,
    pub bitrate: u64,
    pub content_length: Option<u64>,
    pub duration_ms: Option<u64>,
    /// Plain url (unencrypted; `n` may still need resolving).
    pub url: Option<String>,
    /// `signatureCipher` / `cipher`: (s, sp, url).
    pub cipher: Option<(String, String, String)>,
    /// `loudnessDb`: how much louder than YouTube's reference level the track is (dB; YouTube's
    /// own player turns positive values down).
    pub loudness_db: Option<f32>,
}

impl Format {
    pub fn is_webm_opus(&self) -> bool {
        self.mime.starts_with("audio/webm") && self.mime.contains("opus")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub live: bool,
    pub artwork_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlayerResponse {
    pub status: String,
    pub reason: Option<String>,
    pub video: Option<VideoInfo>,
    pub formats: Vec<Format>,
    /// Response forced to SABR (without urls).
    pub sabr: bool,
    /// `hlsManifestUrl`: the HLS master playlist of a live stream.
    pub hls: Option<String>,
    pub raw: Value,
}

fn parse_query(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(a, b)| (percent_decode(a), percent_decode(b)))
        .collect()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// `%XX` and `+` decoding (application/x-www-form-urlencoded).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut v = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => v.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    v.push(h << 4 | l);
                    i += 2;
                }
                _ => v.push(b'%'),
            },
            x => v.push(x),
        }
        i += 1;
    }
    String::from_utf8_lossy(&v).into_owned()
}

fn parse_format(f: &Value) -> Option<Format> {
    let cipher = f["signatureCipher"]
        .as_str()
        .or(f["cipher"].as_str())
        .map(|c| {
            let p = parse_query(c);
            let get = |k: &str| p.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone());
            (
                get("s").unwrap_or_default(),
                get("sp").unwrap_or_else(|| "signature".into()),
                get("url").unwrap_or_default(),
            )
        });
    let number = |v: &Value| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    };
    Some(Format {
        itag: f["itag"].as_u64()?,
        mime: f["mimeType"].as_str().unwrap_or_default().to_owned(),
        bitrate: f["bitrate"].as_u64().unwrap_or(0),
        content_length: number(&f["contentLength"]),
        duration_ms: number(&f["approxDurationMs"]),
        url: f["url"].as_str().map(str::to_owned),
        cipher,
        loudness_db: f["loudnessDb"].as_f64().map(|x| x as f32),
    })
}

fn parse_video(v: &Value) -> Option<VideoInfo> {
    let artwork_url = v["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|l| l.last())
        .and_then(|t| t["url"].as_str())
        .map(str::to_owned);
    Some(VideoInfo {
        id: v["videoId"].as_str()?.to_owned(),
        title: v["title"].as_str().unwrap_or_default().to_owned(),
        author: v["author"].as_str().unwrap_or_default().to_owned(),
        duration_ms: v["lengthSeconds"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            * 1000,
        live: v["isLive"].as_bool().unwrap_or(false),
        artwork_url,
    })
}

pub fn parse_player_response(raw: Value) -> PlayerResponse {
    let status = raw["playabilityStatus"]["status"]
        .as_str()
        .unwrap_or("MISSING")
        .to_owned();
    let reason = raw["playabilityStatus"]["reason"]
        .as_str()
        .map(str::to_owned);
    let sd = &raw["streamingData"];
    let mut formats = Vec::new();
    for key in ["adaptiveFormats", "formats"] {
        if let Some(l) = sd[key].as_array() {
            formats.extend(l.iter().filter_map(parse_format));
        }
    }
    let sabr = sd["serverAbrStreamingUrl"].is_string()
        && formats
            .iter()
            .all(|f| f.url.is_none() && f.cipher.is_none());
    PlayerResponse {
        status,
        reason,
        video: parse_video(&raw["videoDetails"]),
        formats,
        sabr,
        hls: sd["hlsManifestUrl"].as_str().map(str::to_owned),
        raw,
    }
}

/// The visitor id and its bookkeeping.
#[derive(Debug, Default)]
struct Session {
    id: Option<String>,
    /// Bumped when the id is forgotten ([`InnerTube::forget_visitor`]).
    generation: u64,
    /// Visitor requests finished, and the last one's error.
    attempts: u64,
    last_error: Option<String>,
}

#[derive(Clone)]
pub struct InnerTube {
    http: Http,
    /// Visitor id (`visitorData`): taken from the `responseContext` of the first response, added
    /// to later requests as `X-Goog-Visitor-Id` and `context.client.visitorData`. Requests
    /// without it get stuck on "Sign in to confirm you're not a bot" with mobile clients (M6
    /// finding).
    visitor: std::sync::Arc<std::sync::Mutex<Session>>,
    /// Held while a visitor id is being asked for: concurrent callers wait for that one request
    /// instead of each sending their own ([`InnerTube::ensure_visitor`]).
    visitor_flight: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// `false`: the visitor id is not added to requests (probe: are app clients better without
    /// it?).
    send_visitor: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Tests: requests go to this origin (`http://127.0.0.1:port`) instead of YouTube's.
    origin: Option<std::sync::Arc<str>>,
    /// OAuth tokens and cookies for signed-in YouTube requests.
    auth: std::sync::Arc<crate::auth::YtAuth>,
}

impl InnerTube {
    pub fn new(http: Http) -> Self {
        Self::with_auth(http, std::sync::Arc::new(crate::auth::YtAuth::default()))
    }

    pub fn with_auth(http: Http, auth: std::sync::Arc<crate::auth::YtAuth>) -> Self {
        InnerTube {
            http,
            visitor: Default::default(),
            visitor_flight: Default::default(),
            send_visitor: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            origin: None,
            auth,
        }
    }

    /// The same client on another HTTP client, with a visitor id of its own (a visitor id born
    /// on one address is not used from another).
    pub fn with_http(&self, http: Http) -> Self {
        InnerTube {
            http,
            visitor: Default::default(),
            visitor_flight: Default::default(),
            send_visitor: self.send_visitor.clone(),
            origin: self.origin.clone(),
            auth: self.auth.clone(),
        }
    }

    pub fn auth(&self) -> &std::sync::Arc<crate::auth::YtAuth> {
        &self.auth
    }

    /// For tests: send the requests to `origin` (`http://127.0.0.1:port`, a local fake server)
    /// instead of www.youtube.com / music.youtube.com; the paths stay the same.
    #[doc(hidden)]
    pub fn with_origin(mut self, origin: &str) -> Self {
        self.origin = Some(origin.trim_end_matches('/').into());
        self
    }

    /// `url`, on the test origin if one is set.
    fn at(&self, url: &str) -> String {
        let Some(origin) = &self.origin else {
            return url.to_owned();
        };
        let path = ["https://www.youtube.com", "https://music.youtube.com"]
            .iter()
            .find_map(|o| url.strip_prefix(o))
            .unwrap_or(url);
        format!("{origin}{path}")
    }

    pub fn http(&self) -> &Http {
        &self.http
    }

    pub fn set_send_visitor(&self, send: bool) {
        self.send_visitor
            .store(send, std::sync::atomic::Ordering::Relaxed);
    }

    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.visitor.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn visitor(&self) -> Option<String> {
        self.session().id.clone()
    }

    /// Forgets the visitor id: the next request starts a new session (YouTube flagged this one).
    /// Answers to requests sent with the old id do not bring it back.
    pub fn forget_visitor(&self) {
        let mut s = self.session();
        s.id = None;
        s.generation += 1;
    }

    /// Obtains a visitor id with a WEB request if there is none. Only one such request is out at
    /// a time: callers arriving meanwhile wait for it and share its result.
    pub async fn ensure_visitor(&self) -> Result<String, String> {
        if let Some(z) = self.visitor() {
            return Ok(z);
        }
        let attempts = self.session().attempts;
        let _flight = self.visitor_flight.lock().await;
        {
            let s = self.session();
            if let Some(z) = &s.id {
                return Ok(z.clone());
            }
            // The request this caller waited for has failed: its error, not another request.
            if s.attempts != attempts {
                return Err(s
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "no visitorData received".into()));
            }
        }
        let r = self
            .post(
                Client::Web,
                SEARCH,
                json!({ "context": Client::Web.context(), "query": "music" }),
            )
            .await
            .and_then(|_| {
                self.visitor()
                    .ok_or_else(|| "no visitorData received".to_owned())
            });
        let mut s = self.session();
        s.attempts += 1;
        s.last_error = r.as_ref().err().cloned();
        r
    }

    async fn post(&self, client: Client, url: &str, mut body: Value) -> Result<Value, String> {
        let mut h = client.headers();
        // Search answers are up to 1.4 MB of JSON; compressed they are ~10 times smaller.
        h.push(("accept-encoding", "gzip".into()));
        let (visitor, generation) = {
            let s = self.session();
            (s.id.clone(), s.generation)
        };
        if let Some(z) =
            visitor.filter(|_| self.send_visitor.load(std::sync::atomic::Ordering::Relaxed))
        {
            body["context"]["client"]["visitorData"] = json!(z);
            h.push(("x-goog-visitor-id", z));
        }
        if let Some(kind) = client.oauth_kind() {
            let token =
                self.auth.bearer(&self.http, kind).await.ok_or_else(|| {
                    format!("{}: no YouTube OAuth token configured", kind.label())
                })?;
            h.push(("authorization", format!("Bearer {token}")));
        }
        if let Some(cookie) = self.auth.cookie_header() {
            h.push(("cookie", cookie.to_string()));
        }
        let h: Vec<(&str, &str)> = h.iter().map(|(a, d)| (*a, d.as_str())).collect();
        let is_player = url == PLAYER;
        let oauth = client.oauth_kind();
        let url = self.at(url);
        let c = if is_player {
            self.http.post_player(&url, &h, &body).await?
        } else {
            self.http.post_json(&url, &h, &body).await?
        };
        if !c.status.is_success() {
            if matches!(c.status.as_u16(), 401 | 403)
                && let Some(kind) = oauth
            {
                self.auth.invalidate(kind).await;
            }
            return Err(format!(
                "{} HTTP {}: {}",
                client.name(),
                c.status,
                c.text().chars().take(200).collect::<String>()
            ));
        }
        let v = c.json()?;
        if let Some(z) = v["responseContext"]["visitorData"].as_str() {
            let mut s = self.session();
            // Not an answer to a session forgotten since this request was sent.
            if s.id.is_none() && s.generation == generation {
                s.id = Some(z.to_owned());
            }
        }
        Ok(v)
    }

    /// Video info and formats. `sts`: signatureTimestamp of the player script (required for
    /// clients that need the script).
    pub async fn player(
        &self,
        client: Client,
        video: &str,
        sts: Option<u64>,
    ) -> Result<PlayerResponse, String> {
        let mut body = json!({
            "context": client.context(),
            "videoId": video,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        if let Some(s) = sts {
            body["playbackContext"] =
                json!({ "contentPlaybackContext": { "signatureTimestamp": s } });
        }
        Ok(parse_player_response(
            self.post(client, PLAYER, body).await?,
        ))
    }

    /// Url of the current player script (`/s/player/<id>/player_ias.vflset/en_US/base.js`).
    /// Language deliberately en_US: by IP, minipc gets a `tr_TR` script (which the plugin
    /// cannot solve).
    pub async fn player_script_url(&self) -> Result<String, String> {
        let c = self
            .http
            .get(
                &self.at("https://www.youtube.com/iframe_api"),
                &[("user-agent", DESKTOP_USER_AGENT)],
            )
            .await?;
        // Slashes are escaped in the script (`https:\/\/www.youtube.com\/s\/player\/…`).
        let m = c.text().replace(r"\/", "/");
        let i = m.find("/s/player/").ok_or("no player id in iframe_api")?;
        let rest = &m[i + "/s/player/".len()..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if id.len() < 6 {
            return Err(format!("could not read player id: {id}"));
        }
        Ok(format!(
            "https://www.youtube.com/s/player/{id}/player_ias.vflset/en_US/base.js"
        ))
    }

    /// Raw search (WEB client; videos only).
    pub async fn search_raw(&self, query: &str) -> Result<Value, String> {
        self.post(
            Client::Web,
            SEARCH,
            json!({ "context": Client::Web.context(), "query": query, "params": "EgIQAQ%3D%3D" }),
        )
        .await
    }

    /// Raw YouTube Music search (songs only).
    pub async fn music_search_raw(&self, query: &str) -> Result<Value, String> {
        self.post(
            Client::Music,
            MUSIC_SEARCH,
            json!({ "context": Client::Music.context(), "query": query, "params": "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D" }),
        )
        .await
    }

    /// Raw playlist (`VL<playlist>` browse; first page).
    pub async fn playlist_raw(&self, playlist: &str) -> Result<Value, String> {
        self.post(
            Client::Web,
            BROWSE,
            json!({ "context": Client::Web.context(), "browseId": format!("VL{playlist}") }),
        )
        .await
    }

    /// Raw continuation page (playlist / search `continuation`).
    pub async fn continuation_raw(&self, token: &str) -> Result<Value, String> {
        self.post(
            Client::Web,
            BROWSE,
            json!({ "context": Client::Web.context(), "continuation": token }),
        )
        .await
    }

    /// Raw "next" (mix / `RD…` playlists come from this endpoint).
    /// Without `video`, YouTube picks the video the list starts from.
    pub async fn next_raw(&self, video: Option<&str>, playlist: &str) -> Result<Value, String> {
        let mut body = json!({ "context": Client::Web.context(), "playlistId": playlist });
        if let Some(v) = video {
            body["videoId"] = v.into();
        }
        self.post(Client::Web, NEXT, body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent() {
        assert_eq!(percent_decode("a%3Db%26c+d"), "a=b&c d");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn encrypted_format() {
        let f = json!({
            "itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 140000,
            "contentLength": "3456789", "approxDurationMs": "215000",
            "signatureCipher": "s=AB%3DC&sp=sig&url=https%3A%2F%2Fr1.googlevideo.com%2Fvideoplayback%3Fn%3Dxyz"
        });
        let b = parse_format(&f).unwrap();
        assert!(b.is_webm_opus());
        assert_eq!(b.content_length, Some(3_456_789));
        assert_eq!(
            b.cipher,
            Some((
                "AB=C".into(),
                "sig".into(),
                "https://r1.googlevideo.com/videoplayback?n=xyz".into()
            ))
        );
    }

    #[test]
    fn user_agent_matches_version() {
        for c in [Client::Android, Client::AndroidVr, Client::Ios] {
            assert!(c.user_agent().contains(c.version()), "{c:?}");
        }
    }

    #[test]
    fn client_names() {
        for c in Client::ALL {
            assert_eq!(Client::from_name(c.name()), Some(c));
        }
        assert_eq!(Client::from_name("android"), Some(Client::Android));
    }
}
