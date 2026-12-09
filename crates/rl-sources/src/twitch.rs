//! Twitch source (like Lavalink's built-in one): live channels (`twitch.tv/<channel>`), no API key.
//!
//! Twitch's web player asks `gql.twitch.tv` (with its public `Client-ID`) for the channel and a
//! playback access token (`value` + `signature`, valid ~20 minutes); with those, `usher.ttvnw.net`
//! gives the master playlist, whose `audio_only` variant (AAC in MPEG-TS) is played. Playing asks
//! for a fresh token. No videos (VODs), clips or search. Tokens never go to a log or an error.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::encoding::percent_encode;
use crate::transport::Transport;

const GQL: &str = "https://gql.twitch.tv/gql";
/// The Twitch web player's public client id.
const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
     Gecko) Chrome/130.0.0.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// Twitch paths that are not channels.
const RESERVED: [&str; 18] = [
    "directory",
    "videos",
    "settings",
    "search",
    "downloads",
    "jobs",
    "turbo",
    "subscriptions",
    "inventory",
    "wallet",
    "friends",
    "messages",
    "p",
    "store",
    "prime",
    "drops",
    "moderator",
    "login",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchError {
    NotFound,
    /// The channel exists but is not live (its display name).
    Offline(String),
    Other(String),
}

impl fmt::Display for TwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TwitchError::NotFound => f.write_str("not found on Twitch"),
            TwitchError::Offline(name) => write!(f, "{name} is not live on Twitch right now"),
            TwitchError::Other(m) => f.write_str(m),
        }
    }
}

use TwitchError::{NotFound, Offline, Other};

/// `https://twitch.tv/<channel>` (`www.`, `m.`), normalized to the lowercase login; anything else
/// `None`.
pub fn identify(identifier: &str) -> Option<String> {
    let s = identifier.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    if !matches!(
        host.to_ascii_lowercase().as_str(),
        "twitch.tv" | "www.twitch.tv" | "m.twitch.tv"
    ) {
        return None;
    }
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let login = path.to_ascii_lowercase();
    if login.is_empty()
        || login.len() > 25
        || !login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || RESERVED.contains(&login.as_str())
    {
        return None;
    }
    Some(format!("https://www.twitch.tv/{login}"))
}

fn login_of(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or_default()
}

/// A live Twitch stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwitchStream {
    /// The channel login.
    pub id: String,
    /// `https://www.twitch.tv/<login>`.
    pub url: String,
    pub title: String,
    pub author: String,
    pub artwork_url: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub struct Twitch {
    transport: Arc<dyn Transport>,
}

impl fmt::Debug for Twitch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Twitch").finish_non_exhaustive()
    }
}

