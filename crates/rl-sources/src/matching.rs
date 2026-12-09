//! Spotify track → YouTube video id.
//!
//! LavaSrc's default provider order: first `ytsearch:"%ISRC%"`, otherwise
//! `ytsearch:%QUERY%` (QUERY = `"<title> <artists>"`); LavaSrc takes the first result.
//!
//! Our addition (duration check): if the Spotify duration is known
//! - in the ISRC search, only a result within ±15% duration is accepted (YouTube, not knowing the
//!   ISRC, may return unrelated results; if none fits, the text search follows);
//! - in the text search, the first result within ±15% duration among the first [`WINDOW`] results
//!   is chosen, and if none fits, like LavaSrc, the first (non-live) result.
//!
//! Live streams are never chosen. The result is kept in memory by Spotify id (the cache is
//! emptied when [`MAX_ENTRIES`] is reached); failures are not kept.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rl_youtube::prefetch::Prefetch;
use rl_youtube::youtube::{Track, YouTube};
use tracing::{debug, info};

use crate::BoxFuture;

/// Duration tolerance (ratio).
pub const DURATION_TOLERANCE: f64 = 0.15;
/// Number of first results whose duration is checked in the text search.
pub const WINDOW: usize = 5;
/// Most matches in the cache.
pub const MAX_ENTRIES: usize = 10_000;

/// Something that can search YouTube (the real one is `YouTube::search`, fake in tests).
pub trait Searcher: Send + Sync {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>>;
}

impl Searcher for YouTube {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>> {
        Box::pin(YouTube::search(self, query))
    }
}

/// Info of the Spotify track to match.
#[derive(Debug, Clone, Copy)]
pub struct MatchRequest<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub author: &'a str,
    pub duration_ms: u64,
    pub isrc: Option<&'a str>,
}

/// Is `candidate_ms` within ±15% of the Spotify duration (`spotify_ms` 0: unknown).
pub fn duration_matches(spotify_ms: u64, candidate_ms: u64) -> bool {
    if spotify_ms == 0 {
        return true;
    }
    let diff = (spotify_ms as f64 - candidate_ms as f64).abs();
    diff <= spotify_ms as f64 * DURATION_TOLERANCE
}

/// Choice among candidates. `strict`: the ISRC stage (none if the duration does not fit).
pub fn pick(candidates: &[Track], duration_ms: u64, strict: bool) -> Option<&Track> {
    let mut eligible = candidates.iter().filter(|t| !t.live);
    if strict {
        return eligible.find(|t| duration_matches(duration_ms, t.duration_ms));
    }
    let first = eligible.clone().next();
    eligible
        .take(WINDOW)
        .find(|t| duration_matches(duration_ms, t.duration_ms))
        .or(first)
}

/// Owned [`MatchRequest`] (for background matching).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchQuery {
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub isrc: Option<String>,
}

impl MatchQuery {
    pub fn as_request(&self) -> MatchRequest<'_> {
        MatchRequest {
            id: &self.id,
            title: &self.title,
            author: &self.author,
            duration_ms: self.duration_ms,
            isrc: self.isrc.as_deref(),
        }
    }
}

/// How long a prefetched (in-flight or finished) match may be picked up by the play command.
const PREFETCH_TTL: Duration = Duration::from_secs(300);
const PREFETCH_CAPACITY: usize = 256;

/// Match cache, plus matches started ahead of the play command ([`Matcher::prefetch`]).
pub struct Matcher {
    cache: Mutex<HashMap<String, String>>,
    prefetched: Prefetch<String>,
}

impl Default for Matcher {
    fn default() -> Self {
        Matcher {
            cache: Mutex::default(),
            prefetched: Prefetch::new(PREFETCH_TTL, PREFETCH_CAPACITY),
        }
    }
}

