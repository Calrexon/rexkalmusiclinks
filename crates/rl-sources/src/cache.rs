//! The short-lived result cache the sources share: successful results kept for a while (bots
//! load the same link in autocomplete and again in `/play`), at most `limit` entries.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) struct TtlCache<V> {
    /// `None`: the cache is off (nothing is kept).
    ttl: Option<Duration>,
    limit: usize,
    map: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> TtlCache<V> {
    /// Off until [`TtlCache::set_ttl`].
    pub fn new(limit: usize) -> Self {
        TtlCache {
            ttl: None,
            limit,
            map: Mutex::new(HashMap::new()),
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
        if h.len() >= self.limit {
            h.retain(|_, (expires, _)| *expires > now);
            if h.len() >= self.limit {
                h.clear();
            }
        }
        h.insert(key.into(), (now + ttl, value));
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
}
