//! The Lavalink `Track` object and our `encoded` format.
//!
//! `encoded` is not Lavalink's binary format (M0 finding: the bot does not have it decoded and
//! does not store it in its database). Format: `"RL1"` + base64url (unpadded) + short JSON. It
//! decodes without looking at outside state even after a server restart; the version prefix is for
//! telling old codes apart if the format ever changes.
//!
//! Lavalink's own binary codes (tracks a bot stored while it used Lavalink) are also accepted
//! ([`crate::lavalink_code`]). With `track_encoding = "lavalink"` ([`TrackEncoding`]) RezaletLink
//! gives out Lavalink's codes instead of `RL1`, except where Lavalink has no such track.
//!
//! JSON keys: `i` id, `t` title, `a` author, `l` duration (ms), `s` live, `w` artwork;
//! M10 added optional `k` (source; `youtube` if absent) and `r` (ISRC). They are not written for a
//! YouTube track: old codes decode unchanged and the same YouTube track still gives the same code.
//! SoundCloud added optional `u` (the permalink, which cannot be derived from the numeric id).

use rl_player::TrackSource;
use rl_youtube::youtube::Track as YtTrack;
use serde_json::{Value, json};

/// Version prefix of the format.
pub const PREFIX: &str = "RL1";

/// Source of the track (Lavalink `sourceName`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceName {
    YouTube,
    /// Like LavaSrc: the info is Spotify's, the audio comes from YouTube (matched when playing).
    Spotify,
    /// Lavalink's SoundCloud source: resolved again from its permalink when playing.
    SoundCloud,
    /// Lavalink's Bandcamp source: the track page is loaded again when playing.
    Bandcamp,
    /// Lavalink's Twitch source: a live channel.
    Twitch,
    /// Lavalink's `http` source: an audio file or radio stream by its url.
    Http,
    /// LavaSrc's Deezer source; played through a matched YouTube video (like Spotify).
    Deezer,
    /// LavaSrc's Apple Music source name; the info is the iTunes API's, played through a matched
    /// YouTube video.
    AppleMusic,
    /// Lavalink's `local` source: a file by its path, inside the configured folder.
    Local,
    /// A source plugin that resolves its tracks when they play (interface 1.1 `resolver`). The
    /// id is `<plugin>:<token>`; clients see the plugin's name as `sourceName`.
    Plugin,
}

impl SourceName {
    pub fn name(self) -> &'static str {
        match self {
            SourceName::YouTube => "youtube",
            SourceName::Spotify => "spotify",
            SourceName::SoundCloud => "soundcloud",
            SourceName::Bandcamp => "bandcamp",
            SourceName::Twitch => "twitch",
            SourceName::Http => "http",
            SourceName::Deezer => "deezer",
            SourceName::AppleMusic => "applemusic",
            SourceName::Local => "local",
            SourceName::Plugin => "plugin",
        }
    }
}

/// The API layer's track: a YouTube video, a Spotify or a SoundCloud track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub source: SourceName,
    /// YouTube: 11-character video id; Spotify: track id.
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub live: bool,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
    /// SoundCloud: the permalink (`https://soundcloud.com/…`, with the secret token of a private
    /// track). `None` for the others: their `uri` comes from the id.
    pub uri: Option<String>,
    /// An http or local file's container, when it is known (from loading it or a Lavalink code):
    /// Lavalink's code for such a track names it. Not kept in `RL1` codes.
    pub container: Option<rl_youtube::source::Container>,
}

/// Which `encoded` codes the server gives out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackEncoding {
    /// Our own `RL1` codes.
    #[default]
    Rl1,
    /// Lavalink's binary codes, which a Lavalink node decodes too; `RL1` for the tracks Lavalink
    /// has no code for (plugin tracks).
    Lavalink,
}

