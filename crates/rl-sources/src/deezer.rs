//! Deezer metadata, played through a matched YouTube video (like the Spotify source).
//!
//! LavaSrc plays Deezer's own audio by decrypting it with a "master decryption key"; we do not:
//! that is getting around the protection. Deezer is only read for what a track is, through its
//! public API (`api.deezer.com`, no key), and the audio comes from YouTube, matched by ISRC first,
//! then by title and artist ([`crate::matching`]).
//!
//! - `dzsearch:<text>`: track search; `dzisrc:<ISRC>`: the track with that ISRC.
//! - `deezer.com/[xx/](track|album|playlist|artist)/<id>` links; `deezer.page.link` and
//!   `link.deezer.com` short links (followed only to deezer.com).
//! - Album and playlist tracks are read from `/album|playlist/<id>/tracks`, page by page with
//!   `index=` up to the total Deezer reports (the object's own list stops at 25 / 400 tracks and
//!   has no `next`; measured). Those pages carry the ISRC.
//! - A track code without an ISRC (an older one) gets it from Deezer before matching.
//! - `deezer.page.link` was Firebase Dynamic Links, which Google shut down in 2025; old links of
//!   it now answer 404. `link.deezer.com` answers with a redirect (measured).
//!
//! Deezer allows about 50 requests per 5 s per address; results are cached for a while, and a
//! "quota exceeded" answer is retried once after a short wait.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tracing::warn;

use crate::cache::TtlCache;
use crate::encoding::percent_encode;
use crate::parse::PlaylistKind;
use crate::transport::Transport;

pub const API: &str = "https://api.deezer.com/2.0";
/// Tracks in a search result.
const SEARCH_LIMIT: usize = 10;
/// Most tracks read from an album or playlist.
pub const MAX_TRACKS: usize = 1000;
/// Tracks per page when reading a list.
const PAGE: usize = 100;
/// Short links followed at most this many times.
const MAX_REDIRECTS: usize = 3;
/// Wait before retrying after Deezer's "quota exceeded".
const QUOTA_WAIT: Duration = Duration::from_millis(1200);
const CACHE_LIMIT: usize = 512;

/// A Deezer track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeezerTrack {
    /// Numeric Deezer id (Lavalink `identifier`).
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    /// Missing for album tracks (read when playing).
    pub isrc: Option<String>,
    pub artwork_url: Option<String>,
}

impl DeezerTrack {
    /// `https://www.deezer.com/track/<id>` (Lavalink `uri`).
    pub fn url(&self) -> String {
        format!("https://www.deezer.com/track/{}", self.id)
    }

    /// What to match on YouTube, under the track's [`match_key`].
    pub fn match_query(&self) -> crate::SpotifyTrack {
        match_query(
            &self.id,
            &self.title,
            &self.author,
            self.duration_ms,
            self.isrc.clone(),
        )
    }
}

/// The key of a Deezer track in the shared Spotify/Deezer match cache (`deezer:<id>`; Spotify
/// ids never contain `:`). Loading, preparing the next track and playing must use the same one.
pub fn match_key(id: &str) -> String {
    format!("{MATCH_PREFIX}{id}")
}

/// The prefix of [`match_key`].
pub const MATCH_PREFIX: &str = "deezer:";

/// A match query for a Deezer track (the matcher's track type is Spotify's).
pub fn match_query(
    id: &str,
    title: &str,
    author: &str,
    duration_ms: u64,
    isrc: Option<String>,
) -> crate::SpotifyTrack {
    crate::SpotifyTrack {
        id: match_key(id),
        title: title.to_owned(),
        author: author.to_owned(),
        duration_ms,
        isrc,
        artwork_url: None,
    }
}

/// Album, playlist or an artist's top tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeezerPlaylist {
    pub kind: PlaylistKind,
    pub name: String,
    pub url: String,
    pub artwork_url: Option<String>,
    pub author: Option<String>,
    /// Tracks Deezer reports (may be more than `tracks` because of the limit).
    pub total: u64,
    pub tracks: Vec<DeezerTrack>,
}

