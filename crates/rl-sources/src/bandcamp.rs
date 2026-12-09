//! Bandcamp source (like Lavalink's built-in one): track and album pages, no API key.
//!
//! A `<artist>.bandcamp.com/track/…` or `/album/…` page carries its tracks as JSON in the
//! `data-tralbum` attribute: title, duration, the track page and a signed `mp3-128` url (a plain
//! 128 kbps MP3 file). Playing loads the track page again for a fresh url. Tracks without an
//! `mp3-128` url (not streamable) are left out.
//!
//! Search (`bcsearch:`) is not supported: Bandcamp's search page answers server clients with a
//! bot challenge, which we do not work around. Signed urls never go to a log or an error message.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::cache::TtlCache;
use crate::transport::Transport;

const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
     Gecko) Chrome/130.0.0.0 Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const CACHE_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandcampError {
    NotFound,
    Other(String),
}

impl fmt::Display for BandcampError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BandcampError::NotFound => f.write_str("not found on Bandcamp"),
            BandcampError::Other(m) => f.write_str(m),
        }
    }
}

use BandcampError::{NotFound, Other};

/// What a `loadtracks` identifier is for Bandcamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `bcsearch:` (not supported; loads as empty).
    Search(String),
    /// `https://<artist>.bandcamp.com/track|album/<slug>`, without query.
    Url(String),
}

