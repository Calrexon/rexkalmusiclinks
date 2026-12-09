//! Short-lived cache of `/v4/loadtracks` results.
//!
//! Bots often load the same identifier twice within seconds: a link once to check it and again
//! to play it, a search once for autocomplete and again when it is sent. On the hosted node about
//! a third of all loads repeated an identifier within a minute, each costing ~0.4 s. A result is
//! kept for [`TTL`]; a load arriving while the same one is still running waits for it instead of
//! asking YouTube or Spotify again.
//!
//! Only track info is kept (titles, ids, lists), never audio. Errors and empty results are not
//! kept, so a retry asks again. The cache is bounded by entries and by the tracks it holds.
//!
//! A load runs in its own task: the request that started it may go (the route is dropped when
//! the client leaves), and a load left half-way would hold what it holds (a source's token lock)
//! and fail its timeouts when picked up again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};

use crate::loader::LoadResult;

/// How long a result is reused.
pub const TTL: Duration = Duration::from_secs(60);
/// Most results kept.
pub const MAX_ENTRIES: usize = 512;
/// Most tracks held over all results (a track is a few hundred bytes).
pub const MAX_TRACKS: usize = 5000;

type Load = Shared<BoxFuture<'static, LoadResult>>;

struct Entry {
    id: u64,
    created: Instant,
    load: Load,
    /// Tracks in the result; 0 while the load runs.
    tracks: usize,
    /// The result has been looked at (kept with its size, or dropped): by the load's task or a
    /// request waiting for it, whichever sees it first.
    settled: bool,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    next_id: u64,
}

#[derive(Default)]
pub struct LoadCache {
    inner: Arc<Mutex<Inner>>,
}

/// Tracks of a result worth keeping; `None` for empty and error results.
fn size(r: &LoadResult) -> Option<usize> {
    match r {
        LoadResult::Track(_) => Some(1),
        LoadResult::Search(v) => Some(v.len()),
        LoadResult::Playlist(p) => Some(p.tracks.len()),
        LoadResult::Empty | LoadResult::Error(_) => None,
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|z| z.into_inner())
}

/// Keeps the result of load `id` with its size, or drops it (errors, empty). Done once, by
/// whichever sees the result first: the load's own task or a request waiting for it.
fn settle(inner: &Mutex<Inner>, key: &str, id: u64, result: &LoadResult) {
    let mut inner = lock(inner);
    let unsettled = inner
        .entries
        .get(key)
        .is_some_and(|e| e.id == id && !e.settled);
    if !unsettled {
        return;
    }
    match size(result) {
        Some(n) => {
            if let Some(e) = inner.entries.get_mut(key) {
                e.tracks = n;
                e.settled = true;
            }
            LoadCache::trim(&mut inner, 0);
        }
        None => {
            inner.entries.remove(key);
        }
    }
}

impl LoadCache {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    /// The result for `key`: a fresh kept one, the one being loaded now, or `load()`'s. The flag
    /// says whether it came from the cache (or an identical load already running).
    pub async fn get_or_load(
        &self,
        key: &str,
        load: impl FnOnce() -> BoxFuture<'static, LoadResult>,
    ) -> (LoadResult, bool) {
        let (fut, id, hit) = {
            let mut inner = self.lock();
            match inner.entries.get(key) {
                Some(e) if e.created.elapsed() < TTL => (e.load.clone(), e.id, true),
                _ => {
                    // Room for it now: loads whose requests all went never reach the end below.
                    inner.entries.remove(key);
                    Self::trim(&mut inner, 1);
                    inner.next_id += 1;
                    let id = inner.next_id;
                    // A panic becomes an error answer, not a poisoned entry.
                    let fut = std::panic::AssertUnwindSafe(load())
                        .catch_unwind()
                        .map(|r| r.unwrap_or_else(|_| LoadResult::Error("the load failed".into())))
                        .boxed()
                        .shared();
                    let (driver, cache, k) = (fut.clone(), self.inner.clone(), key.to_owned());
                    tokio::spawn(async move {
                        let result = driver.await;
                        settle(&cache, &k, id, &result);
                    });
                    inner.entries.insert(
                        key.to_owned(),
                        Entry {
                            id,
                            created: Instant::now(),
                            load: fut.clone(),
                            tracks: 0,
                            settled: false,
                        },
                    );
                    (fut, id, false)
                }
            }
        };
        let result = fut.await;
        settle(&self.inner, key, id, &result);
        (result, hit)
    }

