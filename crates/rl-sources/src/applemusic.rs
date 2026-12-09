//! Apple Music metadata, played through a matched YouTube video (like the Spotify and Deezer
//! sources).
//!
//! Read through Apple's public iTunes Search API (`itunes.apple.com/search` and `/lookup`, no key,
//! no sign-in), not the Apple Music API (that one needs a developer token; scraping the web
//! player's token is not done). It gives songs, albums and an artist's songs with title, artist,
//! album, length and cover, but no ISRC, so the YouTube match is by title, artist and length
//! ([`crate::matching`]). Playlists are not in it: their links get a clear error.
//!
//! - `amsearch:<text>`: song search.
//! - `music.apple.com/<cc>/(song|album|artist|playlist)/[<slug>/]<id>`, an album link with
//!   `?i=<song id>` (one song of it), and the older `itunes.apple.com/<cc>/album/…` links. The
//!   store is the link's country (`<cc>`), else [`DEFAULT_COUNTRY`].
//!
//! Apple allows about 20 requests a minute per address; results are cached for a while, and a
//! refusal (403/429) becomes a "try again in a minute" error.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::cache::TtlCache;
use crate::encoding::percent_encode;
use crate::parse::PlaylistKind;
use crate::transport::Transport;

pub const API: &str = "https://itunes.apple.com";
/// Store for searches and links without a country.
pub const DEFAULT_COUNTRY: &str = "us";
/// Songs in a search result.
const SEARCH_LIMIT: usize = 10;
/// Most songs read from an album or an artist (the API's own limit is 200).
pub const MAX_TRACKS: usize = 200;
/// Songs of an artist.
const ARTIST_LIMIT: usize = 50;
const CACHE_LIMIT: usize = 512;

/// The match cache key prefix of Apple Music songs (Spotify ids never contain `:`).
pub const MATCH_PREFIX: &str = "applemusic:";

/// The key of an Apple Music song in the shared match cache. Loading, preparing the next track
/// and playing must use the same one.
pub fn match_key(id: &str) -> String {
    format!("{MATCH_PREFIX}{id}")
}

/// A match query for an Apple Music song (no ISRC in the iTunes API).
pub fn match_query(id: &str, title: &str, author: &str, duration_ms: u64) -> crate::SpotifyTrack {
    crate::SpotifyTrack {
        id: match_key(id),
        title: title.to_owned(),
        author: author.to_owned(),
        duration_ms,
        isrc: None,
        artwork_url: None,
    }
}

/// An Apple Music song.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleTrack {
    /// Numeric song id (Lavalink `identifier`).
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub artwork_url: Option<String>,
}

impl AppleTrack {
    /// `https://music.apple.com/song/<id>` (Lavalink `uri`; Apple redirects it to the store).
    pub fn url(&self) -> String {
        song_url(&self.id)
    }

    /// What to match on YouTube, under the song's [`match_key`].
    pub fn match_query(&self) -> crate::SpotifyTrack {
        match_query(&self.id, &self.title, &self.author, self.duration_ms)
    }
}

pub fn song_url(id: &str) -> String {
    format!("https://music.apple.com/song/{id}")
}

/// An album or an artist's songs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleList {
    pub kind: PlaylistKind,
    pub name: String,
    pub url: String,
    pub artwork_url: Option<String>,
    pub author: Option<String>,
    pub total: u64,
    pub tracks: Vec<AppleTrack>,
}

/// What an Apple Music identifier points to (`country`: the store, lower case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Search(String),
    Song {
        id: String,
        country: String,
    },
    Album {
        id: String,
        country: String,
    },
    Artist {
        id: String,
        country: String,
    },
    /// Not readable through the public API.
    Playlist,
}

