//! Values resolved ahead of time (audio urls before the play command arrives).
//!
//! The bot loads a track (`loadtracks`) and sends the play command ~0.1–0.3 s later. Resolving the
//! audio url takes 135–450 ms on the live system, so it is started in the background at load time
//! and the play command picks up the result (or waits for the in-flight resolution instead of
//! starting a second one).
//!
//! - Shared between clones (`Arc`).
//! - An entry is used once: [`Prefetch::take`] removes it once the resolution has finished, so a
//!   later call (e.g. refreshing an expired url) resolves fresh. While it is still in flight the
//!   entry stays, so a second `start` for the same key (the bot loads a track twice in a row)
//!   does not start a duplicate resolution.
//! - Entries expire after the time-to-live; failed resolutions are not returned (the caller
//!   resolves itself).
//! - At most `capacity` entries; when full, expired ones are dropped and, if still full, the
//!   oldest one (a guess that was never played, most likely).
//! - At most `capacity` resolutions run at once, counted by their tasks: an entry dropped from
//!   the map does not stop its task, so it still counts until it ends. With that many running a
//!   new one is not started.
//! - [`Prefetch::start_within`] replaces an entry older than a given age: a value needed later
//!   (the next track of a playlist) must not expire before it is used.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};

/// The resolution, awaitable by both the background task and the play command.
type Cell<T> = Shared<BoxFuture<'static, Result<T, String>>>;
/// Key → (when started, resolution, taken: a play command is waiting for it).
type Entries<T> = Arc<Mutex<HashMap<String, (Instant, Cell<T>, bool)>>>;

pub struct Prefetch<T> {
    entries: Entries<T>,
    /// Resolutions whose task is still running, in the map or not: an entry dropped from the map
    /// (expired, replaced, taken after expiry, evicted) does not stop its task.
    running: Arc<AtomicUsize>,
    ttl: Duration,
    capacity: usize,
}

/// Counts a running resolution down when its task ends (also if the task is dropped).
struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl<T> Clone for Prefetch<T> {
    fn clone(&self) -> Self {
        Prefetch {
            entries: self.entries.clone(),
            running: self.running.clone(),
            ttl: self.ttl,
            capacity: self.capacity,
        }
    }
}

