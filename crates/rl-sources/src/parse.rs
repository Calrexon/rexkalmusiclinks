//! Source-independent structures from Spotify Web API JSON. Pure functions only: tested with the
//! examples under `tests/data/`, written after the formats in the Spotify documentation.
//!
//! Robustness: Spotify fields can change over time (e.g. `items` instead of `tracks` on the
//! playlist page, `item` instead of `track` in an entry); both are read. Unreadable entries
//! (local file, episode, deleted track = `null`) are silently skipped.

use serde_json::Value;

/// Spotify track; the counterpart of LavaSrc's `AudioTrackInfo` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyTrack {
    /// Spotify track id (Lavalink `identifier`).
    pub id: String,
    pub title: String,
    /// Artists joined with `", "` (like LavaSrc).
    pub author: String,
    pub duration_ms: u64,
    pub isrc: Option<String>,
    /// Largest image of the album.
    pub artwork_url: Option<String>,
}

impl SpotifyTrack {
    /// `https://open.spotify.com/track/<id>` (Lavalink `uri`).
    pub fn url(&self) -> String {
        format!("https://open.spotify.com/track/{}", self.id)
    }
}

/// Kind of the `playlist` load (LavaSrc `pluginInfo.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistKind {
    Album,
    Playlist,
    Artist,
}

impl PlaylistKind {
    pub fn name(self) -> &'static str {
        match self {
            PlaylistKind::Album => "album",
            PlaylistKind::Playlist => "playlist",
            PlaylistKind::Artist => "artist",
        }
    }

    /// `open.spotify.com/<segment>/<id>`.
    pub fn url_segment(self) -> &'static str {
        match self {
            PlaylistKind::Album => "album",
            PlaylistKind::Playlist => "playlist",
            PlaylistKind::Artist => "artist",
        }
    }
}

/// Album, playlist or an artist's top tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyPlaylist {
    pub kind: PlaylistKind,
    pub name: String,
    /// `open.spotify.com` url (`pluginInfo.url`).
    pub url: String,
    pub artwork_url: Option<String>,
    /// Album artists / playlist owner / artist (`pluginInfo.author`).
    pub author: Option<String>,
    /// Total tracks reported by Spotify (`pluginInfo.totalTracks`); may be more than `tracks`
    /// because of the limit.
    pub total: u64,
    pub tracks: Vec<SpotifyTrack>,
    /// Id of the playlist owner (`spotify`: editorial/algorithmic).
    pub owner: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned).filter(|s| !s.is_empty())
}

/// Largest image in an `images` array (width × height; the first if there are no sizes).
pub fn largest_image(images: &Value) -> Option<String> {
    let array = images.as_array()?;
    array
        .iter()
        .filter_map(|g| Some((text(&g["url"])?, g)))
        .enumerate()
        .max_by_key(|(index, (_, g))| {
            let area = g["width"].as_u64().unwrap_or(0) * g["height"].as_u64().unwrap_or(0);
            // On a tie, the earlier one wins.
            (area, std::cmp::Reverse(*index))
        })
        .map(|(_, (url, _))| url)
}

/// `artists[].name`, with `", "`.
fn artists(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s["name"].as_str())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// Track object (full or simplified). `album_artwork`: simplified album tracks have no `album`
/// field, the artwork is given from the album.
pub fn parse_track(v: &Value, album_artwork: Option<&str>) -> Option<SpotifyTrack> {
    if v["is_local"].as_bool() == Some(true) {
        return None;
    }
    if let Some(kind) = v["type"].as_str()
        && kind != "track"
    {
        return None;
    }
    let id = text(&v["id"]).filter(|k| crate::identifier::is_valid_id(k))?;
    let title = text(&v["name"])?;
    Some(SpotifyTrack {
        id,
        title,
        author: artists(&v["artists"]),
        duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
        isrc: text(&v["external_ids"]["isrc"]).map(|s| s.to_ascii_uppercase()),
        artwork_url: largest_image(&v["album"]["images"])
            .or_else(|| album_artwork.map(str::to_owned)),
    })
}