/// If the identifier belongs to Apple Music, what it is.
pub fn identify(identifier: &str) -> Option<Target> {
    let t = identifier.trim();
    if t.len() >= 9 && t[..9].eq_ignore_ascii_case("amsearch:") {
        return Some(Target::Search(t[9..].trim().to_owned()));
    }
    let lower = t.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !matches!(
        host,
        "music.apple.com" | "geo.music.apple.com" | "itunes.apple.com"
    ) {
        return None;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let path = path.split('#').next().unwrap_or("");
    let mut parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let country = match parts.first() {
        Some(c) if c.len() == 2 && c.bytes().all(|b| b.is_ascii_lowercase()) => {
            let c = (*c).to_owned();
            parts.remove(0);
            c
        }
        _ => DEFAULT_COUNTRY.to_owned(),
    };
    let kind = *parts.first()?;
    if kind == "playlist" {
        return Some(Target::Playlist);
    }
    // The id is the last part (`…/album/<slug>/<id>` or `…/album/<id>`), `id123` in old links.
    let last = parts.last()?.trim_start_matches("id");
    let id =
        (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())).then(|| last.to_owned())?;
    let song = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("i="))
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()));
    match (kind, song) {
        ("album", Some(i)) => Some(Target::Song {
            id: i.to_owned(),
            country,
        }),
        ("album", None) => Some(Target::Album { id, country }),
        ("song", _) => Some(Target::Song { id, country }),
        ("artist", _) => Some(Target::Artist { id, country }),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppleError {
    NotFound,
    /// A playlist link.
    Playlist,
    Other(String),
}

impl fmt::Display for AppleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppleError::NotFound => f.write_str("not found on Apple Music"),
            AppleError::Playlist => f.write_str(
                "Apple Music playlists cannot be opened (Apple does not make them public); \
                 send a song, album or artist link instead",
            ),
            AppleError::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for AppleError {}

use AppleError::{NotFound, Other};

#[derive(Clone)]
enum Cached {
    Track(AppleTrack),
    Tracks(Vec<AppleTrack>),
    List(AppleList),
}

pub struct AppleMusic {
    transport: Arc<dyn Transport>,
    cache: TtlCache<Cached>,
}

impl fmt::Debug for AppleMusic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppleMusic")
    }
}