impl Matcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts matching in the background (a Spotify track was loaded and will most likely be
    /// played within a second). A play command arriving meanwhile waits for this same match
    /// instead of searching again. `then` runs with the YouTube id once matched (e.g. to prefetch
    /// its audio url); if the match is already cached it runs right away. Returns whether a new
    /// match was started.
    pub fn prefetch<S, F>(self: &Arc<Self>, searcher: S, query: MatchQuery, then: F) -> bool
    where
        S: Searcher + 'static,
        F: FnOnce(&str) + Send + 'static,
    {
        if let Some(k) = self.cached(&query.id) {
            then(&k);
            return false;
        }
        let m = self.clone();
        let id = query.id.clone();
        // Taken by whichever path runs it: the new match, or the one already running.
        let then = Arc::new(Mutex::new(Some(then)));
        let run = then.clone();
        let started = self.prefetched.start(&id, async move {
            let r = m.search_and_cache(&searcher, &query.as_request()).await;
            if let Ok(k) = &r
                && let Some(f) = run.lock().unwrap_or_else(|z| z.into_inner()).take()
            {
                f(k);
            }
            r
        });
        if started {
            debug!(spotify = %id, "match prefetch started");
        } else if let Some(cell) = self.prefetched.peek(&id) {
            // Already being matched (e.g. since the track was loaded): `then` runs with that
            // match, so a preparation asking for more (the audio head) is not lost.
            tokio::spawn(async move {
                if let Ok(k) = cell.await
                    && let Some(f) = then.lock().unwrap_or_else(|z| z.into_inner()).take()
                {
                    f(&k);
                }
            });
        }
        started
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.cache.lock().unwrap_or_else(|z| z.into_inner())
    }

    /// Whether a match for `id` is cached or already being searched (so there is nothing more
    /// to look up before playing it).
    pub fn knows(&self, id: &str) -> bool {
        self.cached(id).is_some() || self.prefetched.has(id)
    }

    /// The match in the cache.
    pub fn cached(&self, spotify: &str) -> Option<String> {
        self.lock().get(spotify).cloned()
    }

    /// YouTube video id. A search error is returned only if both stages give no result.
    pub async fn match_track(
        &self,
        searcher: &dyn Searcher,
        r: &MatchRequest<'_>,
    ) -> Result<String, String> {
        if let Some(k) = self.cached(r.id) {
            debug!(spotify = r.id, youtube = %k, "match in cache");
            return Ok(k);
        }
        if let Some(k) = self.prefetched.take(r.id).await {
            debug!(spotify = r.id, youtube = %k, "match from prefetch");
            return Ok(k);
        }
        self.search_and_cache(searcher, r).await
    }

    /// Searches (ISRC first, then title + author) and caches the result.
    async fn search_and_cache(
        &self,
        searcher: &dyn Searcher,
        r: &MatchRequest<'_>,
    ) -> Result<String, String> {
        let mut last_error = None;
        let mut found = None;
        if let Some(isrc) = r.isrc.filter(|s| !s.trim().is_empty()) {
            match searcher.search(&format!("\"{isrc}\"")).await {
                Ok(v) => found = pick(&v, r.duration_ms, true).map(|t| (t.clone(), "isrc")),
                Err(e) => last_error = Some(e),
            }
        }
        if found.is_none() {
            let query = format!("{} {}", r.title, r.author);
            match searcher.search(query.trim()).await {
                Ok(v) => found = pick(&v, r.duration_ms, false).map(|t| (t.clone(), "text")),
                Err(e) => last_error = Some(e),
            }
        }
        let Some((t, path)) = found else {
            return Err(match last_error {
                Some(e) => format!("YouTube search failed: {e}"),
                None => format!("no match found on YouTube: {} - {}", r.title, r.author),
            });
        };
        // Deezer and Apple Music tracks are kept under their `match_key`; plain ids are Spotify's.
        let (source, id) = if let Some(id) = r.id.strip_prefix(crate::deezer::MATCH_PREFIX) {
            ("deezer", id)
        } else if let Some(id) = r.id.strip_prefix(crate::applemusic::MATCH_PREFIX) {
            ("applemusic", id)
        } else {
            ("spotify", r.id)
        };
        info!(
            source,
            id,
            youtube = %t.id,
            path,
            source_secs = r.duration_ms / 1000,
            youtube_secs = t.duration_ms / 1000,
            title = %t.title,
            "matched to YouTube"
        );
        let mut c = self.lock();
        if c.len() >= MAX_ENTRIES {
            c.clear();
        }
        c.insert(r.id.to_owned(), t.id.clone());
        Ok(t.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn t(id: &str, secs: u64, live: bool) -> Track {
        Track {
            id: id.into(),
            title: format!("title {id}"),
            author: "channel".into(),
            duration_ms: secs * 1000,
            live,
            artwork_url: None,
        }
    }

    #[test]
    fn duration_tolerance() {
        assert!(duration_matches(200_000, 230_000));
        assert!(duration_matches(200_000, 170_000));
        assert!(!duration_matches(200_000, 231_000));
        assert!(!duration_matches(200_000, 169_000));
        assert!(duration_matches(0, 1));
    }

    #[test]
    fn pick_rules() {
        let v = vec![
            t("live0000000", 200, true),
            t("long0000000", 600, false),
            t("right000000", 205, false),
        ];
        // ISRC: the first non-live one whose duration fits.
        assert_eq!(pick(&v, 200_000, true).unwrap().id, "right000000");
        assert!(pick(&v[..2], 200_000, true).is_none());
        // Text: if none fits, the first non-live one (like LavaSrc).
        assert_eq!(pick(&v[..2], 200_000, false).unwrap().id, "long0000000");
        assert_eq!(pick(&v, 200_000, false).unwrap().id, "right000000");
        // If the duration is unknown, the first.
        assert_eq!(pick(&v, 0, true).unwrap().id, "long0000000");
        // A fitting one outside the window is not chosen.
        let mut long: Vec<Track> = (0..WINDOW)
            .map(|i| t(&format!("x{i:010}"), 900, false))
            .collect();
        long.push(t("late0000000", 200, false));
        assert_eq!(pick(&long, 200_000, false).unwrap().id, "x0000000000");
        assert!(pick(&[t("c", 1, true)], 0, false).is_none());
    }

    /// Fixed response per query; records the queries.
    struct Fake {
        responses: Vec<(String, Result<Vec<Track>, String>)>,
        queries: Mutex<Vec<String>>,
    }

    impl Searcher for Fake {
        fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>> {
            self.queries.lock().unwrap().push(query.to_owned());
            let c = self
                .responses
                .iter()
                .find(|(s, _)| s == query)
                .map(|(_, c)| c.clone())
                .unwrap_or(Ok(Vec::new()));
            Box::pin(async move { c })
        }
    }

    fn request(isrc: Option<&str>) -> MatchRequest<'_> {
        MatchRequest {
            id: "4uLU6hMCjMI75M1A2tKUQC",
            title: "Never Gonna Give You Up",
            author: "Rick Astley",
            duration_ms: 213_573,
            isrc,
        }
    }

    #[tokio::test]
    async fn isrc_first_then_text_and_cache() {
        let s = Fake {
            responses: vec![
                (
                    "\"GBARL9300135\"".into(),
                    Ok(vec![t("isrcvideo00", 214, false)]),
                ),
                (
                    "Never Gonna Give You Up Rick Astley".into(),
                    Ok(vec![t("textvideo00", 213, false)]),
                ),
            ],
            queries: Mutex::new(Vec::new()),
        };
        let m = Matcher::new();
        assert_eq!(
            m.match_track(&s, &request(Some("GBARL9300135")))
                .await
                .unwrap(),
            "isrcvideo00"
        );
        // Cache: no second search.
        assert_eq!(
            m.match_track(&s, &request(Some("GBARL9300135")))
                .await
                .unwrap(),
            "isrcvideo00"
        );
        assert_eq!(s.queries.lock().unwrap().len(), 1);
        // If the ISRC result does not fit the duration, the text search.
        let s2 = Fake {
            responses: vec![
                (
                    "\"GBARL9300135\"".into(),
                    Ok(vec![t("unrelated00", 30, false)]),
                ),
                (
                    "Never Gonna Give You Up Rick Astley".into(),
                    Ok(vec![
                        t("live0000000", 213, true),
                        t("textvideo00", 213, false),
                    ]),
                ),
            ],
            queries: Mutex::new(Vec::new()),
        };
        let m = Matcher::new();
        assert_eq!(
            m.match_track(&s2, &request(Some("GBARL9300135")))
                .await
                .unwrap(),
            "textvideo00"
        );
        assert_eq!(
            *s2.queries.lock().unwrap(),
            ["\"GBARL9300135\"", "Never Gonna Give You Up Rick Astley"]
        );
        assert_eq!(
            m.cached("4uLU6hMCjMI75M1A2tKUQC").as_deref(),
            Some("textvideo00")
        );
    }

    #[tokio::test]
    async fn not_found_is_error_and_not_cached() {
        let s = Fake {
            responses: vec![(
                "Never Gonna Give You Up Rick Astley".into(),
                Err("no network".into()),
            )],
            queries: Mutex::new(Vec::new()),
        };
        let m = Matcher::new();
        let e = m.match_track(&s, &request(None)).await.unwrap_err();
        assert!(e.contains("no network"), "{e}");
        let empty = Fake {
            responses: vec![],
            queries: Mutex::new(Vec::new()),
        };
        let e = m.match_track(&empty, &request(None)).await.unwrap_err();
        assert!(e.contains("no match found"), "{e}");
        assert!(m.cached("4uLU6hMCjMI75M1A2tKUQC").is_none());
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Slow searcher that counts searches.
    #[derive(Clone, Default)]
    struct Slow {
        calls: Arc<AtomicU32>,
    }

    impl Searcher for Slow {
        fn search<'a>(&'a self, _query: &'a str) -> BoxFuture<'a, Result<Vec<Track>, String>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(vec![Track {
                    id: "yt000000000".into(),
                    title: "Song".into(),
                    author: "Artist".into(),
                    duration_ms: 200_000,
                    live: false,
                    artwork_url: None,
                }])
            })
        }
    }

    fn query() -> MatchQuery {
        MatchQuery {
            id: "sp1".into(),
            title: "Song".into(),
            author: "Artist".into(),
            duration_ms: 200_000,
            isrc: None,
        }
    }

    #[tokio::test]
    async fn play_waits_for_prefetched_match_and_then_runs() {
        let m = Arc::new(Matcher::new());
        let s = Slow::default();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(m.prefetch(s.clone(), query(), move |k| tx.send(k.to_owned()).unwrap()));
        // Play command while the match is still in flight: same match, no second search.
        let k = m.match_track(&s, &query().as_request()).await.unwrap();
        assert_eq!(k, "yt000000000");
        assert_eq!(s.calls.load(Ordering::Relaxed), 1);
        assert_eq!(rx.recv().unwrap(), "yt000000000");
        // Cached now: prefetch only runs `then`.
        let (tx2, rx2) = std::sync::mpsc::channel();
        assert!(!m.prefetch(s.clone(), query(), move |k| tx2.send(k.to_owned()).unwrap()));
        assert_eq!(rx2.recv().unwrap(), "yt000000000");
        assert_eq!(s.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_prefetch_while_matching_runs_its_then_with_that_match() {
        let m = Arc::new(Matcher::new());
        let s = Slow::default();
        assert!(m.prefetch(s.clone(), query(), |_| {}));
        // Still searching: no second search, but this `then` (e.g. one that also fetches the
        // audio head) runs with the result.
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(!m.prefetch(s.clone(), query(), move |k| tx.send(k.to_owned()).unwrap()));
        let k = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(k) = rx.try_recv() {
                    break k;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(k, "yt000000000");
        assert_eq!(s.calls.load(Ordering::Relaxed), 1);
    }
}