/// Access token: `(token, expires_in s)`.
///
/// Client credentials: `access_token` + `expires_in`. A custom/anonymous endpoint (like the web
/// player): `accessToken` + `accessTokenExpirationTimestampMs` (or `expiresAt`), milliseconds
/// since the epoch.
pub fn parse_token(v: &Value) -> Result<(String, u64), String> {
    if let Some(token) = text(&v["access_token"]) {
        return Ok((token, v["expires_in"].as_u64().unwrap_or(3600)));
    }
    let token = text(&v["accessToken"]).ok_or("no access token in Spotify token response")?;
    let expires_ms = v["accessTokenExpirationTimestampMs"]
        .as_u64()
        .or_else(|| v["expiresAt"].as_u64());
    let secs = expires_ms
        .and_then(|ms| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis() as u64;
            Some(ms.saturating_sub(now) / 1000)
        })
        .or_else(|| v["expires_in"].as_u64())
        .unwrap_or(3600);
    Ok((token, secs))
}

/// `GET /v1/search?type=track`.
pub fn parse_search(v: &Value) -> Vec<SpotifyTrack> {
    v["tracks"]["items"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| parse_track(p, None)).collect())
        .unwrap_or_default()
}

/// Pathfinder `searchDesktop` tracks (`data.searchV2.tracksV2.items[*].item.data`).
pub fn parse_web_search(v: &Value) -> Vec<SpotifyTrack> {
    v["data"]["searchV2"]["tracksV2"]["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|i| {
                    let t = &i["item"]["data"];
                    if t["__typename"].as_str() != Some("Track")
                        || t["trackMediaType"].as_str() == Some("MIX")
                    {
                        return None;
                    }
                    let id = text(&t["id"]).filter(|k| crate::identifier::is_valid_id(k))?;
                    let title = text(&t["name"])?;
                    let author = t["artists"]["items"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| text(&x["profile"]["name"]))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    Some(SpotifyTrack {
                        id,
                        title,
                        author,
                        duration_ms: t["duration"]["totalMilliseconds"].as_u64().unwrap_or(0),
                        isrc: None,
                        artwork_url: largest_image(&t["albumOfTrack"]["coverArt"]["sources"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Paged track array (`paging object`): album tracks (entry = track) or playlist tracks
/// (entry = `{track}` / `{item}`). Returns: tracks and the `next` url.
pub fn parse_page(v: &Value, album_artwork: Option<&str>) -> (Vec<SpotifyTrack>, Option<String>) {
    let tracks = v["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|o| {
                    let p = if o.get("track").is_some() {
                        &o["track"]
                    } else if o.get("item").is_some() {
                        &o["item"]
                    } else {
                        o
                    };
                    if o["is_local"].as_bool() == Some(true) {
                        return None;
                    }
                    parse_track(p, album_artwork)
                })
                .collect()
        })
        .unwrap_or_default();
    (tracks, text(&v["next"]))
}

/// The playlist's metadata (`name`, `artwork_url`, …; `tracks` empty), the first page and `next`.
pub fn parse_playlist(v: &Value) -> Option<(SpotifyPlaylist, Vec<SpotifyTrack>, Option<String>)> {
    let id = text(&v["id"])?;
    let page = if v["tracks"].is_object() {
        &v["tracks"]
    } else {
        &v["items"]
    };
    let (tracks, next) = parse_page(page, None);
    let playlist = SpotifyPlaylist {
        kind: PlaylistKind::Playlist,
        name: text(&v["name"]).unwrap_or_else(|| "Spotify playlist".into()),
        url: text(&v["external_urls"]["spotify"])
            .unwrap_or_else(|| format!("https://open.spotify.com/playlist/{id}")),
        artwork_url: largest_image(&v["images"]),
        author: text(&v["owner"]["display_name"]).or_else(|| text(&v["owner"]["id"])),
        total: page["total"].as_u64().unwrap_or(tracks.len() as u64),
        tracks: Vec::new(),
        owner: text(&v["owner"]["id"]),
    };
    Some((playlist, tracks, next))
}

/// The album's metadata, the first page (artwork from the album) and `next`.
pub fn parse_album(v: &Value) -> Option<(SpotifyPlaylist, Vec<SpotifyTrack>, Option<String>)> {
    let id = text(&v["id"])?;
    let artwork_url = largest_image(&v["images"]);
    let (tracks, next) = parse_page(&v["tracks"], artwork_url.as_deref());
    let author = Some(artists(&v["artists"])).filter(|s| !s.is_empty());
    let playlist = SpotifyPlaylist {
        kind: PlaylistKind::Album,
        name: text(&v["name"]).unwrap_or_else(|| "Spotify album".into()),
        url: text(&v["external_urls"]["spotify"])
            .unwrap_or_else(|| format!("https://open.spotify.com/album/{id}")),
        artwork_url,
        author,
        total: v["total_tracks"]
            .as_u64()
            .or_else(|| v["tracks"]["total"].as_u64())
            .unwrap_or(tracks.len() as u64),
        tracks: Vec::new(),
        owner: None,
    };
    Some((playlist, tracks, next))
}

/// Artist object: `(name, artwork_url, url)`.
pub fn parse_artist(v: &Value) -> Option<(String, Option<String>, String)> {
    let id = text(&v["id"])?;
    Some((
        text(&v["name"])?,
        largest_image(&v["images"]),
        text(&v["external_urls"]["spotify"])
            .unwrap_or_else(|| format!("https://open.spotify.com/artist/{id}")),
    ))
}

/// `{"tracks": [track | null, …]}`: an artist's top tracks and the several-tracks response.
pub fn parse_track_array(v: &Value) -> Vec<SpotifyTrack> {
    v["tracks"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| parse_track(p, None)).collect())
        .unwrap_or_default()
}

/// The JSON of a public embed page (`open.spotify.com/embed/...`), from
/// `<script id="__NEXT_DATA__" type="application/json">…</script>`.
///
/// These pages carry the metadata and the track list without an account or a token, which is
/// what [`crate::spotify::Spotify`] reads when Spotify is on without credentials.
pub fn embed_json(html: &str) -> Option<Value> {
    let at = html.find("id=\"__NEXT_DATA__\"")?;
    let start = html[at..].find('>')? + at + 1;
    let end = html[start..].find("</script>")? + start;
    serde_json::from_str(html[start..end].trim()).ok()
}

/// `state.data.entity` of an embed page.
fn embed_entity(v: &Value) -> Option<&Value> {
    let e = &v["props"]["pageProps"]["state"]["data"]["entity"];
    e.as_object().map(|_| e)
}

/// Largest image of `visualIdentity.image` / `coverArt.sources` (embed pages).
fn embed_artwork(entity: &Value) -> Option<String> {
    for images in [
        &entity["visualIdentity"]["image"],
        &entity["coverArt"]["sources"],
    ] {
        let Some(array) = images.as_array() else {
            continue;
        };
        let url = array
            .iter()
            .filter_map(|g| Some((text(&g["url"])?, g)))
            .max_by_key(|(_, g)| {
                let w = g["maxWidth"].as_u64().or(g["width"].as_u64()).unwrap_or(0);
                let h = g["maxHeight"]
                    .as_u64()
                    .or(g["height"].as_u64())
                    .unwrap_or(0);
                w * h
            })
            .map(|(url, _)| url);
        if url.is_some() {
            return url;
        }
    }
    None
}

/// Track id of `spotify:track:<id>`.
fn embed_id(uri: &Value) -> Option<String> {
    let id = text(uri)?.rsplit(':').next()?.to_owned();
    crate::identifier::is_valid_id(&id).then_some(id)
}

/// A single track from an embed page (`/embed/track/<id>`).
pub fn parse_embed_track(v: &Value) -> Option<SpotifyTrack> {
    let e = embed_entity(v)?;
    let id = text(&e["id"]).or_else(|| embed_id(&e["uri"]))?;
    if !crate::identifier::is_valid_id(&id) {
        return None;
    }
    Some(SpotifyTrack {
        id,
        title: text(&e["title"]).or_else(|| text(&e["name"]))?,
        author: if e["artists"].is_array() {
            artists(&e["artists"])
        } else {
            text(&e["subtitle"]).unwrap_or_default()
        },
        duration_ms: e["duration"].as_u64().unwrap_or(0),
        // The embed page has no ISRC (YouTube matching falls back to title + artist).
        isrc: None,
        artwork_url: embed_artwork(e),
    })
}

/// An album, playlist or artist (top tracks) from an embed page. Playlists are cut at 50 tracks
/// by the embed page itself, so `total` is what was read.
pub fn parse_embed_list(v: &Value, kind: PlaylistKind, id: &str) -> Option<SpotifyPlaylist> {
    let e = embed_entity(v)?;
    let name = text(&e["title"]).or_else(|| text(&e["name"]))?;
    let artwork_url = embed_artwork(e);
    let author = text(&e["subtitle"]);
    let tracks: Vec<SpotifyTrack> = e["trackList"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(SpotifyTrack {
                        id: embed_id(&r["uri"])?,
                        title: text(&r["title"])?,
                        author: text(&r["subtitle"]).unwrap_or_default(),
                        duration_ms: r["duration"].as_u64().unwrap_or(0),
                        isrc: None,
                        artwork_url: artwork_url.clone(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(SpotifyPlaylist {
        kind,
        name,
        url: format!("https://open.spotify.com/{}/{}", kind.url_segment(), id),
        artwork_url,
        owner: author.as_ref().map(|a| a.to_ascii_lowercase()),
        author,
        total: tracks.len() as u64,
        tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn web_search_parses_pathfinder_tracks() {
        let v = json!({
            "data": { "searchV2": { "tracksV2": { "items": [
                { "item": { "data": {
                    "__typename": "Track", "trackMediaType": "AUDIO",
                    "id": "4PTG3Z6ehGkBFwjybzWkR8", "name": "Never Gonna Give You Up",
                    "artists": { "items": [
                        { "profile": { "name": "Rick Astley" } },
                        { "profile": { "name": "Others" } }
                    ] },
                    "duration": { "totalMilliseconds": 213573 },
                    "albumOfTrack": { "coverArt": { "sources": [
                        {"url": "small", "width": 64, "height": 64},
                        {"url": "big", "width": 640, "height": 640}
                    ]} }
                }}},
                { "item": { "data": { "__typename": "Mix", "id": "bad" } } }
            ]}}}
        });
        let tracks = parse_web_search(&v);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "4PTG3Z6ehGkBFwjybzWkR8");
        assert_eq!(tracks[0].title, "Never Gonna Give You Up");
        assert_eq!(tracks[0].author, "Rick Astley, Others");
        assert_eq!(tracks[0].duration_ms, 213573);
        assert_eq!(tracks[0].artwork_url.as_deref(), Some("big"));
    }

    #[test]
    fn largest_image_choice() {
        let g = json!([
            {"url": "k", "width": 64, "height": 64},
            {"url": "b", "width": 640, "height": 640},
            {"url": "o", "width": 300, "height": 300}
        ]);
        assert_eq!(largest_image(&g).as_deref(), Some("b"));
        // Without sizes (playlist covers often are): the first.
        let g = json!([{"url": "a", "width": null, "height": null}, {"url": "b"}]);
        assert_eq!(largest_image(&g).as_deref(), Some("a"));
        assert_eq!(largest_image(&json!([])), None);
        assert_eq!(largest_image(&Value::Null), None);
    }

    #[test]
    fn broken_entries_are_skipped() {
        assert!(parse_track(&json!({"id": "x", "name": "a", "is_local": true}), None).is_none());
        assert!(parse_track(&json!({"id": "x", "name": "a", "type": "episode"}), None).is_none());
        assert!(parse_track(&json!({"name": "no id"}), None).is_none());
        assert!(parse_track(&Value::Null, None).is_none());
        let p = parse_track(&json!({"id": "abc", "name": "Name"}), Some("artwork")).unwrap();
        assert_eq!(p.author, "");
        assert_eq!(p.duration_ms, 0);
        assert_eq!(p.isrc, None);
        assert_eq!(p.artwork_url.as_deref(), Some("artwork"));
        assert!(parse_token(&json!({"error": "invalid_client"})).is_err());
    }

    #[test]
    fn embed_page_json() {
        let html = "<html><body><script id=\"__NEXT_DATA__\" type=\"application/json\">\
                    {\"props\":{\"a\":1}}</script></body></html>";
        assert_eq!(embed_json(html).unwrap()["props"]["a"], 1);
        assert!(embed_json("<html></html>").is_none());
        assert!(embed_json("<script id=\"__NEXT_DATA__\">{oops</script>").is_none());
    }

    #[test]
    fn track_from_an_embed_page() {
        let v = json!({"props": {"pageProps": {"state": {"data": {"entity": {
            "type": "track",
            "name": "Never Gonna Give You Up",
            "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
            "id": "4uLU6hMCjMI75M1A2tKUQC",
            "artists": [{"name": "Rick Astley"}],
            "duration": 213573,
            "visualIdentity": {"image": [
                {"url": "small", "maxWidth": 64, "maxHeight": 64},
                {"url": "big", "maxWidth": 640, "maxHeight": 640}
            ]}
        }}}}}});
        let p = parse_embed_track(&v).unwrap();
        assert_eq!(p.id, "4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(p.title, "Never Gonna Give You Up");
        assert_eq!(p.author, "Rick Astley");
        assert_eq!(p.duration_ms, 213_573);
        assert_eq!(p.artwork_url.as_deref(), Some("big"));
        assert_eq!(p.isrc, None);
    }

    #[test]
    fn list_from_an_embed_page() {
        let v = json!({"props": {"pageProps": {"state": {"data": {"entity": {
            "type": "album",
            "name": "Whenever You Need Somebody",
            "title": "Whenever You Need Somebody",
            "subtitle": "Rick Astley",
            "coverArt": {"sources": [{"url": "cover"}]},
            "trackList": [
                {"uri": "spotify:track:4PTG3Z6ehGkBFwjybzWkR8", "title": "Never Gonna Give You Up", "subtitle": "Rick Astley", "duration": 213573},
                {"uri": "spotify:track:not-an-id!", "title": "bad id", "duration": 1},
                {"title": "no uri"},
                {"uri": "spotify:track:3X4r1d2VDYjgPYjAEjbEM7", "title": "Whenever You Need Somebody", "subtitle": "Rick Astley", "duration": 233666}
            ]
        }}}}}});
        let l = parse_embed_list(&v, PlaylistKind::Album, "6eUW0wxWtzkFdaEFsTJto6").unwrap();
        assert_eq!(l.name, "Whenever You Need Somebody");
        assert_eq!(l.kind, PlaylistKind::Album);
        assert_eq!(
            l.url,
            "https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6"
        );
        assert_eq!(l.author.as_deref(), Some("Rick Astley"));
        assert_eq!(l.owner.as_deref(), Some("rick astley"));
        assert_eq!(l.artwork_url.as_deref(), Some("cover"));
        assert_eq!(l.total, 2);
        assert_eq!(l.tracks[1].title, "Whenever You Need Somebody");
        assert_eq!(l.tracks[0].artwork_url.as_deref(), Some("cover"));
        assert!(parse_embed_list(&json!({"props": {}}), PlaylistKind::Playlist, "x").is_none());
    }

    #[test]
    fn token_from_a_custom_endpoint() {
        let (t, s) = parse_token(&json!({
            "accessToken": "anon",
            "accessTokenExpirationTimestampMs": u64::MAX,
            "isAnonymous": true
        }))
        .unwrap();
        assert_eq!(t, "anon");
        assert!(s > 0);
        let (t, s) = parse_token(&json!({"accessToken": "anon", "expires_in": 120})).unwrap();
        assert_eq!((t.as_str(), s), ("anon", 120));
        assert!(parse_token(&json!({"accessToken": "anon", "expiresAt": 0})).is_ok());
    }
}