impl Track {
    /// Lavalink `uri`.
    pub fn url(&self) -> String {
        match self.source {
            SourceName::YouTube => format!("https://www.youtube.com/watch?v={}", self.id),
            SourceName::Spotify => format!("https://open.spotify.com/track/{}", self.id),
            SourceName::Deezer => format!("https://www.deezer.com/track/{}", self.id),
            SourceName::AppleMusic => rl_sources::applemusic::song_url(&self.id),
            SourceName::SoundCloud
            | SourceName::Bandcamp
            | SourceName::Twitch
            | SourceName::Http
            | SourceName::Local => self.uri.clone().unwrap_or_default(),
            SourceName::Plugin => self
                .uri
                .clone()
                .or_else(|| self.plugin_parts().map(|(_, token)| token.to_owned()))
                .unwrap_or_default(),
        }
    }

    /// Lavalink `sourceName`: the plugin's name for a plugin track.
    pub fn source_name(&self) -> &str {
        match self.plugin_parts() {
            Some((plugin, _)) => plugin,
            None => self.source.name(),
        }
    }

    /// A plugin track's plugin name and token (`None` for other tracks).
    pub fn plugin_parts(&self) -> Option<(&str, &str)> {
        if self.source != SourceName::Plugin {
            return None;
        }
        self.id.split_once(':')
    }

    /// The source the engine will play.
    pub fn to_source(&self) -> TrackSource {
        match self.source {
            SourceName::YouTube => TrackSource::YouTube {
                id: self.id.clone(),
            },
            SourceName::Spotify => TrackSource::Spotify {
                id: self.id.clone(),
                title: self.title.clone(),
                author: self.author.clone(),
                duration_ms: self.duration_ms,
                isrc: self.isrc.clone(),
            },
            SourceName::SoundCloud => TrackSource::SoundCloud {
                url: self.uri.clone().unwrap_or_default(),
            },
            SourceName::Bandcamp => TrackSource::Bandcamp {
                url: self.uri.clone().unwrap_or_default(),
            },
            SourceName::Twitch => TrackSource::Twitch {
                url: self.uri.clone().unwrap_or_default(),
            },
            SourceName::Http => TrackSource::Http {
                url: self.uri.clone().unwrap_or_default(),
            },
            SourceName::Deezer => TrackSource::Deezer {
                id: self.id.clone(),
                title: self.title.clone(),
                author: self.author.clone(),
                duration_ms: self.duration_ms,
                isrc: self.isrc.clone(),
            },
            SourceName::AppleMusic => TrackSource::AppleMusic {
                id: self.id.clone(),
                title: self.title.clone(),
                author: self.author.clone(),
                duration_ms: self.duration_ms,
            },
            SourceName::Local => TrackSource::Local {
                path: self.uri.clone().unwrap_or_default(),
            },
            SourceName::Plugin => {
                let (plugin, url) = self.plugin_parts().unwrap_or_default();
                TrackSource::Plugin {
                    plugin: plugin.to_owned(),
                    url: url.to_owned(),
                }
            }
        }
    }

    /// A local file as Lavalink's `local` source gives it: the path is the identifier and the uri;
    /// the title is the file name, the artist unknown.
    pub fn local(path: &str, p: rl_youtube::direct::Probe) -> Self {
        Track {
            source: SourceName::Local,
            id: path.to_owned(),
            title: p.title,
            author: "Unknown artist".into(),
            duration_ms: p.duration_ms.unwrap_or(0),
            live: false,
            artwork_url: None,
            isrc: None,
            uri: Some(path.to_owned()),
            container: Some(p.container),
        }
    }
}

/// Whether this is a file path (absolute: `/…`, `C:\…` or `C:/…`), the identifiers of the
/// `local` source.
pub fn is_local_path(s: &str) -> bool {
    let b = s.as_bytes();
    !s.contains("://")
        && (s.starts_with('/')
            || (b.len() > 2
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'/' | b'\\')))
}

impl From<YtTrack> for Track {
    fn from(p: YtTrack) -> Self {
        Track {
            source: SourceName::YouTube,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: p.live,
            artwork_url: p.artwork_url,
            isrc: None,
            uri: None,
            container: None,
        }
    }
}

impl From<rl_sources::SpotifyTrack> for Track {
    fn from(p: rl_sources::SpotifyTrack) -> Self {
        Track {
            source: SourceName::Spotify,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: false,
            artwork_url: p.artwork_url,
            isrc: p.isrc,
            uri: None,
            container: None,
        }
    }
}

