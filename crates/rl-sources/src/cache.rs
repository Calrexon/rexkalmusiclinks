//! The short-lived result cache the sources share: successful results kept for a while (bots
//! load the same link in autocomplete and again in `/play`), at most `limit` entries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Entries held by all [`TtlCache`]s of the process (expired ones count until they are purged).
static ENTRIES: AtomicUsize = AtomicUsize::new(0);

/// Entries currently held by all source result caches of the process (diagnostics).
pub fn entries() -> usize {
    ENTRIES.load(Ordering::Relaxed)
}

pub(crate) struct TtlCache<V> {
    /// `None`: the cache is off (nothing is kept).
    ttl: Option<Duration>,
    limit: usize,
    map: Mutex<HashMap<String, (Instant, V)>>,
    /// Where this cache's entry count is added ([`ENTRIES`]; tests use their own).
    gauge: &'static AtomicUsize,
}

impl<V: Clone> TtlCache<V> {
    /// Off until [`TtlCache::set_ttl`].
    pub fn new(limit: usize) -> Self {
        TtlCache {
            ttl: None,
            limit,
            map: Mutex::new(HashMap::new()),
            gauge: &ENTRIES,
        }
    }

    /// Keeps results for `ttl` (zero turns the cache off).
    pub fn set_ttl(&mut self, ttl: Duration) {
        self.ttl = Some(ttl).filter(|t| !t.is_zero());
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, (Instant, V)>> {
        self.map.lock().unwrap_or_else(|z| z.into_inner())
    }

    /// A result that has not expired.
    pub fn get(&self, key: &str) -> Option<V> {
        self.ttl?;
        self.lock()
            .get(key)
            .filter(|(expires, _)| *expires > Instant::now())
            .map(|(_, v)| v.clone())
    }

    /// Keeps `value`. When full, expired entries go first, then everything.
    pub fn put(&self, key: impl Into<String>, value: V) {
        let Some(ttl) = self.ttl else {
            return;
        };
        let now = Instant::now();
        let mut h = self.lock();
        let before = h.len();
        if h.len() >= self.limit {
            h.retain(|_, (expires, _)| *expires > now);
            if h.len() >= self.limit {
                h.clear();
            }
        }
        h.insert(key.into(), (now + ttl, value));
        let after = h.len();
        if after > before {
            self.gauge.fetch_add(after - before, Ordering::Relaxed);
        } else {
            self.gauge.fetch_sub(before - after, Ordering::Relaxed);
        }
    }
}

impl<V> Drop for TtlCache<V> {
    fn drop(&mut self) {
        let n = self
            .map
            .get_mut()
            .map_or_else(|z| z.into_inner().len(), |m| m.len());
        self.gauge.fetch_sub(n, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_expiry_and_limit() {
        let mut c = TtlCache::new(2);
        c.put("a", 1);
        assert_eq!(c.get("a"), None, "off until a ttl is set");
        c.set_ttl(Duration::from_secs(60));
        c.put("a", 1);
        c.put("b", 2);
        assert_eq!(c.get("a"), Some(1));
        c.put("c", 3); // full: cleared, then c
        assert_eq!((c.get("a"), c.get("c")), (None, Some(3)));
        c.set_ttl(Duration::from_nanos(1));
        c.put("d", 4);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(c.get("d"), None);
    }

    #[test]
    fn gauge_counts_entries() {
        static G: AtomicUsize = AtomicUsize::new(0);
        let n = || G.load(Ordering::Relaxed);
        let mut c = TtlCache::new(3);
        c.gauge = &G;
        c.put("a", 1);
        assert_eq!(n(), 0, "off: nothing kept");
        c.set_ttl(Duration::from_secs(60));
        c.put("a", 1);
        c.put("b", 2);
        assert_eq!(n(), 2);
        c.put("a", 3); // replaced, not counted twice
        assert_eq!(n(), 2);
        c.put("c", 4);
        assert_eq!(n(), 3);
        c.put("d", 5); // full, nothing expired: cleared, then d
        assert_eq!(n(), 1);
        drop(c);
        assert_eq!(n(), 0, "dropped");

        let mut c = TtlCache::new(2);
        c.gauge = &G;
        c.set_ttl(Duration::from_nanos(1));
        c.put("a", 1);
        c.put("b", 2);
        assert_eq!(n(), 2, "expired entries count until purged");
        std::thread::sleep(Duration::from_millis(2));
        c.set_ttl(Duration::from_secs(60));
        c.put("c", 3); // full: the expired a and b are purged, then c
        assert_eq!(n(), 1);
        c.put("d", 4);
        assert_eq!(n(), 2);
        drop(c);
        assert_eq!(n(), 0);
    }
}
