//! Lyrics from LRCLIB (lrclib.net), a free, open lyrics database without an API key: synced
//! (timed) lines where it has them, plain text otherwise. Looked up by title, artist and
//! length; YouTube titles ("Artist - Title (Official Video)") are cleaned first.
//!
//! - `GET /api/get?track_name&artist_name&duration`: the exact match (LRCLIB allows ±2 s).
//! - Not found: `GET /api/search?track_name&artist_name`, the closest length within
//!   [`LENGTH_SLACK_MS`], synced lyrics first.
//! - Results and misses are kept for a while (players ask again on every track start).
//! - LRCLIB asks clients to name themselves in the User-Agent.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::cache::TtlCache;
use crate::encoding::percent_encode;
use crate::transport::Transport;

const API: &str = "https://lrclib.net/api";
const USER_AGENT: &str = concat!(
    "RezaletLink/",
    env!("CARGO_PKG_VERSION"),
    " (https://rezaletlink.com)"
);
/// How far a search result's length may be from the track's.
pub const LENGTH_SLACK_MS: u64 = 3_000;
/// Lookups kept (found or not).
const CACHE_LIMIT: usize = 2_000;
const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

/// One timed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsLine {
    pub timestamp_ms: u64,
    /// Until the next line; `None` for the last one.
    pub duration_ms: Option<u64>,
    pub line: String,
}

/// Lyrics of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lyrics {
    /// The whole text (plain lyrics), if known.
    pub text: Option<String>,
    /// Timed lines; empty when only the plain text is known.
    pub lines: Vec<LyricsLine>,
}

/// What to look up.
#[derive(Debug, Clone)]
pub struct LyricsQuery<'a> {
    pub title: &'a str,
    pub author: &'a str,
    pub duration_ms: u64,
    /// A YouTube video: the artist is often in the title and the channel is not the artist.
    pub youtube: bool,
}

pub struct LyricsClient {
    transport: Arc<dyn Transport>,
    cache: TtlCache<Option<Lyrics>>,
}

impl std::fmt::Debug for LyricsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LyricsClient")
    }
}

impl LyricsClient {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        let mut cache = TtlCache::new(CACHE_LIMIT);
        cache.set_ttl(CACHE_TTL);
        LyricsClient { transport, cache }
    }

    /// The lyrics, `Ok(None)` when LRCLIB has none.
    pub async fn find(&self, q: &LyricsQuery<'_>) -> Result<Option<Lyrics>, String> {
        let (title, artist) = clean(q.title, q.author, q.youtube);
        if title.is_empty() {
            return Ok(None);
        }
        let key = format!(
            "{}\n{}\n{}",
            title.to_lowercase(),
            artist.to_lowercase(),
            q.duration_ms / 1000
        );
        if let Some(v) = self.cache.get(&key) {
            return Ok(v);
        }
        let found = self.lookup(&title, &artist, q.duration_ms).await?;
        self.cache.put(key, found.clone());
        Ok(found)
    }

    async fn lookup(
        &self,
        title: &str,
        artist: &str,
        duration_ms: u64,
    ) -> Result<Option<Lyrics>, String> {
        let mut url = format!(
            "{API}/get?track_name={}&artist_name={}",
            percent_encode(title),
            percent_encode(artist)
        );
        if duration_ms > 0 {
            url.push_str(&format!("&duration={}", (duration_ms + 500) / 1000));
        }
        if let Some(v) = self.get(&url).await? {
            if let Some(l) = from_record(&v) {
                return Ok(Some(l));
            }
        }
        // Search: the artist may be spelt otherwise, the length off by a little more. A list
        // of artists ("A, B", "A & B") is tried whole, then with its first name only (a band
        // name such as "Simon & Garfunkel" must not be cut first).
        let mut artists = vec![artist];
        if let Some(first) = first_artist(artist) {
            artists.push(first);
        }
        for a in artists {
            let url = if a.is_empty() {
                format!("{API}/search?q={}", percent_encode(title))
            } else {
                format!(
                    "{API}/search?track_name={}&artist_name={}",
                    percent_encode(title),
                    percent_encode(a)
                )
            };
            if let Some(Value::Array(results)) = self.get(&url).await? {
                if let Some(l) = best(&results, duration_ms).and_then(from_record) {
                    return Ok(Some(l));
                }
            }
        }
        Ok(None)
    }

    /// A JSON answer; `None` for 404.
    async fn get(&self, url: &str) -> Result<Option<Value>, String> {
        let r = self
            .transport
            .request(
                false,
                url,
                &[("user-agent", USER_AGENT), ("accept", "application/json")],
                None,
            )
            .await
            .map_err(|e| format!("LRCLIB request failed: {e}"))?;
        if r.status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&r.status) {
            return Err(format!("LRCLIB answered HTTP {}", r.status));
        }
        serde_json::from_slice(&r.body)
            .map(Some)
            .map_err(|_| "LRCLIB answered something that is not JSON".into())
    }
}