    /// Drops expired results, then the oldest until the bounds hold with `room` more entries.
    /// A load still running that is dropped goes on for the requests waiting on it; its result
    /// is just not kept.
    fn trim(inner: &mut Inner, room: usize) {
        inner.entries.retain(|_, e| e.created.elapsed() < TTL);
        let mut total: usize = inner.entries.values().map(|e| e.tracks).sum();
        while inner.entries.len() + room > MAX_ENTRIES || total > MAX_TRACKS {
            let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.created)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(e) = inner.entries.remove(&oldest) {
                total -= e.tracks;
            }
        }
    }

    /// Results kept (tests).
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::track::{SourceName, Track};

    fn track(id: &str) -> Track {
        Track {
            source: SourceName::YouTube,
            id: id.into(),
            title: String::new(),
            author: String::new(),
            duration_ms: 1000,
            live: false,
            artwork_url: None,
            isrc: None,
            uri: None,
            container: None,
        }
    }

    fn loader(
        calls: &Arc<AtomicUsize>,
        r: LoadResult,
    ) -> impl FnOnce() -> BoxFuture<'static, LoadResult> + use<> {
        let calls = calls.clone();
        move || {
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                r
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn repeats_and_concurrent_loads_share_one() {
        let c = LoadCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let r = LoadResult::Track(track("a"));
        let (a, b) = tokio::join!(
            c.get_or_load("x", loader(&calls, r.clone())),
            c.get_or_load("x", loader(&calls, r.clone())),
        );
        assert_eq!((a.0.clone(), a.1), (r.clone(), false));
        assert_eq!((b.0, b.1), (r.clone(), true));
        assert_eq!(
            c.get_or_load("x", loader(&calls, r.clone())).await,
            (r, true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn errors_and_empty_are_not_kept() {
        let c = LoadCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        for r in [LoadResult::Error("no".into()), LoadResult::Empty] {
            c.get_or_load("x", loader(&calls, r.clone())).await;
            assert!(c.is_empty());
            assert!(!c.get_or_load("x", loader(&calls, r)).await.1);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    /// A load that waits for `rx`, then gives `r`.
    fn held(
        rx: tokio::sync::oneshot::Receiver<()>,
        r: LoadResult,
    ) -> impl FnOnce() -> BoxFuture<'static, LoadResult> {
        move || {
            async move {
                let _ = rx.await;
                r
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn the_result_is_settled_when_the_first_request_went() {
        let calls = Arc::new(AtomicUsize::new(0));
        for (r, kept) in [
            (LoadResult::Error("no".into()), 0),
            (
                LoadResult::Search((0..10).map(|i| track(&i.to_string())).collect()),
                10,
            ),
        ] {
            let c = LoadCache::default();
            let (tx, rx) = tokio::sync::oneshot::channel();
            // The request that starts the load leaves before it ends.
            let first = c.get_or_load("x", held(rx, r.clone()));
            assert!(first.now_or_never().is_none());
            tx.send(()).unwrap();
            // Another one finishes it: the error is not kept, the result is kept with its size.
            assert!(c.get_or_load("x", loader(&calls, r)).await.1);
            assert_eq!(c.len(), usize::from(kept > 0));
            let tracks: usize = c.lock().entries.values().map(|e| e.tracks).sum();
            assert_eq!(tracks, kept);
        }
    }

    #[tokio::test]
    async fn a_load_goes_on_when_its_request_went() {
        let c = LoadCache::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let r = LoadResult::Search((0..3).map(|i| track(&i.to_string())).collect());
        let first = c.get_or_load("x", held(rx, r.clone()));
        assert!(first.now_or_never().is_none());
        tx.send(()).unwrap();
        // Nobody waits for it, yet it finishes and is kept with its size.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let tracks: usize = c.lock().entries.values().map(|e| e.tracks).sum();
        assert_eq!(tracks, 3);
        let calls = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            c.get_or_load("x", loader(&calls, r.clone())).await,
            (r, true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_panicking_load_is_an_error_not_kept() {
        let c = LoadCache::default();
        let (r, hit) = c.get_or_load("x", || async { panic!("bug") }.boxed()).await;
        assert!(matches!(r, LoadResult::Error(_)) && !hit);
        assert!(c.is_empty());
    }

    #[tokio::test]
    async fn bounded_by_entries_also_while_loading() {
        let c = LoadCache::default();
        let mut senders = Vec::new();
        for i in 0..MAX_ENTRIES + 5 {
            let (tx, rx) = tokio::sync::oneshot::channel();
            senders.push(tx);
            let key = i.to_string();
            let load = c.get_or_load(&key, held(rx, LoadResult::Empty));
            // Started, then the client left.
            assert!(load.now_or_never().is_none());
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        // The oldest went.
        assert!(!c.lock().entries.contains_key("0"));
    }

    #[tokio::test]
    async fn bounded_by_tracks() {
        let c = LoadCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let big = LoadResult::Search((0..MAX_TRACKS / 2).map(|i| track(&i.to_string())).collect());
        for k in ["a", "b", "c"] {
            c.get_or_load(k, loader(&calls, big.clone())).await;
        }
        // The oldest went to make room.
        assert_eq!(c.len(), 2);
        assert!(!c.get_or_load("a", loader(&calls, big)).await.1);
    }
}
