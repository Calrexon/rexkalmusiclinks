//! Spotify client end to end, with the fake transport. The JSON files under `data/` were written
//! by hand after the object formats in the Spotify Web API documentation (no real credentials
//! were used).

use std::sync::Arc;

use rl_sources::fake::FakeTransport;
use rl_sources::spotify::{API, TOKEN_URL};
use rl_sources::{PlaylistKind, Spotify, SpotifyError};

const TOKEN: &str = include_str!("data/token.json");
const TRACK: &str = include_str!("data/track.json");
const SEARCH: &str = include_str!("data/search.json");
const ALBUM: &str = include_str!("data/album.json");
const ALBUM2: &str = include_str!("data/album_page2.json");
const SEVERAL: &str = include_str!("data/several_tracks.json");
const PLAYLIST: &str = include_str!("data/playlist.json");
const PLAYLIST2: &str = include_str!("data/playlist_page2.json");
const ARTIST: &str = include_str!("data/artist.json");
const TOP_TRACKS: &str = include_str!("data/artist_top_tracks.json");

const SECRET: &str = "very-secret-key";

fn setup() -> (Arc<FakeTransport>, Spotify) {
    let t = Arc::new(FakeTransport::new());
    t.add(TOKEN_URL, 200, TOKEN);
    let s = Spotify::new(t.clone(), "client", SECRET, "tr");
    (t, s)
}

#[tokio::test]
async fn token_cache_and_auth_header() {
    let (t, s) = setup();
    t.add(&format!("{API}/tracks/4PTG3Z6ehGkBFwjybzWkR8"), 200, TRACK);
    let p = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap();
    let p2 = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap();
    assert_eq!(p, p2);
    assert_eq!(p.id, "4PTG3Z6ehGkBFwjybzWkR8");
    assert_eq!(p.title, "Never Gonna Give You Up");
    assert_eq!(p.author, "Rick Astley, Konuk");
    assert_eq!(p.duration_ms, 213_573);
    assert_eq!(p.isrc.as_deref(), Some("GBARL9300135"));
    assert_eq!(
        p.artwork_url.as_deref(),
        Some("https://i.scdn.co/image/buyuk640")
    );
    assert_eq!(
        p.url(),
        "https://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8"
    );
    let h = t.history();
    // A single token request, Basic base64("client:very-secret-key").
    assert_eq!(h.iter().filter(|s| s.starts_with("POST")).count(), 1);
    assert_eq!(
        h[0],
        format!("POST {TOKEN_URL} | Basic Y2xpZW50OnZlcnktc2VjcmV0LWtleQ==")
    );
    assert!(h[1].ends_with("| Bearer SAHTE-JETON-1"));
    assert_eq!(s.market(), "TR");
    // No secret key in the Debug output.
    let d = format!("{s:?}");
    assert!(!d.contains(SECRET) && !d.contains("Y2xpZW50") && !d.contains("SAHTE-JETON"));
}

#[tokio::test]
async fn web_search_without_credentials() {
    let t = Arc::new(FakeTransport::new());
    t.add(
        "https://open.spotify.com/api/server-time",
        200,
        r#"{"serverTime":1700000000}"#,
    );
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    t.add(
        "https://open.spotify.com/api/token?",
        200,
        &format!(
            r#"{{"accessToken":"ANON-TOKEN","accessTokenExpirationTimestampMs":{expires},"isAnonymous":true}}"#
        ),
    );
    t.add(
        "https://api-partner.spotify.com/pathfinder/v2/query",
        200,
        r#"{"data":{"searchV2":{"tracksV2":{"items":[{"item":{"data":{
            "__typename":"Track","trackMediaType":"AUDIO","id":"4PTG3Z6ehGkBFwjybzWkR8",
            "name":"Never Gonna Give You Up",
            "artists":{"items":[{"profile":{"name":"Rick Astley"}}]},
            "duration":{"totalMilliseconds":213573},
            "albumOfTrack":{"coverArt":{"sources":[{"url":"big","width":640,"height":640}]}}
        }}}]}}}}"#,
    );
    let s = Spotify::new_web(t.clone(), "US");
    let v = s.search("never gonna give you up").await.unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].id, "4PTG3Z6ehGkBFwjybzWkR8");
    assert_eq!(v[0].title, "Never Gonna Give You Up");
    assert_eq!(v[0].author, "Rick Astley");
    assert_eq!(v[0].duration_ms, 213_573);
    assert_eq!(v[0].artwork_url.as_deref(), Some("big"));
    let h = t.history();
    assert!(
        h.iter()
            .any(|r| r.starts_with("GET https://open.spotify.com/api/token?")
                && r.contains("totp=371599&totpServer=371599&totpVer=61"))
    );
    assert!(h.iter().any(|r| r.starts_with(
        "POST https://api-partner.spotify.com/pathfinder/v2/query | Bearer ANON-TOKEN"
    )));
}