impl<T: Clone + Send + Sync + 'static> Prefetch<T> {
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Prefetch {
            entries: Arc::default(),
            running: Arc::default(),
            ttl,
            capacity,
        }
    }

    /// Starts resolving `key` in the background (tokio task) unless a fresh entry already exists.
    /// Returns whether a new resolution was started.
    pub fn start<F>(&self, key: &str, resolve: F) -> bool
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        self.start_within(key, self.ttl, resolve)
    }

    /// [`Prefetch::start`], keeping an existing entry only if it is younger than `max_age`: an
    /// older one is replaced (it would expire before the value is used), and so is one that
    /// failed.
    pub fn start_within<F>(&self, key: &str, max_age: Duration, resolve: F) -> bool
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        let cell: Cell<T> = {
            let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            // A failed resolution is not kept: asking again (the next track prepared once more
            // near the end of the current one) tries again.
            // One a play command is waiting for is kept too (it is about to be used).
            if m.get(key).is_some_and(|(t, c, taken)| {
                *taken
                    || (now.duration_since(*t) < max_age.min(self.ttl)
                        && !matches!(c.peek(), Some(Err(_))))
            }) {
                return false;
            }
            // At most `capacity` resolutions at once, counting those no longer in the map.
            if self.running.load(Ordering::Relaxed) >= self.capacity {
                return false;
            }
            if m.len() >= self.capacity && !m.contains_key(key) {
                m.retain(|_, (t, _, _)| now.duration_since(*t) < self.ttl);
                if m.len() >= self.capacity
                    && let Some(oldest) = m
                        .iter()
                        .min_by_key(|(_, (t, _, _))| *t)
                        .map(|(k, _)| k.clone())
                {
                    m.remove(&oldest);
                }
            }
            // A panic becomes an error: a panicked `Shared` would panic every later poll and
            // `peek`, and its driver below might never end (keeping its `running` count).
            let resolve = std::panic::AssertUnwindSafe(resolve)
                .catch_unwind()
                .map(|r| r.unwrap_or_else(|_| Err("resolution panicked".to_owned())));
            let cell: Cell<T> = resolve.boxed().shared();
            m.insert(key.to_owned(), (now, cell.clone(), false));
            // Counted under the map lock, so two starts cannot both pass the check above.
            self.running.fetch_add(1, Ordering::Relaxed);
            cell
        };
        // Drive it now, without waiting for the play command.
        let running = Running(self.running.clone());
        tokio::spawn(async move {
            let _running = running;
            let _ = cell.await;
        });
        true
    }

    /// The prefetched value for `key`, waiting if it is still being resolved. `None` if there is
    /// no fresh entry or the resolution failed. The entry is removed either way (after waiting).
    pub async fn take(&self, key: &str) -> Option<T> {
        let (started, cell) = {
            let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
            let (t, cell, taken) = m.get_mut(key)?;
            if t.elapsed() >= self.ttl {
                m.remove(key);
                return None;
            }
            // From now on [`Self::peek`] does not offer it for more work.
            *taken = true;
            (*t, cell.clone())
        };
        // Waits for the same in-flight resolution if it has not finished.
        let r = cell.await.ok();
        // Remove only this entry (a newer one may have replaced it after expiry).
        let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if m.get(key).is_some_and(|(t, _, _)| *t == started) {
            m.remove(key);
        }
        r
    }

    /// The fresh entry for `key` (resolved or still running), left in place: for work that needs
    /// the value too (e.g. fetching the start of an audio url) without taking it from the play
    /// command. `None` once a play command is taking it.
    pub fn peek(&self, key: &str) -> Option<Cell<T>> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .filter(|(t, _, taken)| t.elapsed() < self.ttl && !taken)
            .map(|(_, c, _)| c.clone())
    }

    /// Whether a fresh entry for `key` exists (resolved or still running).
    pub fn has(&self, key: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .is_some_and(|(t, _, _)| t.elapsed() < self.ttl)
    }

    /// Number of entries (tests and diagnostics).
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn take_waits_for_in_flight_and_is_used_once() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 8);
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        assert!(p.start("a", async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.fetch_add(1, Ordering::Relaxed);
            Ok(7)
        }));
        // A second start for the same key while fresh does nothing.
        assert!(!p.start("a", async { Ok(8) }));
        assert_eq!(p.take("a").await, Some(7));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // Used once.
        assert_eq!(p.take("a").await, None);
        assert!(p.is_empty());
    }

    #[tokio::test]
    async fn no_duplicate_start_while_take_waits() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 8);
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        p.start("a", async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.fetch_add(1, Ordering::Relaxed);
            Ok(1)
        });
        let q = p.clone();
        let waiting = tokio::spawn(async move { q.take("a").await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        // The bot loads the same track again while play is waiting: no second resolution.
        let c2 = calls.clone();
        assert!(!p.start("a", async move {
            c2.fetch_add(1, Ordering::Relaxed);
            Ok(2)
        }));
        assert_eq!(waiting.await.unwrap(), Some(1));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(p.is_empty(), "removed after use");
    }

    #[tokio::test]
    async fn failures_and_expiry_are_not_returned() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_millis(30), 8);
        p.start("bad", async { Err("403".into()) });
        assert_eq!(p.take("bad").await, None);
        p.start("old", async { Ok(1) });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(p.take("old").await, None);
        // An expired entry can be started again.
        assert!(p.start("x", async { Ok(2) }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(p.start("x", async { Ok(3) }));
        assert_eq!(p.take("x").await, Some(3));
    }

    #[tokio::test]
    async fn when_full_the_oldest_goes() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 2);
        assert!(p.start("a", async { Ok(1) }));
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(p.start("b", async { Ok(2) }));
        assert!(p.start("c", async { Ok(3) }));
        assert_eq!(p.len(), 2);
        assert_eq!(p.take("a").await, None);
        assert_eq!(p.take("c").await, Some(3));
        // Clones share entries.
        let q = p.clone();
        assert_eq!(q.take("b").await, Some(2));
        assert!(p.is_empty());
    }

    #[tokio::test]
    async fn when_full_of_running_resolutions_nothing_new_starts() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 2);
        assert!(p.start("a", std::future::pending()));
        assert!(p.start("b", std::future::pending()));
        // Both still running: dropping one would not stop its task.
        assert!(!p.start("c", async { Ok(3) }));
        assert_eq!(p.len(), 2);
        assert!(p.peek("c").is_none());
    }

    #[tokio::test]
    async fn an_expired_resolution_still_running_counts() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_millis(20), 1);
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        assert!(p.start("a", async move {
            let _ = wait.await;
            Ok(1)
        }));
        tokio::time::sleep(Duration::from_millis(40)).await;
        // `a` expired and would be dropped from the map, but its task goes on.
        assert!(!p.start("b", async { Ok(2) }));
        assert!(p.take("a").await.is_none());
        assert!(!p.start("b", async { Ok(2) }));
        // Once it ends there is room again.
        done.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(p.start("b", async { Ok(2) }));
        assert_eq!(p.take("b").await, Some(2));
    }

    #[tokio::test]
    async fn a_failed_resolution_is_tried_again() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 8);
        assert!(p.start("a", async { Err("429".into()) }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Young, but failed: asked again, it starts again.
        assert!(p.start_within("a", Duration::from_secs(30), async { Ok(2) }));
        assert_eq!(p.take("a").await, Some(2));
    }

    #[tokio::test]
    async fn one_being_taken_is_not_offered_or_started_again() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 8);
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        assert!(p.start("a", async move {
            let _ = wait.await;
            Ok(1)
        }));
        let q = p.clone();
        let taking = tokio::spawn(async move { q.take("a").await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // The play command waits for it: no more work on it, and no second resolution.
        assert!(p.peek("a").is_none());
        assert!(!p.start_within("a", Duration::ZERO, async { Ok(2) }));
        done.send(()).unwrap();
        assert_eq!(taking.await.unwrap(), Some(1));
    }

    #[tokio::test]
    async fn a_panic_is_an_error() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 1);
        assert!(p.start("a", async { panic!("bug") }));
        assert_eq!(p.take("a").await, None);
        // Its running count was given back.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(p.start("b", async { Ok(2) }));
    }

    #[tokio::test]
    async fn an_entry_older_than_asked_is_replaced() {
        let p: Prefetch<u32> = Prefetch::new(Duration::from_secs(60), 8);
        assert!(p.start("a", async { Ok(1) }));
        // Young enough: kept.
        assert!(!p.start_within("a", Duration::from_secs(30), async { Ok(2) }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Older than asked (but not expired): replaced.
        assert!(p.start_within("a", Duration::from_millis(50), async { Ok(3) }));
        assert_eq!(p.peek("a").unwrap().await, Ok(3));
        // `peek` leaves it for the play command.
        assert_eq!(p.take("a").await, Some(3));
        assert!(p.peek("a").is_none());
    }
}