impl AppleMusic {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        AppleMusic {
            transport,
            cache: TtlCache::new(CACHE_LIMIT),
        }
    }

    /// Keeps successful results for `ttl`.
    pub fn with_cache(mut self, ttl: Duration) -> Self {
        self.cache.set_ttl(ttl);
        self
    }

    /// A GET on the iTunes API (`path_query` after the host).
    async fn get(&self, path_query: &str) -> Result<Value, AppleError> {
        let url = format!("{API}{path_query}");
        let r = self
            .transport
            .request(false, &url, &[("accept", "application/json")], None)
            .await
            .map_err(|e| Other(format!("Apple Music request failed: {e}")))?;
        match r.status {
            200..=299 => {}
            404 => return Err(NotFound),
            403 | 429 => {
                return Err(Other(
                    "Apple Music is limiting requests, try again in a minute".into(),
                ));
            }
            s => return Err(Other(format!("iTunes API HTTP {s}"))),
        }
        serde_json::from_slice(&r.body)
            .map_err(|_| Other("iTunes API answered something that is not JSON".into()))
    }

    /// `amsearch:`: at most [`SEARCH_LIMIT`] songs.
    pub async fn search(&self, query: &str) -> Result<Vec<AppleTrack>, AppleError> {
        let key = format!("q:{query}");
        if let Some(Cached::Tracks(v)) = self.cache.get(&key) {
            return Ok(v);
        }
        let v = self
            .get(&format!(
                "/search?term={}&entity=song&limit={SEARCH_LIMIT}&country={DEFAULT_COUNTRY}",
                percent_encode(query)
            ))
            .await?;
        let tracks = songs(&v["results"]);
        self.cache.put(key, Cached::Tracks(tracks.clone()));
        Ok(tracks)
    }

    pub async fn song(&self, id: &str, country: &str) -> Result<AppleTrack, AppleError> {
        let key = format!("t:{country}:{id}");
        if let Some(Cached::Track(t)) = self.cache.get(&key) {
            return Ok(t);
        }
        let v = self
            .get(&format!("/lookup?id={id}&country={country}"))
            .await?;
        let t = songs(&v["results"]).into_iter().next().ok_or(NotFound)?;
        self.cache.put(key, Cached::Track(t.clone()));
        Ok(t)
    }

    pub async fn album(&self, id: &str, country: &str) -> Result<AppleList, AppleError> {
        let key = format!("a:{country}:{id}");
        if let Some(Cached::List(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let v = self
            .get(&format!(
                "/lookup?id={id}&entity=song&limit={MAX_TRACKS}&country={country}"
            ))
            .await?;
        let results = &v["results"];
        let album = results
            .as_array()
            .and_then(|r| r.iter().find(|x| x["wrapperType"] == "collection"))
            .ok_or(NotFound)?;
        let tracks = songs(results);
        let l = AppleList {
            kind: PlaylistKind::Album,
            name: text(&album["collectionName"]).unwrap_or_else(|| "Apple Music album".into()),
            url: text(&album["collectionViewUrl"])
                .map(|u| without_tracking(&u))
                .unwrap_or_else(|| format!("https://music.apple.com/{country}/album/{id}")),
            artwork_url: artwork(&album["artworkUrl100"]),
            author: text(&album["artistName"]),
            total: album["trackCount"]
                .as_u64()
                .unwrap_or(0)
                .max(tracks.len() as u64),
            tracks,
        };
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::List(l.clone()));
        }
        Ok(l)
    }

    /// An artist's songs (as LavaSrc names it: `<name>'s Top Tracks`).
    pub async fn artist(&self, id: &str, country: &str) -> Result<AppleList, AppleError> {
        let key = format!("s:{country}:{id}");
        if let Some(Cached::List(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let v = self
            .get(&format!(
                "/lookup?id={id}&entity=song&limit={ARTIST_LIMIT}&country={country}"
            ))
            .await?;
        let results = &v["results"];
        let artist = results
            .as_array()
            .and_then(|r| r.iter().find(|x| x["wrapperType"] == "artist"))
            .ok_or(NotFound)?;
        let name = text(&artist["artistName"]).ok_or(NotFound)?;
        let tracks = songs(results);
        let l = AppleList {
            kind: PlaylistKind::Artist,
            name: format!("{name}'s Top Tracks"),
            url: text(&artist["artistLinkUrl"])
                .map(|u| without_tracking(&u))
                .unwrap_or_else(|| format!("https://music.apple.com/{country}/artist/{id}")),
            artwork_url: tracks.first().and_then(|t| t.artwork_url.clone()),
            author: Some(name),
            total: tracks.len() as u64,
            tracks,
        };
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::List(l.clone()));
        }
        Ok(l)
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The cover at 600×600 instead of the 100×100 the API names.
fn artwork(v: &Value) -> Option<String> {
    text(v).map(|u| u.replace("/100x100bb.", "/600x600bb."))
}

/// A store link without the `uo=` tracking parameter the API adds.
fn without_tracking(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| !kv.starts_with("uo="))
        .collect();
    if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

/// The songs among the results (other entries are the album or artist, music videos…).
fn songs(results: &Value) -> Vec<AppleTrack> {
    results
        .as_array()
        .map(|r| {
            r.iter()
                .filter(|x| x["wrapperType"] == "track" && x["kind"] == "song")
                .filter_map(|x| {
                    let id = x["trackId"].as_u64()?.to_string();
                    Some(AppleTrack {
                        id,
                        title: text(&x["trackName"])?,
                        author: text(&x["artistName"]).unwrap_or_else(|| "Unknown artist".into()),
                        duration_ms: x["trackTimeMillis"].as_u64().unwrap_or(0),
                        artwork_url: artwork(&x["artworkUrl100"]),
                    })
                })
                .take(MAX_TRACKS)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeTransport;
    use serde_json::json;

    fn song(id: u64, name: &str) -> Value {
        json!({"wrapperType": "track", "kind": "song", "trackId": id, "trackName": name,
               "artistName": "Tarkan", "collectionName": "Karma", "trackTimeMillis": 233639,
               "artworkUrl100": "https://is1-ssl.mzstatic.com/image/x/cover.jpg/100x100bb.jpg"})
    }

    #[test]
    fn identifiers() {
        let song = |id: &str, c: &str| {
            Some(Target::Song {
                id: id.into(),
                country: c.into(),
            })
        };
        assert_eq!(
            identify("amsearch: kuzu kuzu"),
            Some(Target::Search("kuzu kuzu".into()))
        );
        assert_eq!(
            identify("https://music.apple.com/tr/album/kuzu-kuzu/499333901?i=499334149&uo=4"),
            song("499334149", "tr")
        );
        assert_eq!(
            identify("https://music.apple.com/us/song/kuzu-kuzu/499334149"),
            song("499334149", "us")
        );
        assert_eq!(
            identify("music.apple.com/song/499334149"),
            song("499334149", "us")
        );
        assert_eq!(
            identify("https://music.apple.com/tr/album/karma/499333901"),
            Some(Target::Album {
                id: "499333901".into(),
                country: "tr".into()
            })
        );
        assert_eq!(
            identify("https://music.apple.com/tr/artist/tarkan/102640"),
            Some(Target::Artist {
                id: "102640".into(),
                country: "tr".into()
            })
        );
        assert_eq!(
            identify("https://itunes.apple.com/us/album/karma/id499333901"),
            Some(Target::Album {
                id: "499333901".into(),
                country: "us".into()
            })
        );
        assert_eq!(
            identify(
                "https://music.apple.com/tr/playlist/todays-hits/pl.f4d106fed2bd41149aaacabb233eb5eb"
            ),
            Some(Target::Playlist)
        );
        assert_eq!(identify("https://music.apple.com/tr/browse"), None);
        assert_eq!(
            identify("https://evil.example/music.apple.com/song/1"),
            None
        );
        assert_eq!(identify("https://www.youtube.com/watch?v=x"), None);
    }

    #[tokio::test]
    async fn song_album_artist_and_search() {
        let t = Arc::new(FakeTransport::new());
        t.add(
            &format!("{API}/lookup?id=499334149&country=tr"),
            200,
            &json!({"resultCount": 1, "results": [song(499334149, "Kuzu Kuzu")]}).to_string(),
        );
        t.add(
            &format!("{API}/lookup?id=499333901&entity=song"),
            200,
            &json!({"resultCount": 3, "results": [
                {"wrapperType": "collection", "collectionName": "Karma", "artistName": "Tarkan",
                 "collectionViewUrl": "https://music.apple.com/tr/album/karma/499333901?uo=4",
                 "artworkUrl100": "https://x/cover.jpg/100x100bb.jpg", "trackCount": 13},
                song(1, "Aşk"), song(2, "Ay")]})
            .to_string(),
        );
        t.add(
            &format!("{API}/lookup?id=102640&entity=song"),
            200,
            &json!({"results": [{"wrapperType": "artist", "artistName": "Tarkan",
                "artistLinkUrl": "https://music.apple.com/tr/artist/tarkan/102640?uo=4"},
                song(3, "Yolla")]})
            .to_string(),
        );
        t.add(
            &format!("{API}/search?term=kuzu"),
            200,
            &json!({"results": [song(499334149, "Kuzu Kuzu"),
                {"wrapperType": "track", "kind": "music-video", "trackId": 9, "trackName": "MV"}]})
            .to_string(),
        );
        t.add(
            &format!("{API}/lookup?id=7"),
            200,
            r#"{"resultCount":0,"results":[]}"#,
        );
        let a = AppleMusic::new(t.clone()).with_cache(Duration::from_secs(60));
        let s = a.song("499334149", "tr").await.unwrap();
        assert_eq!(
            (s.title.as_str(), s.author.as_str()),
            ("Kuzu Kuzu", "Tarkan")
        );
        assert_eq!(s.duration_ms, 233639);
        assert!(
            s.artwork_url
                .as_deref()
                .unwrap()
                .ends_with("/600x600bb.jpg")
        );
        assert_eq!(s.match_query().id, "applemusic:499334149");
        let l = a.album("499333901", "tr").await.unwrap();
        assert_eq!((l.name.as_str(), l.tracks.len(), l.total), ("Karma", 2, 13));
        assert_eq!(l.url, "https://music.apple.com/tr/album/karma/499333901");
        let l = a.artist("102640", "tr").await.unwrap();
        assert_eq!(l.name, "Tarkan's Top Tracks");
        assert_eq!(l.tracks[0].title, "Yolla");
        let v = a.search("kuzu").await.unwrap();
        assert_eq!(v.len(), 1, "music videos are left out");
        assert_eq!(a.song("7", "us").await, Err(AppleError::NotFound));
        // Cached: no second request.
        let before = t.history().len();
        a.song("499334149", "tr").await.unwrap();
        assert_eq!(t.history().len(), before);
    }

    #[tokio::test]
    async fn rate_limit_is_a_clear_error() {
        let t = Arc::new(FakeTransport::new());
        t.add(&format!("{API}/lookup"), 403, "");
        let e = AppleMusic::new(t).song("1", "us").await.unwrap_err();
        assert!(e.to_string().contains("try again in a minute"), "{e}");
    }
}