#[tokio::test]
async fn web_search_falls_back_to_token_endpoint() {
    let t = Arc::new(FakeTransport::new());
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 3_600_000;
    // No rule for open.spotify.com: the anonymous web token fails with HTTP 404.
    t.add(
        "http://get.example/spotify/gettoken",
        200,
        &format!(
            r#"{{"accessToken":"FALLBACK-TOKEN","accessTokenExpirationTimestampMs":{expires}}}"#
        ),
    );
    t.add(
        "https://api-partner.spotify.com/pathfinder/v2/query",
        200,
        r#"{"data":{"searchV2":{"tracksV2":{"items":[]}}}}"#,
    );
    let s = Spotify::new_web(t.clone(), "US")
        .with_token_fallback("http://get.example/spotify/gettoken");
    let v = s.search("never gonna give you up").await.unwrap();
    assert!(v.is_empty());
    let h = t.history();
    assert!(
        h.iter()
            .any(|r| r.starts_with("GET http://get.example/spotify/gettoken"))
    );
    assert!(h.iter().any(|r| r.starts_with(
        "POST https://api-partner.spotify.com/pathfinder/v2/query | Bearer FALLBACK-TOKEN"
    )));
}

#[tokio::test]
async fn search() {
    let (t, s) = setup();
    t.add(&format!("{API}/search?"), 200, SEARCH);
    let v = s.search("tarkan şımarık").await.unwrap();
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].title, "Şımarık");
    assert_eq!(v[0].isrc.as_deref(), Some("TRA019700001"));
    assert_eq!(
        v[0].artwork_url.as_deref(),
        Some("https://i.scdn.co/image/olurum640")
    );
    assert_eq!(v[1].author, "Tarkan, Sezen Aksu");
    assert_eq!(v[1].isrc, None);
    assert_eq!(v[1].artwork_url, None);
    let request = t
        .history()
        .into_iter()
        .find(|g| g.contains("/search"))
        .unwrap();
    assert!(
        request.contains("q=tarkan%20%C5%9F%C4%B1mar%C4%B1k&type=track&limit=10&market=TR"),
        "{request}"
    );
}

#[tokio::test]
async fn album_pages_and_isrc_fill() {
    let (t, s) = setup();
    let a = "6eUW0wxWtzkFdaEFsTJto6";
    t.add(&format!("{API}/albums/{a}"), 200, ALBUM);
    t.add(&format!("{API}/albums/{a}/tracks?offset=2"), 200, ALBUM2);
    t.add(&format!("{API}/tracks?ids="), 200, SEVERAL);
    let l = s.album(a).await.unwrap();
    assert_eq!(l.kind, PlaylistKind::Album);
    assert_eq!(l.name, "Whenever You Need Somebody");
    assert_eq!(l.author.as_deref(), Some("Rick Astley"));
    assert_eq!(
        l.artwork_url.as_deref(),
        Some("https://i.scdn.co/image/album640")
    );
    assert_eq!(l.url, format!("https://open.spotify.com/album/{a}"));
    assert_eq!(l.total, 3);
    let k: Vec<_> = l.tracks.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        k,
        [
            "4PTG3Z6ehGkBFwjybzWkR8",
            "5Vcwkd7Gk8a1tfAqd0WAcN",
            "7xQAfvXzm3AkraOtGPWIZg"
        ]
    );
    // Artwork from the album; ISRC from the several-tracks endpoint (the middle returned `null`
    // → without ISRC).
    assert!(
        l.tracks
            .iter()
            .all(|p| p.artwork_url.as_deref() == Some("https://i.scdn.co/image/album640"))
    );
    let isrc: Vec<_> = l.tracks.iter().map(|p| p.isrc.as_deref()).collect();
    assert_eq!(isrc, [Some("GBARL9300135"), None, Some("GBARL8700003")]);
    let several = t
        .history()
        .into_iter()
        .find(|g| g.contains("/tracks?ids="))
        .unwrap();
    assert!(
        several
            .contains("ids=4PTG3Z6ehGkBFwjybzWkR8,5Vcwkd7Gk8a1tfAqd0WAcN,7xQAfvXzm3AkraOtGPWIZg")
    );
}