impl From<rl_sources::TwitchStream> for Track {
    fn from(p: rl_sources::TwitchStream) -> Self {
        Track {
            source: SourceName::Twitch,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: 0,
            live: true,
            artwork_url: p.artwork_url,
            isrc: None,
            uri: Some(p.url),
            container: None,
        }
    }
}

impl From<rl_sources::DeezerTrack> for Track {
    fn from(p: rl_sources::DeezerTrack) -> Self {
        Track {
            source: SourceName::Deezer,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: false,
            artwork_url: p.artwork_url,
            isrc: p.isrc,
            uri: None,
            container: None,
        }
    }
}

impl From<rl_sources::AppleTrack> for Track {
    fn from(p: rl_sources::AppleTrack) -> Self {
        Track {
            source: SourceName::AppleMusic,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: false,
            artwork_url: p.artwork_url,
            isrc: None,
            uri: None,
            container: None,
        }
    }
}

impl From<rl_youtube::direct::Probe> for Track {
    /// As Lavalink's HTTP source: the url is the identifier; the artist is unknown.
    fn from(p: rl_youtube::direct::Probe) -> Self {
        Track {
            source: SourceName::Http,
            id: p.url.clone(),
            title: p.title,
            author: "Unknown artist".into(),
            duration_ms: p.duration_ms.unwrap_or(0),
            live: p.live,
            artwork_url: None,
            isrc: None,
            uri: Some(p.url),
            container: Some(p.container),
        }
    }
}

impl From<rl_sources::BandcampTrack> for Track {
    fn from(p: rl_sources::BandcampTrack) -> Self {
        Track {
            source: SourceName::Bandcamp,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: false,
            artwork_url: p.artwork_url,
            isrc: None,
            uri: Some(p.url),
            container: None,
        }
    }
}

impl From<rl_sources::SoundCloudTrack> for Track {
    fn from(p: rl_sources::SoundCloudTrack) -> Self {
        Track {
            source: SourceName::SoundCloud,
            id: p.id,
            title: p.title,
            author: p.author,
            duration_ms: p.duration_ms,
            live: false,
            artwork_url: p.artwork_url,
            isrc: p.isrc,
            uri: Some(p.url),
            container: None,
        }
    }
}

/// Turns the track into the `encoded` text. The same track always gives the same text.
pub fn encode(p: &Track) -> String {
    let mut inner = json!({
        "i": p.id,
        "t": p.title,
        "a": p.author,
        "l": p.duration_ms,
        "s": p.live,
        "w": p.artwork_url,
    });
    if p.source != SourceName::YouTube {
        inner["k"] = json!(p.source.name());
    }
    if let Some(r) = &p.isrc {
        inner["r"] = json!(r);
    }
    if let Some(u) = &p.uri {
        inner["u"] = json!(u);
    }
    format!("{PREFIX}{}", base64url_encode(inner.to_string().as_bytes()))
}

/// The `encoded` text in the chosen format.
pub fn encode_as(p: &Track, encoding: TrackEncoding) -> String {
    match encoding {
        TrackEncoding::Rl1 => encode(p),
        TrackEncoding::Lavalink => crate::lavalink_code::encode(p).unwrap_or_else(|| encode(p)),
    }
}