/// The search result closest in length (within [`LENGTH_SLACK_MS`]), synced lyrics first.
fn best(results: &[Value], duration_ms: u64) -> Option<&Value> {
    results
        .iter()
        .filter(|r| r["instrumental"].as_bool() != Some(true))
        .filter_map(|r| {
            let len = (r["duration"].as_f64().unwrap_or(0.0) * 1000.0) as u64;
            let off = len.abs_diff(duration_ms);
            (duration_ms == 0 || off <= LENGTH_SLACK_MS).then_some((r, off))
        })
        .min_by_key(|(r, off)| (r["syncedLyrics"].as_str().is_none_or(str::is_empty), *off))
        .map(|(r, _)| r)
}

fn from_record(v: &Value) -> Option<Lyrics> {
    if v["instrumental"].as_bool() == Some(true) {
        return None;
    }
    let text = v["plainLyrics"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let lines = v["syncedLyrics"]
        .as_str()
        .map(parse_lrc)
        .unwrap_or_default();
    if text.is_none() && lines.is_empty() {
        return None;
    }
    // Plain text from the timed lines when LRCLIB gives only those.
    let text = text.or_else(|| {
        Some(
            lines
                .iter()
                .map(|l| l.line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    });
    Some(Lyrics { text, lines })
}

/// LRC: `[mm:ss.xx]text` lines (a line may carry several times); word times `<mm:ss.xx>` and
/// tags such as `[ar:…]` are dropped. Sorted by time, each lasting until the next.
pub fn parse_lrc(lrc: &str) -> Vec<LyricsLine> {
    let mut out: Vec<(u64, String)> = Vec::new();
    for raw in lrc.lines() {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while let Some(after) = rest.strip_prefix('[') {
            let Some(end) = after.find(']') else { break };
            match timestamp(&after[..end]) {
                Some(t) => times.push(t),
                None => {
                    times.clear();
                    break;
                }
            }
            rest = after[end + 1..].trim_start();
        }
        if times.is_empty() {
            continue;
        }
        let line = strip_word_times(rest).trim().to_owned();
        for t in times {
            out.push((t, line.clone()));
        }
    }
    out.sort_by_key(|(t, _)| *t);
    let mut lines: Vec<LyricsLine> = out
        .iter()
        .map(|(t, l)| LyricsLine {
            timestamp_ms: *t,
            duration_ms: None,
            line: l.clone(),
        })
        .collect();
    for i in 1..lines.len() {
        lines[i - 1].duration_ms = Some(lines[i].timestamp_ms - lines[i - 1].timestamp_ms);
    }
    lines
}

/// `mm:ss`, `mm:ss.x`, `mm:ss.xx`, `mm:ss.xxx` → ms.
fn timestamp(s: &str) -> Option<u64> {
    let (m, rest) = s.split_once(':')?;
    let (sec, frac) = rest.split_once('.').unwrap_or((rest, ""));
    let m: u64 = m.trim().parse().ok()?;
    let sec: u64 = sec.parse().ok()?;
    if sec >= 60 || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match frac.len() {
        0 => 0,
        n => frac.parse::<u64>().ok()? * 10u64.pow(3 - n as u32),
    };
    Some(m * 60_000 + sec * 1000 + ms)
}

fn strip_word_times(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        match rest[i..].find('>') {
            Some(j) if timestamp(&rest[i + 1..i + j]).is_some() => {
                out.push_str(&rest[..i]);
                rest = &rest[i + j + 1..];
            }
            _ => {
                out.push_str(&rest[..=i]);
                rest = &rest[i + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The first name of a list of artists ("A, B", "A & B", "A and B", "A x B"), if `artist` is
/// one. Only separators with spaces count: "10,000 Maniacs" and "R&B Kids" are one name each.
/// " x " separates only when nothing else does, and only in lower case ("Lil Nas X x Jack
/// Harlow" is "Lil Nas X").
fn first_artist(artist: &str) -> Option<&str> {
    let at = |seps: &[&str]| seps.iter().filter_map(|sep| artist.find(sep)).min();
    let i = at(&[", ", " & ", " and "]).or_else(|| at(&[" x "]))?;
    Some(artist[..i].trim()).filter(|a| !a.is_empty())
}

/// Words in brackets that mark a version of a video, not part of the song's name.
const NOISE: [&str; 16] = [
    "official",
    "video",
    "audio",
    "lyric",
    "lyrics",
    "visualizer",
    "hd",
    "4k",
    "mv",
    "m/v",
    "remaster",
    "remastered",
    "live",
    "clip",
    "music",
    "explicit",
];

/// The song title and artist to look up. A YouTube "Artist - Title" title gives both; channel
/// suffixes (" - Topic", "VEVO") and bracketed video notes ("(Official Video)") are dropped,
/// and so are featured artists.
pub fn clean(title: &str, author: &str, youtube: bool) -> (String, String) {
    let mut artist = author.trim().to_owned();
    for suffix in [" - Topic", "VEVO", "Vevo", " Official"] {
        if let Some(a) = artist.strip_suffix(suffix) {
            artist = a.trim().to_owned();
        }
    }
    let mut title = drop_brackets(title);
    if youtube {
        for sep in [" - ", " – ", " — ", " | "] {
            if let Some((a, t)) = title.split_once(sep) {
                if !a.trim().is_empty() && !t.trim().is_empty() {
                    artist = a.trim().to_owned();
                    title = t.trim().to_owned();
                    break;
                }
            }
        }
    }
    for marker in [" feat. ", " ft. ", " feat ", " ft ", " Feat. ", " Ft. "] {
        if let Some(i) = title.find(marker) {
            title.truncate(i);
        }
        if let Some(i) = artist.find(marker) {
            artist.truncate(i);
        }
    }
    (
        title.trim().trim_matches('"').trim().to_owned(),
        artist.trim().to_owned(),
    )
}

/// Removes `( … )` / `[ … ]` parts that are video notes or featured artists.
fn drop_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        let Some(i) = rest.find(['(', '[']) else {
            out.push_str(rest);
            break;
        };
        let close = if rest.as_bytes()[i] == b'(' { ')' } else { ']' };
        let Some(j) = rest[i..].find(close) else {
            out.push_str(rest);
            break;
        };
        let inner = rest[i + 1..i + j].to_lowercase();
        let noise = inner.starts_with("feat")
            || inner.starts_with("ft")
            || inner.starts_with("prod")
            || inner
                .split(|c: char| !c.is_alphanumeric() && c != '/')
                .any(|w| NOISE.contains(&w));
        out.push_str(&rest[..i]);
        if !noise {
            out.push_str(&rest[i..=i + j]);
        }
        rest = &rest[i + j + 1..];
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc() {
        let l = parse_lrc(
            "[ar:Someone]\n[00:18.89] <00:18.89>We're <00:19.25>no strangers\n[00:22.5][01:02.500]Again\n\nplain line\n[00:30.00]",
        );
        assert_eq!(
            l.iter()
                .map(|x| (x.timestamp_ms, x.line.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (18_890, "We're no strangers"),
                (22_500, "Again"),
                (30_000, ""),
                (62_500, "Again")
            ]
        );
        assert_eq!(l[0].duration_ms, Some(3_610));
        assert_eq!(l[3].duration_ms, None);
        assert_eq!(timestamp("1:05"), Some(65_000));
        assert_eq!(timestamp("ar:x"), None);
    }

    #[test]
    fn cleaning() {
        let c = |t: &str, a: &str, y: bool| clean(t, a, y);
        assert_eq!(
            c(
                "Rick Astley - Never Gonna Give You Up (Official Music Video)",
                "Rick Astley",
                true
            ),
            ("Never Gonna Give You Up".into(), "Rick Astley".into())
        );
        assert_eq!(
            c("Despacito", "Luis Fonsi - Topic", true),
            ("Despacito".into(), "Luis Fonsi".into())
        );
        assert_eq!(
            c(
                "Señorita (feat. X) [Remastered 2011]",
                "Shawn Mendes, Camila Cabello",
                false
            ),
            ("Señorita".into(), "Shawn Mendes, Camila Cabello".into())
        );
        assert_eq!(
            c("Song (Acoustic Version)", "Artist", false),
            ("Song (Acoustic Version)".into(), "Artist".into())
        );
        assert_eq!(c("Song ft. Y", "AVEVO", false), ("Song".into(), "A".into()));
        // A band name is kept whole; the first of a list is tried only as a last search.
        assert_eq!(
            c("The Sound of Silence", "Simon & Garfunkel", false).1,
            "Simon & Garfunkel"
        );
        assert_eq!(first_artist("Simon & Garfunkel"), Some("Simon"));
        assert_eq!(
            first_artist("Shawn Mendes, Camila Cabello"),
            Some("Shawn Mendes")
        );
        assert_eq!(first_artist("Adele"), None);
        assert_eq!(
            first_artist("Lil Nas X & Billy Ray Cyrus"),
            Some("Lil Nas X")
        );
        assert_eq!(first_artist("A x B"), Some("A"));
        assert_eq!(first_artist("Lil Nas X x Jack Harlow"), Some("Lil Nas X"));
        assert_eq!(first_artist("&ME, Rampa"), Some("&ME"));
        for one in ["10,000 Maniacs", "R&B Kids", "Ben&Ben", "A,B"] {
            assert_eq!(first_artist(one), None, "{one}");
        }
    }

    #[test]
    fn best_result() {
        let r: Vec<Value> = serde_json::from_str(
            r#"[{"duration":200.0,"syncedLyrics":null,"plainLyrics":"a"},
                {"duration":201.5,"syncedLyrics":"[00:01.00]x","plainLyrics":"x"},
                {"duration":260.0,"syncedLyrics":"[00:01.00]y"}]"#,
        )
        .unwrap();
        assert_eq!(best(&r, 200_000).unwrap()["duration"], 201.5);
        assert!(best(&r, 100_000).is_none());
        let l = from_record(&r[1]).unwrap();
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.text.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn whole_artist_first_then_its_first_name() {
        let t = Arc::new(crate::fake::FakeTransport::new());
        t.add("https://lrclib.net/api/get", 404, "{}");
        t.add(
            "https://lrclib.net/api/search?track_name=Song&artist_name=Simon%20%26",
            200,
            "[]",
        );
        t.add(
            "https://lrclib.net/api/search?track_name=Song&artist_name=Simon",
            200,
            r#"[{"duration":200.0,"syncedLyrics":"[00:01.00]x","plainLyrics":"x"}]"#,
        );
        let c = LyricsClient::new(t.clone());
        let q = LyricsQuery {
            title: "Song",
            author: "Simon & Garfunkel",
            duration_ms: 200_000,
            youtube: false,
        };
        assert!(c.find(&q).await.unwrap().is_some());
        let asked: Vec<String> = t.history();
        assert!(asked[0].contains("/get?"), "{asked:?}");
        assert!(
            asked[1].contains("artist_name=Simon%20%26%20Garfunkel"),
            "{asked:?}"
        );
        assert!(asked[2].ends_with("artist_name=Simon | "), "{asked:?}");
    }
}