#[tokio::test]
async fn album_without_isrc_if_several_endpoint_closed() {
    let (t, s) = setup();
    let a = "6eUW0wxWtzkFdaEFsTJto6";
    t.add(&format!("{API}/albums/{a}"), 200, ALBUM);
    t.add(&format!("{API}/albums/{a}/tracks?offset=2"), 200, ALBUM2);
    t.add(
        &format!("{API}/tracks?ids="),
        403,
        r#"{"error":{"status":403,"message":"Forbidden"}}"#,
    );
    let l = s.album(a).await.unwrap();
    assert_eq!(l.tracks.len(), 3);
    assert!(l.tracks.iter().all(|p| p.isrc.is_none()));
}

#[tokio::test]
async fn playlist_pages_and_skipped() {
    let (t, s) = setup();
    let l = "3cEYpjA9oz9GiPac4AsH4n";
    t.add(&format!("{API}/playlists/{l}"), 200, PLAYLIST);
    t.add(
        &format!("{API}/playlists/{l}/tracks?offset=4"),
        200,
        PLAYLIST2,
    );
    let playlist = s.playlist(l).await.unwrap();
    assert_eq!(playlist.kind, PlaylistKind::Playlist);
    assert_eq!(playlist.name, "Yol Şarkıları");
    assert_eq!(playlist.author.as_deref(), Some("Mustafa"));
    assert_eq!(
        playlist.artwork_url.as_deref(),
        Some("https://mosaic.scdn.co/640/liste")
    );
    assert_eq!(playlist.total, 5);
    // null, local file and episode skipped.
    let k: Vec<_> = playlist.tracks.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(k, ["Şımarık", "Never Gonna Give You Up"]);
}

#[tokio::test]
async fn editorial_playlist() {
    let (t, s) = setup();
    // Spotify returns 404 for its own playlists.
    t.add(
        &format!("{API}/playlists/37i9dQZF1DXcBWIGoYBM5M"),
        404,
        r#"{"error":{"status":404,"message":"Resource not found"}}"#,
    );
    let e = s.playlist("37i9dQZF1DXcBWIGoYBM5M").await.unwrap_err();
    assert_eq!(e, SpotifyError::Editorial);
    assert!(e.to_string().contains("generated playlists"));
    // Owner `spotify`, no tracks.
    t.add(
        &format!("{API}/playlists/37i9dQZF1DX0XUsuxWHRQd"),
        200,
        r#"{"id":"37i9dQZF1DX0XUsuxWHRQd","name":"RapCaviar","owner":{"id":"spotify","display_name":"Spotify"},"images":[],"tracks":{"items":[],"next":null,"total":50}}"#,
    );
    assert_eq!(
        s.playlist("37i9dQZF1DX0XUsuxWHRQd").await.unwrap_err(),
        SpotifyError::Editorial
    );
    // Another id: its public page tells. A page → Spotify's own list; 404 → private or deleted.
    for (id, page, want) in [
        ("3d4mHiEuTIUczL2gczc788", 404, SpotifyError::Hidden),
        ("6UeSakyzhiEt4NB3UAd6NQ", 200, SpotifyError::Editorial),
    ] {
        t.add(&format!("{API}/playlists/{id}"), 404, "{}");
        t.add(&format!("https://open.spotify.com/playlist/{id}"), page, "");
        assert_eq!(s.playlist(id).await.unwrap_err(), want);
    }
    let e = SpotifyError::Hidden.to_string();
    assert!(e.contains("private") && !e.contains("generated playlists"));
    // Spotify's own ids do not need the page.
    assert!(
        !t.history()
            .iter()
            .any(|h| h.contains("open.spotify.com/playlist/37i9"))
    );
    // Track/album 404 → not found.
    assert_eq!(
        s.track("missingmissing").await.unwrap_err(),
        SpotifyError::NotFound
    );
}

#[tokio::test]
async fn artist_top_tracks_and_fallback_search() {
    let (t, s) = setup();
    let k = "0gxyHStUsqpMadRV0Di1Qt";
    t.add(&format!("{API}/artists/{k}"), 200, ARTIST);
    t.add(&format!("{API}/artists/{k}/top-tracks"), 200, TOP_TRACKS);
    let l = s.artist(k).await.unwrap();
    assert_eq!(l.kind, PlaylistKind::Artist);
    assert_eq!(l.name, "Rick Astley's Top Tracks");
    assert_eq!(l.author.as_deref(), Some("Rick Astley"));
    assert_eq!(
        l.artwork_url.as_deref(),
        Some("https://i.scdn.co/image/sanatci640")
    );
    assert_eq!(l.tracks.len(), 2);
    assert_eq!(l.total, 2);
    assert!(
        t.history()
            .iter()
            .any(|g| g.contains("/top-tracks?market=TR"))
    );
    // If the endpoint is closed, an `artist:"name"` search.
    t.add(&format!("{API}/artists/{k}/top-tracks"), 403, "{}");
    t.add(&format!("{API}/search?"), 200, SEARCH);
    let l = s.artist(k).await.unwrap();
    assert_eq!(l.tracks.len(), 2);
    assert!(
        t.history()
            .iter()
            .any(|g| g.contains("q=artist%3A%22Rick%20Astley%22"))
    );
}