/// Decodes the `encoded` text: our `RL1` codes, or Lavalink's for the sources we play.
pub fn decode(text: &str) -> Result<Track, String> {
    let Some(body) = text.strip_prefix(PREFIX) else {
        return crate::lavalink_code::decode(text)
            .map_err(|e| format!("unrecognized track code (not RL1; as a Lavalink code: {e})"));
    };
    let bytes = base64url_decode(body).ok_or("corrupt track code (base64)")?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "corrupt track code (JSON)")?;
    let text_field = |name: &str| v[name].as_str().map(str::to_owned);
    let source = match v["k"].as_str() {
        None | Some("youtube") => SourceName::YouTube,
        Some("spotify") => SourceName::Spotify,
        Some("soundcloud") => SourceName::SoundCloud,
        Some("bandcamp") => SourceName::Bandcamp,
        Some("twitch") => SourceName::Twitch,
        Some("http") => SourceName::Http,
        Some("deezer") => SourceName::Deezer,
        Some("applemusic") => SourceName::AppleMusic,
        Some("local") => SourceName::Local,
        Some("plugin") => SourceName::Plugin,
        Some(_) => return Err("unknown source in track code".into()),
    };
    let id = text_field("i").ok_or("track code has no id")?;
    match source {
        SourceName::YouTube if !is_valid_id(&id) => {
            return Err("invalid YouTube id in track code".into());
        }
        SourceName::Spotify if !rl_sources::identifier::is_valid_id(&id) => {
            return Err("invalid Spotify id in track code".into());
        }
        SourceName::SoundCloud => {
            let permalink = matches!(
                v["u"].as_str().and_then(rl_sources::soundcloud::identify),
                Some(rl_sources::soundcloud::Target::Url(u)) if u.starts_with("https://soundcloud.com/")
            );
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || !permalink {
                return Err("invalid SoundCloud track in track code".into());
            }
        }
        SourceName::Twitch => {
            let channel = v["u"].as_str().and_then(rl_sources::twitch::identify);
            if channel.as_deref() != Some(&format!("https://www.twitch.tv/{id}")) {
                return Err("invalid Twitch channel in track code".into());
            }
        }
        SourceName::Deezer if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) => {
            return Err("invalid Deezer id in track code".into());
        }
        SourceName::AppleMusic if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) => {
            return Err("invalid Apple Music id in track code".into());
        }
        SourceName::Http => {
            let url = v["u"].as_str().unwrap_or("");
            if id != url || !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("invalid HTTP track in track code".into());
            }
        }
        SourceName::Local => {
            if v["u"].as_str() != Some(id.as_str()) || !is_local_path(&id) {
                return Err("invalid local file in track code".into());
            }
        }
        SourceName::Bandcamp => {
            let page = matches!(
                v["u"].as_str().and_then(rl_sources::bandcamp::identify),
                Some(rl_sources::bandcamp::Target::Url(u)) if u.contains(".bandcamp.com/track/")
            );
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || !page {
                return Err("invalid Bandcamp track in track code".into());
            }
        }
        // Decodes whether or not the plugin is loaded (playing it then fails); the token goes
        // to the plugin when it plays, so it is checked here too.
        // The page (`u`, optional) is shown as `uri` and handed to lyrics plugins.
        SourceName::Plugin
            if !is_plugin_id(&id) || v["u"].as_str().is_some_and(|u| !is_web_url(u)) =>
        {
            return Err("invalid plugin track in track code".into());
        }
        _ => {}
    }
    Ok(Track {
        source,
        id,
        title: text_field("t").ok_or("track code has no title")?,
        author: text_field("a").ok_or("track code has no author")?,
        duration_ms: v["l"].as_u64().ok_or("track code has no duration")?,
        live: v["s"].as_bool().ok_or("track code has no live flag")?,
        artwork_url: text_field("w"),
        isrc: text_field("r"),
        uri: text_field("u").filter(|_| {
            matches!(
                source,
                SourceName::SoundCloud
                    | SourceName::Bandcamp
                    | SourceName::Twitch
                    | SourceName::Http
                    | SourceName::Local
                    | SourceName::Plugin
            )
        }),
        container: None,
    })
}

/// An http(s) url of at most 2000 bytes without control characters.
fn is_web_url(u: &str) -> bool {
    (u.starts_with("https://") || u.starts_with("http://"))
        && u.len() <= 2000
        && !u.chars().any(char::is_control)
}

/// A plugin track's id: `<plugin>:<token>`, the name 1-32 lowercase letters, digits or `-`, the
/// token an http(s) url of at most 2000 bytes.
pub fn is_plugin_id(id: &str) -> bool {
    let Some((name, token)) = id.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && is_web_url(token)
}