/// What a Deezer identifier points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Search(String),
    Isrc(String),
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
    /// A short link, resolved by following its redirect.
    Short(String),
}

/// If the identifier belongs to Deezer, what it is.
pub fn identify(identifier: &str) -> Option<Target> {
    let t = identifier.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("dzsearch:") {
        return Some(Target::Search(t["dzsearch:".len()..].trim().to_owned()));
    }
    if lower.starts_with("dzisrc:") {
        return Some(Target::Isrc(
            t["dzisrc:".len()..].trim().to_ascii_uppercase(),
        ));
    }
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let original = &t[t.len() - rest.len()..];
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let opath = &original[original.len() - path.len()..];
    match host {
        "deezer.page.link" | "link.deezer.com" => {
            let p = opath.split(['?', '#']).next().unwrap_or("");
            (!p.is_empty()).then(|| Target::Short(format!("https://{host}/{p}")))
        }
        "deezer.com" | "www.deezer.com" => {
            let mut parts = path
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .split('/')
                .filter(|s| !s.is_empty());
            let mut kind = parts.next()?;
            if kind.len() == 2 {
                kind = parts.next()?; // language prefix: /tr/track/…
            }
            let id = parts.next()?;
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let id = id.to_owned();
            match kind {
                "track" => Some(Target::Track(id)),
                "album" => Some(Target::Album(id)),
                "playlist" => Some(Target::Playlist(id)),
                "artist" => Some(Target::Artist(id)),
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeezerError {
    NotFound,
    Other(String),
}

impl fmt::Display for DeezerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeezerError::NotFound => f.write_str("not found on Deezer"),
            DeezerError::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for DeezerError {}

use DeezerError::{NotFound, Other};

#[derive(Clone)]
enum Cached {
    Track(DeezerTrack),
    Tracks(Vec<DeezerTrack>),
    Playlist(DeezerPlaylist),
}

pub struct Deezer {
    transport: Arc<dyn Transport>,
    cache: TtlCache<Cached>,
}

impl fmt::Debug for Deezer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Deezer")
    }
}

impl Deezer {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Deezer {
            transport,
            cache: TtlCache::new(CACHE_LIMIT),
        }
    }

    /// Keeps successful results for `ttl`.
    pub fn with_cache(mut self, ttl: Duration) -> Self {
        self.cache.set_ttl(ttl);
        self
    }

    /// A GET on the public API (`path` after `/2.0`). Deezer answers errors with 200 and an
    /// `error` object: "no data" is [`NotFound`], "quota" is retried once.
    async fn get(&self, path: &str) -> Result<Value, DeezerError> {
        let url = format!("{API}{path}");
        for attempt in 0..2 {
            let r = self
                .transport
                .request(false, &url, &[("accept", "application/json")], None)
                .await
                .map_err(|e| Other(format!("Deezer request failed: {e}")))?;
            if r.status == 404 {
                return Err(NotFound);
            }
            if !(200..300).contains(&r.status) {
                if r.status >= 500 && attempt == 0 {
                    tokio::time::sleep(QUOTA_WAIT).await;
                    continue;
                }
                return Err(Other(format!("Deezer API HTTP {}", r.status)));
            }
            let v: Value = serde_json::from_slice(&r.body)
                .map_err(|_| Other("Deezer API answered something that is not JSON".into()))?;
            let Some(e) = v.get("error") else {
                return Ok(v);
            };
            let code = e["code"].as_u64().unwrap_or(0);
            match code {
                800 => return Err(NotFound),
                4 if attempt == 0 => {
                    warn!("Deezer quota exceeded; retrying");
                    tokio::time::sleep(QUOTA_WAIT).await;
                }
                _ => {
                    let msg = e["message"].as_str().unwrap_or("error");
                    return Err(Other(format!("Deezer API error {code}: {msg}")));
                }
            }
        }
        Err(Other("Deezer quota exceeded, try again in a moment".into()))
    }

    /// `dzsearch:`: at most [`SEARCH_LIMIT`] tracks.
    pub async fn search(&self, query: &str) -> Result<Vec<DeezerTrack>, DeezerError> {
        let key = format!("q:{query}");
        if let Some(Cached::Tracks(v)) = self.cache.get(&key) {
            return Ok(v);
        }
        let v = self
            .get(&format!(
                "/search?q={}&limit={SEARCH_LIMIT}",
                percent_encode(query)
            ))
            .await?;
        let tracks = track_list(&v["data"], None);
        self.cache.put(key, Cached::Tracks(tracks.clone()));
        Ok(tracks)
    }

    pub async fn track(&self, id: &str) -> Result<DeezerTrack, DeezerError> {
        let key = format!("t:{id}");
        if let Some(Cached::Track(t)) = self.cache.get(&key) {
            return Ok(t);
        }
        let v = self.get(&format!("/track/{id}")).await?;
        let t = parse_track(&v, None).ok_or(NotFound)?;
        self.cache.put(key, Cached::Track(t.clone()));
        Ok(t)
    }

    /// `dzisrc:`: the track with this ISRC.
    pub async fn track_by_isrc(&self, isrc: &str) -> Result<DeezerTrack, DeezerError> {
        if isrc.is_empty() || !isrc.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(NotFound);
        }
        self.track(&format!("isrc:{isrc}")).await
    }

    /// The ISRC of a track (album tracks come without one).
    pub async fn isrc(&self, id: &str) -> Option<String> {
        self.track(id).await.ok().and_then(|t| t.isrc)
    }

    pub async fn album(&self, id: &str) -> Result<DeezerPlaylist, DeezerError> {
        let key = format!("a:{id}");
        if let Some(Cached::Playlist(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let v = self.get(&format!("/album/{id}")).await?;
        if v["id"].is_null() {
            return Err(NotFound);
        }
        let artwork = text(&v["cover_xl"]).or_else(|| text(&v["cover_big"]));
        let total = v["nb_tracks"].as_u64().unwrap_or(0);
        let tracks = self.pages("album", id, total, artwork.as_deref()).await?;
        let l = DeezerPlaylist {
            kind: PlaylistKind::Album,
            name: text(&v["title"]).unwrap_or_else(|| "Deezer album".into()),
            url: text(&v["link"]).unwrap_or_else(|| format!("https://www.deezer.com/album/{id}")),
            artwork_url: artwork,
            author: text(&v["artist"]["name"]),
            total: total.max(tracks.len() as u64),
            tracks,
        };
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::Playlist(l.clone()));
        }
        Ok(l)
    }

    pub async fn playlist(&self, id: &str) -> Result<DeezerPlaylist, DeezerError> {
        let key = format!("p:{id}");
        if let Some(Cached::Playlist(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let v = self.get(&format!("/playlist/{id}")).await?;
        if v["id"].is_null() {
            return Err(NotFound);
        }
        let total = v["nb_tracks"].as_u64().unwrap_or(0);
        let tracks = self.pages("playlist", id, total, None).await?;
        let l = DeezerPlaylist {
            kind: PlaylistKind::Playlist,
            name: text(&v["title"]).unwrap_or_else(|| "Deezer playlist".into()),
            url: text(&v["link"])
                .unwrap_or_else(|| format!("https://www.deezer.com/playlist/{id}")),
            artwork_url: text(&v["picture_xl"]).or_else(|| text(&v["picture_big"])),
            author: text(&v["creator"]["name"]),
            total: total.max(tracks.len() as u64),
            tracks,
        };
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::Playlist(l.clone()));
        }
        Ok(l)
    }

    /// `/<kind>/<id>/tracks`, [`PAGE`] at a time by `index`, until `total` (or [`MAX_TRACKS`],
    /// or an empty page). The first page failing is an error; a later one keeps what was read.
    async fn pages(
        &self,
        kind: &str,
        id: &str,
        total: u64,
        artwork: Option<&str>,
    ) -> Result<Vec<DeezerTrack>, DeezerError> {
        let want = (total as usize).clamp(1, MAX_TRACKS);
        let mut tracks: Vec<DeezerTrack> = Vec::new();
        let mut index = 0usize;
        while index < want {
            let page = match self
                .get(&format!("/{kind}/{id}/tracks?index={index}&limit={PAGE}"))
                .await
            {
                Ok(v) => v,
                Err(e) if index == 0 => return Err(e),
                Err(e) => {
                    warn!(
                        "Deezer {kind} page failed ({e}); keeping {} tracks",
                        tracks.len()
                    );
                    break;
                }
            };
            let items = page["data"].as_array().map_or(0, Vec::len);
            if items == 0 {
                break;
            }
            tracks.extend(track_list(&page["data"], artwork));
            index += items;
        }
        tracks.truncate(MAX_TRACKS);
        Ok(tracks)
    }

    /// The artist's top tracks (LavaSrc: `<name>'s Top Tracks`).
    pub async fn artist(&self, id: &str) -> Result<DeezerPlaylist, DeezerError> {
        let key = format!("s:{id}");
        if let Some(Cached::Playlist(l)) = self.cache.get(&key) {
            return Ok(l);
        }
        let a = self.get(&format!("/artist/{id}")).await?;
        let name = text(&a["name"]).ok_or(NotFound)?;
        let top = self.get(&format!("/artist/{id}/top?limit=10")).await?;
        let tracks = track_list(&top["data"], None);
        let l = DeezerPlaylist {
            kind: PlaylistKind::Artist,
            name: format!("{name}'s Top Tracks"),
            url: text(&a["link"]).unwrap_or_else(|| format!("https://www.deezer.com/artist/{id}")),
            artwork_url: text(&a["picture_xl"]).or_else(|| text(&a["picture_big"])),
            author: Some(name),
            total: tracks.len() as u64,
            tracks,
        };
        if !l.tracks.is_empty() {
            self.cache.put(key, Cached::Playlist(l.clone()));
        }
        Ok(l)
    }

    /// The deezer.com url a short link leads to (only followed to deezer.com).
    pub async fn resolve_short(&self, url: &str) -> Result<Target, DeezerError> {
        let mut url = url.to_owned();
        for _ in 0..MAX_REDIRECTS {
            let r = self
                .transport
                .request(false, &url, &[], None)
                .await
                .map_err(|e| Other(format!("Deezer short link: {e}")))?;
            let Some(next) = r.location.filter(|_| (300..400).contains(&r.status)) else {
                return Err(NotFound);
            };
            match identify(&next) {
                Some(Target::Short(s)) => url = s,
                Some(t) => return Ok(t),
                None => return Err(NotFound),
            }
        }
        Err(NotFound)
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A track object; `album_art` for album pages, whose tracks carry no album.
fn parse_track(v: &Value, album_art: Option<&str>) -> Option<DeezerTrack> {
    if v["type"].as_str().is_some_and(|t| t != "track") {
        return None;
    }
    let id = match &v["id"] {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    Some(DeezerTrack {
        id,
        title: text(&v["title"])?,
        author: text(&v["artist"]["name"]).unwrap_or_else(|| "Unknown artist".into()),
        duration_ms: v["duration"].as_u64().unwrap_or(0) * 1000,
        isrc: text(&v["isrc"]),
        artwork_url: text(&v["album"]["cover_xl"])
            .or_else(|| text(&v["album"]["cover_big"]))
            .or_else(|| album_art.map(str::to_owned)),
    })
}

fn track_list(v: &Value, album_art: Option<&str>) -> Vec<DeezerTrack> {
    v.as_array()
        .map(|a| a.iter().filter_map(|t| parse_track(t, album_art)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeTransport;
    use serde_json::json;

    fn track(id: u64, isrc: Option<&str>) -> Value {
        json!({"id": id, "type": "track", "title": format!("Song {id}"), "duration": 200,
               "isrc": isrc, "artist": {"name": "Artist"},
               "album": {"cover_xl": "https://cdn-images.dzcdn.net/x.jpg"}})
    }

    #[test]
    fn identifiers() {
        assert_eq!(
            identify("dzsearch: tarkan"),
            Some(Target::Search("tarkan".into()))
        );
        assert_eq!(
            identify("dzisrc:tr1290601394"),
            Some(Target::Isrc("TR1290601394".into()))
        );
        assert_eq!(
            identify("https://www.deezer.com/tr/track/3135556?utm=x"),
            Some(Target::Track("3135556".into()))
        );
        assert_eq!(
            identify("deezer.com/album/302127"),
            Some(Target::Album("302127".into()))
        );
        assert_eq!(
            identify("https://www.deezer.com/en/playlist/3155776842"),
            Some(Target::Playlist("3155776842".into()))
        );
        assert_eq!(
            identify("https://www.deezer.com/artist/27"),
            Some(Target::Artist("27".into()))
        );
        assert_eq!(
            identify("https://deezer.page.link/AbC12xYz"),
            Some(Target::Short("https://deezer.page.link/AbC12xYz".into()))
        );
        assert_eq!(identify("https://www.deezer.com/en/profile/123"), None);
        assert_eq!(identify("https://www.deezer.com/track/abc"), None);
        assert_eq!(identify("https://evil.example/deezer.com/track/1"), None);
    }

    #[tokio::test]
    async fn search_track_and_lists() {
        let t = Arc::new(FakeTransport::new());
        t.add(
            &format!("{API}/search?q=tarkan"),
            200,
            &json!({"data": [track(1, Some("TR1")), track(2, Some("TR2"))]}).to_string(),
        );
        t.add(
            &format!("{API}/track/1"),
            200,
            &track(1, Some("TR1")).to_string(),
        );
        t.add(
            &format!("{API}/track/9"),
            200,
            &json!({"error": {"type": "DataException", "message": "no data", "code": 800}})
                .to_string(),
        );
        // An album as Deezer gives it (measured): the object embeds a capped list with no
        // `next`; `/album/<id>/tracks` pages by `index`, its tracks carry an ISRC but no album.
        let page = |id: u64| json!({"id": id, "type": "track", "title": format!("A{id}"), "duration": 100, "isrc": format!("ISRC{id}"), "artist": {"name": "X"}});
        t.add(
            &format!("{API}/album/5"),
            200,
            &json!({"id": 5, "title": "Album", "link": "https://www.deezer.com/album/5",
                    "cover_xl": "https://cdn/a.jpg", "artist": {"name": "X"}, "nb_tracks": 3,
                    "tracks": {"data": [page(10)]}})
            .to_string(),
        );
        t.add(
            &format!("{API}/album/5/tracks?index=0&"),
            200,
            &json!({"data": [page(10), page(11)], "total": 3,
                    "next": "https://api.deezer.com/album/5/tracks?limit=2&index=2"})
            .to_string(),
        );
        t.add(
            &format!("{API}/album/5/tracks?index=2&"),
            200,
            &json!({"data": [page(12)], "total": 3}).to_string(),
        );
        let d = Deezer::new(t.clone());
        let s = d.search("tarkan").await.unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].isrc.as_deref(), Some("TR1"));
        assert_eq!(s[0].duration_ms, 200_000);
        assert_eq!(
            d.track("1").await.unwrap().url(),
            "https://www.deezer.com/track/1"
        );
        assert_eq!(d.track("9").await, Err(NotFound));
        let a = d.album("5").await.unwrap();
        assert_eq!(
            a.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["10", "11", "12"]
        );
        assert_eq!(a.tracks[1].isrc.as_deref(), Some("ISRC11"));
        assert_eq!(a.total, 3);
        assert_eq!(
            a.tracks[2].artwork_url.as_deref(),
            Some("https://cdn/a.jpg")
        );
        assert_eq!(a.author.as_deref(), Some("X"));
        assert_eq!(d.isrc("1").await.as_deref(), Some("TR1"));
        // Paged by index with our page size, until the total.
        let pages: Vec<String> = t
            .history()
            .into_iter()
            .filter(|u| u.contains("/album/5/tracks"))
            .collect();
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert!(pages.iter().all(|u| u.contains("limit=100")));
    }

    #[tokio::test]
    async fn quota_is_retried_once_and_short_links() {
        let t = Arc::new(FakeTransport::new());
        t.sequence(
            &format!("{API}/track/1"),
            vec![
                (200, None, json!({"error": {"type": "Exception", "message": "Quota limit exceeded", "code": 4}}).to_string()),
                (200, None, track(1, Some("TR1")).to_string()),
            ],
        );
        t.redirect(
            "https://deezer.page.link/abc",
            302,
            "https://www.deezer.com/tr/album/302127",
        );
        t.redirect(
            "https://deezer.page.link/bad",
            302,
            "https://evil.example/x",
        );
        let d = Deezer::new(t);
        assert_eq!(d.track("1").await.unwrap().isrc.as_deref(), Some("TR1"));
        assert_eq!(
            d.resolve_short("https://deezer.page.link/abc").await,
            Ok(Target::Album("302127".into()))
        );
        assert_eq!(
            d.resolve_short("https://deezer.page.link/bad").await,
            Err(NotFound)
        );
    }

    /// A playlist past the 400 tracks the object embeds: every page is read by `index`.
    #[tokio::test]
    async fn long_playlist_is_read_to_the_end() {
        let t = Arc::new(FakeTransport::new());
        t.add(
            &format!("{API}/playlist/77"),
            200,
            &json!({"id": 77, "title": "Long", "nb_tracks": 250, "creator": {"name": "Me"},
                    "tracks": {"data": [track(0, Some("I0"))], "checksum": "x"}})
            .to_string(),
        );
        for start in [0u64, 100, 200] {
            let n = if start == 200 { 50 } else { 100 };
            let data: Vec<Value> = (start..start + n).map(|k| track(k, Some("I"))).collect();
            t.add(
                &format!("{API}/playlist/77/tracks?index={start}&"),
                200,
                &json!({"data": data, "total": 250}).to_string(),
            );
        }
        let l = Deezer::new(t.clone()).playlist("77").await.unwrap();
        assert_eq!(l.tracks.len(), 250);
        assert_eq!(l.tracks[249].id, "249");
        assert_eq!(l.author.as_deref(), Some("Me"));
        assert_eq!(
            t.history()
                .iter()
                .filter(|u| u.contains("/tracks?"))
                .count(),
            3
        );
    }

    /// `link.deezer.com` answers with a redirect (measured): to the page, or to its 404 page.
    #[tokio::test]
    async fn link_deezer_com_redirects() {
        let t = Arc::new(FakeTransport::new());
        t.redirect(
            "https://link.deezer.com/s/30good",
            302,
            "https://www.deezer.com/tr/track/3135556?host=0&utm_campaign=x",
        );
        t.redirect(
            "https://link.deezer.com/s/30bad",
            302,
            "https://www.deezer.com/deezer-links-404",
        );
        let d = Deezer::new(t);
        assert_eq!(
            d.resolve_short("https://link.deezer.com/s/30good").await,
            Ok(Target::Track("3135556".into()))
        );
        assert_eq!(
            d.resolve_short("https://link.deezer.com/s/30bad").await,
            Err(NotFound)
        );
        assert_eq!(match_key("12"), "deezer:12");
    }
}