#[tokio::test]
async fn token_refresh_and_rate_limit() {
    let (t, s) = setup();
    let p = format!("{API}/tracks/4PTG3Z6ehGkBFwjybzWkR8");
    // 401 → the token is refreshed once, the request repeated.
    t.sequence(
        &p,
        vec![(401, None, "{}".into()), (200, None, TRACK.into())],
    );
    t.sequence(
        TOKEN_URL,
        vec![
            (200, None, TOKEN.into()),
            (
                200,
                None,
                r#"{"access_token":"FAKE-TOKEN-2","expires_in":3600}"#.into(),
            ),
        ],
    );
    assert!(s.track("4PTG3Z6ehGkBFwjybzWkR8").await.is_ok());
    let h = t.history();
    assert_eq!(h.iter().filter(|s| s.starts_with("POST")).count(), 2);
    assert!(h.last().unwrap().ends_with("Bearer FAKE-TOKEN-2"));
    // Always 401 → only one refresh, then an error.
    t.add(&p, 401, "{}");
    let e = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap_err();
    assert!(
        matches!(e, SpotifyError::Other(ref m) if m.contains("401")),
        "{e:?}"
    );
    // 429 short wait → retry; long wait → error.
    t.sequence(
        &p,
        vec![(429, Some(0), "{}".into()), (200, None, TRACK.into())],
    );
    assert!(s.track("4PTG3Z6ehGkBFwjybzWkR8").await.is_ok());
    t.add(&p, 429, "{}");
    t.sequence(&p, vec![(429, Some(120), "{}".into())]);
    let e = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap_err();
    assert!(e.to_string().contains("rate limit"), "{e}");
    // If the token cannot be obtained, a clear message, without the secret key.
    let t2 = Arc::new(FakeTransport::new());
    t2.add(TOKEN_URL, 400, r#"{"error":"invalid_client"}"#);
    let s2 = Spotify::new(t2, "client", SECRET, "US");
    let e = s2.search("x").await.unwrap_err().to_string();
    assert!(
        e.contains("could not get Spotify token") && !e.contains(SECRET),
        "{e}"
    );
}

#[tokio::test]
async fn transient_error_is_retried() {
    let (t, s) = setup();
    let p = format!("{API}/tracks/4PTG3Z6ehGkBFwjybzWkR8");
    // 503 → retry after a short wait → success.
    t.sequence(
        &p,
        vec![
            (503, None, "{}".into()),
            (502, None, "{}".into()),
            (200, None, TRACK.into()),
        ],
    );
    assert!(s.track("4PTG3Z6ehGkBFwjybzWkR8").await.is_ok());
    assert_eq!(
        t.history()
            .iter()
            .filter(|g| g.contains("/tracks/"))
            .count(),
        3
    );
    // Always 503 → error at the attempt limit, status code in the message.
    t.add(
        &p,
        503,
        r#"{"error":{"status":503,"message":"Service unavailable"}}"#,
    );
    let e = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap_err();
    assert!(e.to_string().contains("503"), "{e}");
    // A permanent error like 400 is not retried.
    let before = t.history().len();
    t.add(&p, 400, "{}");
    assert!(s.track("4PTG3Z6ehGkBFwjybzWkR8").await.is_err());
    assert_eq!(t.history().len(), before + 1);
}

#[tokio::test]
async fn result_cache() {
    let t = Arc::new(FakeTransport::new());
    t.add(TOKEN_URL, 200, TOKEN);
    let s = Spotify::new(t.clone(), "client", SECRET, "TR")
        .with_cache(std::time::Duration::from_secs(60));
    let p = format!("{API}/tracks/4PTG3Z6ehGkBFwjybzWkR8");
    // Errors are not kept: the first call 400, the second goes to Spotify and succeeds.
    t.add(&p, 400, "{}");
    assert!(s.track("4PTG3Z6ehGkBFwjybzWkR8").await.is_err());
    t.add(&p, 200, TRACK);
    let a = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap();
    // A successful result is kept: even if Spotify now returns 500, it comes from the cache.
    t.add(&p, 500, "{}");
    let b = s.track("4PTG3Z6ehGkBFwjybzWkR8").await.unwrap();
    assert_eq!(a, b);
    assert_eq!(
        t.history()
            .iter()
            .filter(|g| g.contains("/tracks/"))
            .count(),
        2
    );
}