/// Whether this is an 11-character YouTube video id.
pub fn is_valid_id(k: &str) -> bool {
    k.len() == 11
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Lavalink `TrackInfo`. `position_ms`: the playing position in the player object, 0 elsewhere.
pub fn info(p: &Track, position_ms: u64) -> Value {
    json!({
        "identifier": p.id,
        "isSeekable": !p.live,
        "author": p.author,
        "length": p.duration_ms,
        "isStream": p.live,
        "position": position_ms,
        "title": p.title,
        "uri": p.url(),
        "artworkUrl": p.artwork_url,
        "isrc": p.isrc,
        "sourceName": p.source_name(),
    })
}

/// Lavalink `Track`: `encoded`, `info`, `pluginInfo`, `userData`.
pub fn object(encoded: &str, p: &Track, user_data: &Value, position_ms: u64) -> Value {
    json!({
        "encoded": encoded,
        "info": info(p, position_ms),
        "pluginInfo": {},
        "userData": user_data,
    })
}

/// A track in a `loadtracks` result (its own code, empty `userData`).
pub fn load_object(p: &Track, encoding: TrackEncoding) -> Value {
    object(&encode_as(p, encoding), p, &json!({}), 0)
}

const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn base64url_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let count = chunk.len() + 1;
        for i in 0..count {
            s.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    s
}

pub(crate) fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let value = |c: u8| ABC.iter().position(|&x| x == c).map(|p| p as u32);
    let b = s.as_bytes();
    if b.len() % 4 == 1 {
        return None;
    }
    let mut v = Vec::with_capacity(b.len() / 4 * 3 + 2);
    for chunk in b.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        let count = chunk.len() - 1;
        for i in 0..count {
            v.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Track {
        Track {
            source: SourceName::YouTube,
            id: "dQw4w9WgXcQ".into(),
            // Non-ASCII on purpose (Turkish letters): the code must round-trip UTF-8.
            title: "Song \"name\" — ğüşiöç".into(),
            author: "Artist".into(),
            duration_ms: 213_000,
            live: false,
            artwork_url: Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into()),
            isrc: None,
            uri: None,
            container: None,
        }
    }

    fn spotify_sample() -> Track {
        Track {
            source: SourceName::Spotify,
            id: "4PTG3Z6ehGkBFwjybzWkR8".into(),
            title: "Never Gonna Give You Up".into(),
            author: "Rick Astley".into(),
            duration_ms: 213_573,
            live: false,
            artwork_url: Some("https://i.scdn.co/image/large640".into()),
            isrc: Some("GBARL9300135".into()),
            uri: None,
            container: None,
        }
    }

    #[test]
    fn pre_m10_codes_decode_and_encode_unchanged() {
        // The format M9 produced (no k/r keys).
        let old = format!(
            "RL1{}",
            base64url_encode(
                br#"{"a":"Sanat","i":"dQw4w9WgXcQ","l":1000,"s":false,"t":"Ad","w":null}"#
            )
        );
        let p = decode(&old).unwrap();
        assert_eq!(p.source, SourceName::YouTube);
        assert_eq!(p.isrc, None);
        assert_eq!(p.title, "Ad");
        // The same YouTube track gives byte-for-byte the same code.
        assert_eq!(encode(&p), old);
    }

    #[test]
    fn spotify_code_round_trips() {
        let p = spotify_sample();
        let k = encode(&p);
        assert!(k.starts_with("RL1"));
        assert_eq!(decode(&k).unwrap(), p);
        let i = info(&p, 0);
        assert_eq!(i["sourceName"], "spotify");
        assert_eq!(i["identifier"], "4PTG3Z6ehGkBFwjybzWkR8");
        assert_eq!(
            i["uri"],
            "https://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8"
        );
        assert_eq!(i["isrc"], "GBARL9300135");
        assert_eq!(i["isSeekable"], true);
        assert_eq!(i["artworkUrl"], "https://i.scdn.co/image/large640");
        assert_eq!(
            p.to_source(),
            TrackSource::Spotify {
                id: "4PTG3Z6ehGkBFwjybzWkR8".into(),
                title: "Never Gonna Give You Up".into(),
                author: "Rick Astley".into(),
                duration_ms: 213_573,
                isrc: Some("GBARL9300135".into()),
            }
        );
        // A corrupt Spotify id and an unknown source are rejected.
        let corrupt = format!(
            "RL1{}",
            base64url_encode(
                br#"{"a":"","i":"bro ken","k":"spotify","l":0,"s":false,"t":"","w":null}"#
            )
        );
        assert!(decode(&corrupt).is_err());
        let foreign = format!(
            "RL1{}",
            base64url_encode(
                br#"{"a":"","i":"dQw4w9WgXcQ","k":"deezer","l":0,"s":false,"t":"","w":null}"#
            )
        );
        assert!(decode(&foreign).is_err());
    }

    #[test]
    fn soundcloud_code_round_trips() {
        let p = Track {
            source: SourceName::SoundCloud,
            id: "293".into(),
            title: "Flickermood".into(),
            author: "Forss".into(),
            duration_ms: 213_886,
            live: false,
            artwork_url: None,
            isrc: None,
            uri: Some("https://soundcloud.com/forss/flickermood".into()),
            container: None,
        };
        let k = encode(&p);
        assert_eq!(decode(&k).unwrap(), p);
        let i = info(&p, 0);
        assert_eq!(i["sourceName"], "soundcloud");
        assert_eq!(i["identifier"], "293");
        assert_eq!(i["uri"], "https://soundcloud.com/forss/flickermood");
        assert_eq!(i["isSeekable"], true);
        assert_eq!(
            p.to_source(),
            TrackSource::SoundCloud {
                url: "https://soundcloud.com/forss/flickermood".into()
            }
        );
        // The permalink must be a soundcloud.com URL, the id numeric.
        for bad in [
            br#"{"a":"","i":"293","k":"soundcloud","l":0,"s":false,"t":"","w":null,"u":"https://evil.example/x"}"#.as_slice(),
            br#"{"a":"","i":"293","k":"soundcloud","l":0,"s":false,"t":"","w":null}"#,
            br#"{"a":"","i":"x9","k":"soundcloud","l":0,"s":false,"t":"","w":null,"u":"https://soundcloud.com/a/b"}"#,
        ] {
            assert!(decode(&format!("RL1{}", base64url_encode(bad))).is_err());
        }
    }

    #[test]
    fn bandcamp_code_round_trips() {
        let p = Track {
            source: SourceName::Bandcamp,
            id: "123".into(),
            title: "Pay To Cum".into(),
            author: "Bad Brains".into(),
            duration_ms: 111_000,
            live: false,
            artwork_url: None,
            isrc: None,
            uri: Some("https://badbrains.bandcamp.com/track/pay-to-cum".into()),
            container: None,
        };
        assert_eq!(decode(&encode(&p)).unwrap(), p);
        assert_eq!(info(&p, 0)["sourceName"], "bandcamp");
        assert_eq!(
            p.to_source(),
            TrackSource::Bandcamp {
                url: "https://badbrains.bandcamp.com/track/pay-to-cum".into()
            }
        );
        let album = br#"{"a":"","i":"1","k":"bandcamp","l":0,"s":false,"t":"","w":null,"u":"https://a.bandcamp.com/album/x"}"#;
        assert!(decode(&format!("RL1{}", base64url_encode(album))).is_err());
    }

    #[test]
    fn base64url_round_trips() {
        for n in 0..40 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            let k = base64url_encode(&data);
            assert!(!k.contains('=') && !k.contains('+') && !k.contains('/'));
            assert_eq!(base64url_decode(&k).unwrap(), data);
        }
        assert_eq!(base64url_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url_encode(b"fo"), "Zm8");
    }

    #[test]
    fn code_round_trips_and_is_stable() {
        let p = sample();
        let k = encode(&p);
        assert!(k.starts_with("RL1"));
        assert_eq!(encode(&p), k);
        assert_eq!(decode(&k).unwrap(), p);
        let mut live = p.clone();
        live.live = true;
        live.artwork_url = None;
        assert_eq!(decode(&encode(&live)).unwrap(), live);
    }

    #[test]
    fn garbage_rejected() {
        for garbage in [
            "",
            "RL1",
            "RL1!!!!",
            "RL1a",
            "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXA",
            "RL2eyJpIjoiZFF3NHc5V2dYY1EifQ",
        ] {
            assert!(decode(garbage).is_err(), "{garbage:?} accepted");
        }
        // Valid base64 + JSON but the id is corrupt.
        let corrupt = format!(
            "RL1{}",
            base64url_encode(br#"{"i":"short","t":"","a":"","l":0,"s":false,"w":null}"#)
        );
        assert!(decode(&corrupt).is_err());
    }

    #[test]
    fn lavalink_fields() {
        let p = sample();
        let n = object(&encode(&p), &p, &json!({"requester": {"id": "1"}}), 0);
        let i = &n["info"];
        assert_eq!(i["identifier"], "dQw4w9WgXcQ");
        assert_eq!(i["isSeekable"], true);
        assert_eq!(i["isStream"], false);
        assert_eq!(i["length"], 213_000);
        assert_eq!(i["position"], 0);
        assert_eq!(i["uri"], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(i["sourceName"], "youtube");
        assert!(i["isrc"].is_null());
        assert_eq!(n["pluginInfo"], json!({}));
        assert_eq!(n["userData"]["requester"]["id"], "1");
    }

    #[test]
    fn http_track_round_trip_and_forgery() {
        let t = Track {
            source: SourceName::Http,
            id: "https://radio.example/live.mp3".into(),
            title: "Radio".into(),
            author: "Unknown artist".into(),
            duration_ms: 0,
            live: true,
            artwork_url: None,
            isrc: None,
            uri: Some("https://radio.example/live.mp3".into()),
            container: None,
        };
        let code = encode(&t);
        let back = decode(&code).unwrap();
        assert_eq!(back, t);
        assert!(
            matches!(back.to_source(), TrackSource::Http { url } if url == "https://radio.example/live.mp3")
        );
        let o = object(&code, &back, &json!({}), 0);
        assert_eq!(o["info"]["sourceName"], "http");
        assert_eq!(o["info"]["isStream"], true);
        assert_eq!(o["info"]["uri"], "https://radio.example/live.mp3");
        // A code whose id and url differ, or with another scheme, is refused.
        let forged = Track {
            id: "https://other.example/x".into(),
            ..t.clone()
        };
        assert!(decode(&encode(&forged)).is_err());
        let file = Track {
            id: "file:///etc/passwd".into(),
            uri: Some("file:///etc/passwd".into()),
            ..t
        };
        assert!(decode(&encode(&file)).is_err());
    }

    #[test]
    fn plugin_tracks() {
        let t = Track {
            source: SourceName::Plugin,
            id: "mixcloud:https://www.mixcloud.com/someone/set/".into(),
            title: "Set".into(),
            author: "Someone".into(),
            duration_ms: 3_600_000,
            live: false,
            artwork_url: None,
            isrc: None,
            uri: Some("https://www.mixcloud.com/someone/set/".into()),
            container: None,
        };
        assert_eq!(decode(&encode(&t)), Ok(t.clone()));
        assert_eq!(t.source_name(), "mixcloud");
        assert_eq!(info(&t, 0)["sourceName"], "mixcloud");
        assert_eq!(t.url(), "https://www.mixcloud.com/someone/set/");
        assert_eq!(
            t.to_source(),
            TrackSource::Plugin {
                plugin: "mixcloud".into(),
                url: "https://www.mixcloud.com/someone/set/".into(),
            }
        );
        // Without a page: the token is the uri.
        let bare = Track {
            uri: None,
            ..t.clone()
        };
        assert_eq!(
            decode(&encode(&bare)).unwrap().url(),
            "https://www.mixcloud.com/someone/set/"
        );
        // Not a plugin track: no parts, its own source name.
        assert_eq!(sample().plugin_parts(), None);
        assert_eq!(sample().source_name(), "youtube");
        // Codes with an unusable plugin id are refused (the token reaches the plugin).
        for id in [
            "mixcloud",
            ":https://x.com/",
            "Mix:https://x.com/",
            "mixcloud:file:///etc/passwd",
            "mixcloud:https://x.com/\nmore",
        ] {
            let bad = Track {
                id: id.to_owned(),
                ..t.clone()
            };
            assert!(decode(&encode(&bad)).is_err(), "{id}");
        }
        let long = Track {
            id: format!("mixcloud:https://x.com/{}", "a".repeat(2000)),
            ..t.clone()
        };
        assert!(decode(&encode(&long)).is_err());
        // Nor with a page that is not a web url.
        let page = Track {
            uri: Some("file:///etc/passwd".into()),
            ..t
        };
        assert!(decode(&encode(&page)).is_err());
    }
}