/// `bcsearch:…` or a `<artist>.bandcamp.com` track / album URL; anything else `None`.
pub fn identify(identifier: &str) -> Option<Target> {
    let s = identifier.trim();
    if let Some(q) = s.strip_prefix("bcsearch:") {
        return Some(Target::Search(q.trim().to_owned()));
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let artist = host.strip_suffix(".bandcamp.com")?;
    if artist.is_empty()
        || matches!(artist, "www" | "daily" | "m")
        || !artist
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let (kind, slug) = path.split_once('/')?;
    if !matches!(kind, "track" | "album")
        || slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(Target::Url(format!(
        "https://{artist}.bandcamp.com/{kind}/{slug}"
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandcampTrack {
    /// Bandcamp's numeric track id.
    pub id: String,
    /// The track page: what is loaded again when playing.
    pub url: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub artwork_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandcampAlbum {
    pub name: String,
    pub url: String,
    pub author: String,
    pub artwork_url: Option<String>,
    /// Streamable tracks in album order.
    pub tracks: Vec<BandcampTrack>,
    /// Tracks on the album (including ones that cannot be streamed).
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    Track(BandcampTrack),
    Album(BandcampAlbum),
}

/// HTML entity decoding for an attribute value (`&quot;`, `&amp;`, numeric references…).
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let c = match entity {
            "quot" => Some('"'),
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The value of attribute `name` (double-quoted) on the page.
fn attribute(html: &str, name: &str) -> Option<String> {
    let i = html.find(&format!("{name}=\""))? + name.len() + 2;
    let rest = &html[i..];
    Some(unescape(&rest[..rest.find('"')?]))
}

/// `<meta property="og:image" content="…">`.
fn og_image(html: &str) -> Option<String> {
    let i = html.find("property=\"og:image\"")?;
    let tag_start = html[..i].rfind('<')?;
    let tag_end = i + html[i..].find('>')?;
    attribute(&html[tag_start..tag_end], "content").filter(|u| u.starts_with("https://"))
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The page's `data-tralbum` JSON.
fn tralbum(html: &str) -> Result<Value, BandcampError> {
    let raw = attribute(html, "data-tralbum").ok_or(NotFound)?;
    serde_json::from_str(&raw).map_err(|_| Other("Bandcamp page data is not JSON".into()))
}

/// The track entries of a page that can be streamed, with their `mp3-128` urls.
fn tracks(
    page_url: &str,
    html: &str,
) -> Result<(Value, Vec<(BandcampTrack, String)>), BandcampError> {
    let t = tralbum(html)?;
    let origin = page_url
        .find(".bandcamp.com")
        .map(|i| &page_url[..i + ".bandcamp.com".len()])
        .unwrap_or("");
    let author = text(&t["artist"]).unwrap_or_else(|| "Unknown artist".into());
    let artwork = og_image(html);
    let is_track = page_url.contains(".bandcamp.com/track/");
    let mut v = Vec::new();
    for e in t["trackinfo"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(mp3) = text(&e["file"]["mp3-128"]).filter(|u| u.starts_with("https://")) else {
            continue;
        };
        let id = e["track_id"].as_u64().or_else(|| e["id"].as_u64());
        let url = if is_track {
            Some(page_url.to_owned())
        } else {
            text(&e["title_link"])
                .filter(|l| l.starts_with("/track/"))
                .map(|l| format!("{origin}{l}"))
        };
        let (Some(id), Some(url), Some(title)) = (id, url, text(&e["title"])) else {
            continue;
        };
        v.push((
            BandcampTrack {
                id: id.to_string(),
                url,
                title,
                author: text(&e["artist"]).unwrap_or_else(|| author.clone()),
                duration_ms: (e["duration"].as_f64().unwrap_or(0.0) * 1000.0) as u64,
                artwork_url: artwork.clone(),
            },
            mp3,
        ));
    }
    Ok((t, v))
}

/// Bandcamp page client.
pub struct Bandcamp {
    transport: Arc<dyn Transport>,
    cache: TtlCache<Loaded>,
}

impl fmt::Debug for Bandcamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bandcamp").finish_non_exhaustive()
    }
}

impl Bandcamp {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Bandcamp {
            transport,
            cache: TtlCache::new(CACHE_LIMIT),
        }
    }

    /// Keeps loaded pages for `ttl` (the bot loads the same URL twice). Playing never uses it.
    pub fn with_cache(mut self, ttl: Duration) -> Self {
        self.cache.set_ttl(ttl);
        self
    }

    /// A page (from [`identify`]); redirects are followed only within bandcamp.com.
    async fn page(&self, url: &str) -> Result<String, BandcampError> {
        let mut current = url.to_owned();
        for _ in 0..3 {
            let headers = [("user-agent", BROWSER), ("accept", "text/html")];
            let c = tokio::time::timeout(
                REQUEST_TIMEOUT,
                self.transport.request(false, &current, &headers, None),
            )
            .await
            .map_err(|_| Other("Bandcamp did not respond in time".into()))?
            .map_err(|e| Other(format!("Bandcamp request failed: {e}")))?;
            match c.status {
                200 => return Ok(String::from_utf8_lossy(&c.body).into_owned()),
                301 | 302 | 303 | 307 | 308 => match c.location.as_deref().and_then(identify) {
                    Some(Target::Url(u)) => current = u,
                    _ => return Err(NotFound),
                },
                404 | 410 => return Err(NotFound),
                429 => return Err(Other("Bandcamp rate limit hit; try again later".into())),
                s => return Err(Other(format!("Bandcamp HTTP {s}"))),
            }
        }
        Err(Other("Bandcamp: too many redirects".into()))
    }

    /// A track or album URL.
    pub async fn load(&self, url: &str) -> Result<Loaded, BandcampError> {
        if let Some(l) = self.cache.get(url) {
            return Ok(l);
        }
        let html = self.page(url).await?;
        let (t, list) = tracks(url, &html)?;
        let l = if url.contains(".bandcamp.com/track/") {
            let (p, _) = list
                .into_iter()
                .next()
                .ok_or(Other("this Bandcamp track cannot be streamed".into()))?;
            Loaded::Track(p)
        } else {
            Loaded::Album(BandcampAlbum {
                name: text(&t["current"]["title"]).unwrap_or_else(|| "Bandcamp album".into()),
                url: url.to_owned(),
                author: text(&t["artist"]).unwrap_or_default(),
                artwork_url: og_image(&html),
                total: t["trackinfo"].as_array().map_or(0, Vec::len),
                tracks: list.into_iter().map(|(p, _)| p).collect(),
            })
        };
        self.cache.put(url, l.clone());
        Ok(l)
    }

    /// The MP3 url of the track page `url` (always fresh; signed, never logged).
    pub async fn stream(&self, url: &str) -> Result<String, BandcampError> {
        let html = self.page(url).await?;
        let (_, list) = tracks(url, &html)?;
        list.into_iter()
            .next()
            .map(|(_, mp3)| mp3)
            .ok_or(Other("this Bandcamp track cannot be streamed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeTransport;
    use serde_json::json;

    fn page(tralbum: &Value) -> String {
        let escaped = tralbum
            .to_string()
            .replace('&', "&amp;")
            .replace('"', "&quot;");
        format!(
            "<html><head><meta property=\"og:image\" content=\"https://f4.bcbits.com/img/a1_10.jpg\">\
             </head><body><script data-tralbum=\"{escaped}\" data-other=\"x\"></script></body></html>"
        )
    }

    fn entry(id: u64, title: &str, slug: &str, streamable: bool) -> Value {
        json!({
            "track_id": id, "title": title, "duration": 121.5, "title_link": format!("/track/{slug}"),
            "file": if streamable { json!({"mp3-128": format!("https://t4.bcbits.com/stream/x/mp3-128/{id}?p=0&ts=1&t=sig")}) } else { Value::Null },
        })
    }

    #[test]
    fn identifies_track_and_album_urls() {
        assert_eq!(
            identify("https://BadBrains.bandcamp.com/album/are-you-ready?from=search"),
            Some(Target::Url(
                "https://badbrains.bandcamp.com/album/are-you-ready".into()
            ))
        );
        assert_eq!(
            identify("http://artist-name.bandcamp.com/track/song_1/"),
            Some(Target::Url(
                "https://artist-name.bandcamp.com/track/song_1".into()
            ))
        );
        assert_eq!(identify("bcsearch: x "), Some(Target::Search("x".into())));
        for no in [
            "https://bandcamp.com/album/x",
            "https://daily.bandcamp.com/features/x",
            "https://a.bandcamp.com/music",
            "https://a.bandcamp.com.evil.com/track/x",
            "https://evil.com/a.bandcamp.com/track/x",
            "https://a.bandcamp.com/track/",
        ] {
            assert_eq!(identify(no), None, "{no}");
        }
    }

    #[test]
    fn entities() {
        assert_eq!(
            unescape("a &quot;b&quot; &amp; &#39;c&#x27; &lt;&gt; &bogus; & x"),
            "a \"b\" & 'c' <> &bogus; & x"
        );
    }

    #[tokio::test]
    async fn album_track_and_stream() {
        let t = Arc::new(FakeTransport::new());
        let album = json!({"artist": "Bad Brains", "current": {"title": "Are You Ready"}, "trackinfo": [
            entry(1, "Jammin’ & More", "jammin", true),
            entry(2, "Locked", "locked", false),
            entry(3, "Pay To Cum", "pay-to-cum", true),
        ]});
        t.add(
            "https://badbrains.bandcamp.com/album/are-you-ready",
            200,
            &page(&album),
        );
        let one = json!({"artist": "Bad Brains", "trackinfo": [entry(3, "Pay To Cum", "pay-to-cum", true)]});
        t.add(
            "https://badbrains.bandcamp.com/track/pay-to-cum",
            200,
            &page(&one),
        );
        let b = Bandcamp::new(t.clone());
        let Loaded::Album(a) = b
            .load("https://badbrains.bandcamp.com/album/are-you-ready")
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(a.name, "Are You Ready");
        assert_eq!((a.tracks.len(), a.total), (2, 3));
        assert_eq!(a.tracks[0].title, "Jammin’ & More");
        assert_eq!(
            a.tracks[1].url,
            "https://badbrains.bandcamp.com/track/pay-to-cum"
        );
        assert_eq!(a.tracks[1].duration_ms, 121_500);
        assert_eq!(
            a.artwork_url.as_deref(),
            Some("https://f4.bcbits.com/img/a1_10.jpg")
        );
        let Loaded::Track(p) = b
            .load("https://badbrains.bandcamp.com/track/pay-to-cum")
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!((p.id.as_str(), p.author.as_str()), ("3", "Bad Brains"));
        let u = b.stream(&p.url).await.unwrap();
        assert!(u.starts_with("https://t4.bcbits.com/") && u.contains("&t=sig"));
    }

    #[tokio::test]
    async fn errors() {
        let t = Arc::new(FakeTransport::new());
        let locked = json!({"artist": "A", "trackinfo": [entry(2, "Locked", "locked", false)]});
        t.add("https://a.bandcamp.com/track/locked", 200, &page(&locked));
        t.add(
            "https://a.bandcamp.com/track/plain",
            200,
            "<html>no data</html>",
        );
        t.redirect(
            "https://a.bandcamp.com/track/moved",
            301,
            "https://evil.example/x",
        );
        let b = Bandcamp::new(t);
        let e = b
            .load("https://a.bandcamp.com/track/locked")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("cannot be streamed"), "{e}");
        assert_eq!(
            b.load("https://a.bandcamp.com/track/plain").await,
            Err(NotFound)
        );
        assert_eq!(
            b.load("https://a.bandcamp.com/track/gone").await,
            Err(NotFound)
        );
        assert_eq!(
            b.load("https://a.bandcamp.com/track/moved").await,
            Err(NotFound)
        );
    }
}