impl Twitch {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Twitch { transport }
    }

    /// A GraphQL query; `data` of the answer.
    async fn gql(&self, query: &str) -> Result<Value, TwitchError> {
        let headers = [
            ("client-id", CLIENT_ID),
            ("user-agent", BROWSER),
            ("content-type", "application/json"),
            ("accept", "application/json"),
        ];
        let body = json!({ "query": query }).to_string().into_bytes();
        let c = tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.transport.request(true, GQL, &headers, Some(body)),
        )
        .await
        .map_err(|_| Other("Twitch did not respond in time".into()))?
        .map_err(|e| Other(format!("Twitch request failed: {e}")))?;
        match c.status {
            200 => {}
            403 => return Err(Other("Twitch refused the request (HTTP 403)".into())),
            429 => return Err(Other("Twitch rate limit hit; try again later".into())),
            s => return Err(Other(format!("Twitch HTTP {s}"))),
        }
        let v: Value = serde_json::from_slice(&c.body)
            .map_err(|_| Other("Twitch response is not JSON".into()))?;
        if v["data"].is_null() {
            let m = v["errors"][0]["message"].as_str().unwrap_or("no data");
            return Err(Other(format!("Twitch: {m}")));
        }
        Ok(v["data"].clone())
    }

    /// The live stream of a channel URL (from [`identify`]).
    pub async fn load(&self, url: &str) -> Result<TwitchStream, TwitchError> {
        let login = login_of(url);
        let d = self
            .gql(&format!(
                "query{{user(login:\"{login}\"){{login displayName profileImageURL(width:300) \
                 stream{{type title previewImageURL(width:640,height:360)}}}}}}"
            ))
            .await?;
        let user = &d["user"];
        if !user.is_object() {
            return Err(NotFound);
        }
        let login = text(&user["login"]).unwrap_or_else(|| login.to_owned());
        let name = text(&user["displayName"]).unwrap_or_else(|| login.clone());
        let stream = &user["stream"];
        if !stream.is_object() || stream["type"] != "live" {
            return Err(Offline(name));
        }
        Ok(TwitchStream {
            url: format!("https://www.twitch.tv/{login}"),
            title: text(&stream["title"]).unwrap_or_else(|| format!("{name} on Twitch")),
            artwork_url: text(&stream["previewImageURL"])
                .or_else(|| text(&user["profileImageURL"]))
                .filter(|u| u.starts_with("https://")),
            id: login,
            author: name,
        })
    }

    /// The master playlist url of a live channel, with a fresh token (never logged).
    pub async fn stream(&self, url: &str) -> Result<String, TwitchError> {
        let login = login_of(url);
        let d = self
            .gql(&format!(
                "query{{user(login:\"{login}\"){{displayName stream{{type}}}} \
                 streamPlaybackAccessToken(channelName:\"{login}\",params:{{platform:\"web\",\
                 playerBackend:\"mediaplayer\",playerType:\"site\"}}){{value signature}}}}"
            ))
            .await?;
        if !d["user"].is_object() {
            return Err(NotFound);
        }
        if d["user"]["stream"]["type"] != "live" {
            return Err(Offline(
                text(&d["user"]["displayName"]).unwrap_or_else(|| login.to_owned()),
            ));
        }
        let t = &d["streamPlaybackAccessToken"];
        let (Some(value), Some(signature)) = (text(&t["value"]), text(&t["signature"])) else {
            return Err(Other("Twitch gave no playback token".into()));
        };
        let p = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() % 9_000_000 + 1_000_000);
        Ok(format!(
            "https://usher.ttvnw.net/api/channel/hls/{login}.m3u8?token={}&sig={}\
             &allow_source=true&allow_audio_only=true&p={p}",
            percent_encode(&value),
            percent_encode(&signature)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeTransport;

    #[test]
    fn identifies_channels() {
        assert_eq!(
            identify("https://www.twitch.tv/Some_Streamer?sr=a"),
            Some("https://www.twitch.tv/some_streamer".into())
        );
        assert_eq!(
            identify("https://m.twitch.tv/abc/"),
            Some("https://www.twitch.tv/abc".into())
        );
        for no in [
            "https://twitch.tv/",
            "https://twitch.tv/directory",
            "https://twitch.tv/abc/videos",
            "https://twitch.tv/videos/123",
            "https://www.twitch.tv/bad-name",
            "https://clips.twitch.tv/x",
            "https://twitch.tv.evil.com/x",
        ] {
            assert_eq!(identify(no), None, "{no}");
        }
    }

    #[tokio::test]
    async fn live_offline_missing_and_token() {
        let t = Arc::new(FakeTransport::new());
        t.sequence(
            GQL,
            vec![
                (200, None, json!({"data": {"user": {"login": "abc", "displayName": "Abc",
                    "profileImageURL": "https://p/abc.png",
                    "stream": {"type": "live", "title": "Hello", "previewImageURL": "https://p/prev.jpg"}}}}).to_string()),
                (200, None, json!({"data": {"user": {"login": "off", "displayName": "Off", "stream": null}}}).to_string()),
                (200, None, json!({"data": {"user": null}}).to_string()),
                (200, None, json!({"data": {"user": {"displayName": "Abc", "stream": {"type": "live"}},
                    "streamPlaybackAccessToken": {"value": "{\"a\":1}", "signature": "s1g"}}}).to_string()),
                (403, None, String::new()),
            ],
        );
        let tw = Twitch::new(t.clone());
        let s = tw.load("https://www.twitch.tv/abc").await.unwrap();
        assert_eq!(
            (s.id.as_str(), s.title.as_str(), s.author.as_str()),
            ("abc", "Hello", "Abc")
        );
        assert_eq!(s.artwork_url.as_deref(), Some("https://p/prev.jpg"));
        assert_eq!(
            tw.load("https://www.twitch.tv/off").await,
            Err(Offline("Off".into()))
        );
        assert_eq!(tw.load("https://www.twitch.tv/zzz").await, Err(NotFound));
        let u = tw.stream("https://www.twitch.tv/abc").await.unwrap();
        assert!(u.starts_with(
            "https://usher.ttvnw.net/api/channel/hls/abc.m3u8?token=%7B%22a%22%3A1%7D&sig=s1g"
        ));
        assert!(u.contains("allow_audio_only=true"));
        let e = tw.stream("https://www.twitch.tv/abc").await.unwrap_err();
        assert!(e.to_string().contains("403"));
        let h = t.history();
        assert!(
            h.iter()
                .all(|r| r.starts_with("POST https://gql.twitch.tv/gql"))
        );
    }
}
