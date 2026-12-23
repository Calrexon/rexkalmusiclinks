//! The proxy pool: the last route of YouTube audio on hosted servers. The hosted service hands
//! out a list of proxies (`GET …/internal/proxies`, fetched by the `rezaletlink` binary, which
//! calls [`ProxyPool::set`]); a resolve uses it only when every earlier route (direct, then
//! `youtube_proxy` if set) failed in that same resolve and at least one of them was refused by
//! address ([`crate::youtube::YouTube::resolve_audio_url`]). At most [`PICKS_PER_RESOLVE`] pool
//! proxies are tried per resolve, round-robin over the ones that are not resting.
//!
//! A proxy YouTube refuses rests ([`RestTimes::refused_first`], doubling per refusal in a row up
//! to [`RestTimes::refused_max`]; a success clears it); one that cannot be reached rests
//! [`RestTimes::unreachable`]. Each proxy gets its own clients ([`PoolClient`]: connection pools,
//! visitor id, resolve permits), made on first use and dropped when it leaves the list; at most
//! [`MAX_CLIENTS`] are kept (the least recently used one that no track holds goes first).
//!
//! The list lives in memory only. Proxy addresses, user names and passwords are never logged or
//! written anywhere: logs and the report name a proxy by its id (`pool_id`). Errors a download or
//! stream may read (whose text decides how a stream recovers: "403", "404", …) say "pool proxy"
//! without the id, so no id can change how they are read; only the final "no playable audio
//! url" summary of a resolve names the proxies it tried ("through pool proxy #12").

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tracing::info;

use crate::download::{DownloadError, HttpClient};
use crate::innertube::InnerTube;
use crate::outbound::Proxy;
use crate::youtube::RouteSession;

/// Pool proxies tried in one resolve at most.
pub const PICKS_PER_RESOLVE: usize = 2;
/// Live proxy clients kept at most ([`PoolClient`]).
pub const MAX_CLIENTS: usize = 64;
/// Proxies in the report at most (the most recently used).
pub const MAX_REPORTED: usize = 2000;
/// Proxies whose counters are kept at most (the least recently used go first).
const MAX_STATS: usize = 8192;

/// How long a pool proxy rests after a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestTimes {
    /// After YouTube refused it; doubles per refusal in a row, up to `refused_max`.
    pub refused_first: Duration,
    pub refused_max: Duration,
    /// After the proxy itself could not be reached (connection, handshake).
    pub unreachable: Duration,
}

impl Default for RestTimes {
    fn default() -> Self {
        RestTimes {
            refused_first: Duration::from_secs(30 * 60),
            refused_max: Duration::from_secs(6 * 3600),
            unreachable: Duration::from_secs(10 * 60),
        }
    }
}

/// What one try of a pool proxy gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// YouTube refused the proxy's address (probe 403, bot check, 429).
    Refused,
    /// The proxy itself could not be reached.
    Unreachable,
}

/// The clients of one pool proxy: an InnerTube client on its own connection pool with its own
/// visitor id and resolve permits, and a download client. Made when the proxy is first used;
/// tracks downloading through it hold it ([`crate::outbound::RouteCell`]).
pub struct PoolClient {
    id: u32,
    proxy: Proxy,
    /// It left the list (or the pool was switched off): tracks on it resolve again.
    gone: AtomicBool,
    resolver: OnceLock<Resolver>,
    download: OnceLock<HttpClient>,
}

/// The resolve side of a [`PoolClient`].
pub(crate) struct Resolver {
    pub(crate) it: InnerTube,
    pub(crate) session: RouteSession,
}

impl std::fmt::Debug for PoolClient {
    // The id only: never the proxy's address or credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolClient").field("id", &self.id).finish()
    }
}

impl PoolClient {
    fn new(id: u32, proxy: Proxy) -> Self {
        PoolClient {
            id,
            proxy,
            gone: AtomicBool::new(false),
            resolver: OnceLock::new(),
            download: OnceLock::new(),
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    /// Whether the proxy left the list (or the pool was switched off).
    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    /// The resolve side, made by `make` on first use.
    pub(crate) fn resolver(
        &self,
        make: impl FnOnce(&Proxy) -> Result<Resolver, String>,
    ) -> Result<&Resolver, String> {
        if let Some(r) = self.resolver.get() {
            return Ok(r);
        }
        let r = make(&self.proxy)?;
        // Another caller may have made one meanwhile: the first one stays.
        let _ = self.resolver.set(r);
        Ok(self.resolver.get().expect("just set"))
    }

    /// The download client (its own connection pool), made on first use.
    pub(crate) fn download_client(&self) -> Result<HttpClient, DownloadError> {
        if let Some(c) = self.download.get() {
            return Ok(c.clone());
        }
        let c = crate::download::build_client(crate::outbound::Connector::pool_proxy(
            false,
            self.proxy.clone(),
            Default::default(),
        ))?;
        let _ = self.download.set(c);
        Ok(self.download.get().expect("just set").clone())
    }
}

/// One proxy of the current list.
struct Listed {
    proxy: Proxy,
    client: Option<Arc<PoolClient>>,
    /// Last time its client was asked for.
    used: Instant,
}

/// What a proxy did since the process started (kept when it leaves the list).
struct Stats {
    ok: u64,
    refused: u64,
    unreachable: u64,
    rest_until: Option<Instant>,
    /// The last refusal rest; `None` after a success.
    last_rest: Option<Duration>,
    /// When it was last tried, as [`Inner::uses`] counted (no two the same, unlike an
    /// `Instant`).
    used: u64,
}

impl Stats {
    fn resting(&self, now: Instant) -> bool {
        self.rest_until.is_some_and(|u| now < u)
    }
}

/// A read of one proxy's counters ([`ProxyPool::stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    pub ok: u64,
    pub refused: u64,
    pub unreachable: u64,
    /// The rest it is in now and how long it was set for (refusals double it).
    pub resting: Option<Duration>,
}

#[derive(Default)]
struct Inner {
    enabled: bool,
    /// The listed ids, in the service's order (round-robin goes along it).
    order: Vec<u32>,
    listed: HashMap<u32, Listed>,
    stats: HashMap<u32, Stats>,
    /// Where the next round-robin pick starts in `order`.
    cursor: usize,
    /// Tries counted so far ([`Stats::used`]).
    uses: u64,
}

/// The pool: the current list, each proxy's clients, rests and counters.
pub struct ProxyPool {
    inner: Mutex<Inner>,
    times: RestTimes,
    max_clients: usize,
    /// Something keeps this pool's list (a hosted server's fetcher): the pool route exists on
    /// this server, whether or not the list is empty now ([`ProxyPool::mark_configured`]).
    configured: AtomicBool,
}

impl std::fmt::Debug for ProxyPool {
    // Counts only.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.lock();
        f.debug_struct("ProxyPool")
            .field("enabled", &g.enabled)
            .field("proxies", &g.order.len())
            .finish()
    }
}

impl Default for ProxyPool {
    fn default() -> Self {
        ProxyPool::new()
    }
}

static SHARED: LazyLock<Arc<ProxyPool>> = LazyLock::new(|| Arc::new(ProxyPool::new()));

/// The process-wide pool: the YouTube client and the downloaders use it unless given their own
/// ([`crate::youtube::YouTube::with_proxy_pool`], [`crate::download::Downloader::with_proxy_pool`]).
/// Empty (and so unused) until [`ProxyPool::set`] fills it.
pub fn shared() -> Arc<ProxyPool> {
    SHARED.clone()
}

impl ProxyPool {
    pub fn new() -> Self {
        ProxyPool {
            inner: Mutex::default(),
            times: RestTimes::default(),
            max_clients: MAX_CLIENTS,
            configured: AtomicBool::new(false),
        }
    }

    /// The pool route exists on this server: something will keep the list (a hosted server's
    /// fetcher calls this once, when it starts). Self-hosted servers never call it.
    pub fn mark_configured(&self) {
        self.configured.store(true, Ordering::Relaxed);
    }

    /// Whether [`ProxyPool::mark_configured`] was called: the pool route exists here (its list
    /// may still be empty or switched off for now).
    pub fn is_configured(&self) -> bool {
        self.configured.load(Ordering::Relaxed)
    }

    /// Other rest lengths (tests: short ones).
    pub fn with_rest_times(mut self, times: RestTimes) -> Self {
        self.times = times;
        self
    }

    /// Another limit of live clients (tests).
    #[doc(hidden)]
    pub fn with_max_clients(mut self, n: usize) -> Self {
        self.max_clients = n.max(1);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Replaces the list (`enabled` false: no pool, whatever `proxies` holds). A proxy whose id
    /// and address stay keeps its clients; one that left the list (or changed its address) loses
    /// them, and the tracks on it resolve again. Rests and counters are kept by id. Returns
    /// whether anything changed (then one info line says so).
    pub fn set(&self, enabled: bool, proxies: Vec<(u32, Proxy)>) -> bool {
        let mut seen = std::collections::HashSet::new();
        let proxies: Vec<(u32, Proxy)> = if enabled {
            proxies
                .into_iter()
                .filter(|(id, _)| seen.insert(*id))
                .collect()
        } else {
            Vec::new()
        };
        let mut g = self.lock();
        let same = g.enabled == enabled
            && g.order.len() == proxies.len()
            && proxies
                .iter()
                .zip(&g.order)
                .all(|((id, p), old)| id == old && g.listed.get(id).is_some_and(|l| l.proxy == *p));
        if same {
            return false;
        }
        let now = Instant::now();
        let mut listed = HashMap::with_capacity(proxies.len());
        let mut order = Vec::with_capacity(proxies.len());
        for (id, proxy) in proxies {
            order.push(id);
            let kept = match g.listed.remove(&id) {
                Some(l) if l.proxy == proxy => Some(l),
                // Its address changed: the old clients are gone.
                Some(l) => {
                    if let Some(c) = &l.client {
                        c.gone.store(true, Ordering::Relaxed);
                    }
                    None
                }
                None => None,
            };
            let entry = kept.unwrap_or(Listed {
                proxy,
                client: None,
                used: now,
            });
            listed.insert(id, entry);
        }
        // Left the list.
        for old in g.listed.values() {
            if let Some(c) = &old.client {
                c.gone.store(true, Ordering::Relaxed);
            }
        }
        g.listed = listed;
        g.order = order;
        g.enabled = enabled;
        g.cursor = 0;
        let n = g.order.len();
        drop(g);
        info!(
            "proxy pool: {n} {}, {}",
            if n == 1 { "proxy" } else { "proxies" },
            if enabled { "on" } else { "off" }
        );
        true
    }

    /// Whether the pool is on with at least one proxy.
    pub fn is_active(&self) -> bool {
        let g = self.lock();
        g.enabled && !g.order.is_empty()
    }

    /// Proxies listed now (0 when switched off).
    pub fn len(&self) -> usize {
        self.lock().order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Up to `n` proxies for one resolve, round-robin over the ones not resting; empty when all
    /// rest (the pool is skipped).
    pub(crate) fn picks(&self, n: usize) -> Vec<u32> {
        let now = Instant::now();
        let mut g = self.lock();
        let len = g.order.len();
        if !g.enabled || len == 0 {
            return Vec::new();
        }
        let start = g.cursor % len;
        let mut out = Vec::with_capacity(n);
        let mut first = None;
        for i in 0..len {
            let at = (start + i) % len;
            let id = g.order[at];
            if g.stats.get(&id).is_some_and(|s| s.resting(now)) {
                continue;
            }
            first.get_or_insert(at);
            out.push(id);
            if out.len() >= n {
                break;
            }
        }
        if let Some(at) = first {
            g.cursor = at + 1;
        }
        out
    }

    /// The clients of listed proxy `id`, made now if it has none (evicting the least recently
    /// used client no track holds when [`MAX_CLIENTS`] are live). `None` when it is not listed
    /// (or the pool is off).
    pub fn client(&self, id: u32) -> Option<Arc<PoolClient>> {
        let now = Instant::now();
        let mut g = self.lock();
        if !g.enabled {
            return None;
        }
        let live = g.listed.values().filter(|l| l.client.is_some()).count();
        let entry = g.listed.get_mut(&id)?;
        entry.used = now;
        if let Some(c) = &entry.client {
            return Some(c.clone());
        }
        let client = Arc::new(PoolClient::new(id, entry.proxy.clone()));
        entry.client = Some(client.clone());
        if live >= self.max_clients {
            // Only the list holds it: no track and no resolve uses it.
            let idle = g
                .listed
                .iter()
                .filter(|(other, l)| {
                    **other != id && l.client.as_ref().is_some_and(|c| Arc::strong_count(c) == 1)
                })
                .min_by_key(|(_, l)| l.used)
                .map(|(other, _)| *other);
            if let Some(other) = idle
                && let Some(l) = g.listed.get_mut(&other)
            {
                l.client = None;
            }
        }
        Some(client)
    }

    /// Live clients now (tests and diagnostics).
    pub fn live_clients(&self) -> usize {
        self.lock()
            .listed
            .values()
            .filter(|l| l.client.is_some())
            .count()
    }

    /// A resolve is about to try proxy `id`: its counters start, and its first use is logged.
    pub(crate) fn tried(&self, id: u32) {
        let now = Instant::now();
        let mut g = self.lock();
        g.uses += 1;
        let used = g.uses;
        if let Some(s) = g.stats.get_mut(&id) {
            s.used = used;
            return;
        }
        if g.stats.len() >= MAX_STATS
            && let Some(old) = g
                .stats
                .iter()
                .filter(|(_, s)| !s.resting(now))
                .min_by_key(|(_, s)| s.used)
                .map(|(k, _)| *k)
        {
            g.stats.remove(&old);
        }
        g.stats.insert(
            id,
            Stats {
                ok: 0,
                refused: 0,
                unreachable: 0,
                rest_until: None,
                last_rest: None,
                used,
            },
        );
        drop(g);
        info!("YouTube audio through pool proxy id={id}");
    }

    /// What a try of proxy `id` gave ([`ProxyPool::tried`] first).
    pub(crate) fn record(&self, id: u32, outcome: Outcome) {
        let now = Instant::now();
        let mut g = self.lock();
        let Some(s) = g.stats.get_mut(&id) else {
            return;
        };
        let rest = match outcome {
            Outcome::Ok => {
                s.ok += 1;
                s.rest_until = None;
                s.last_rest = None;
                None
            }
            Outcome::Refused => {
                s.refused += 1;
                // Several resolves refused at once count once.
                if s.resting(now) {
                    None
                } else {
                    let rest = match s.last_rest {
                        Some(d) => (d * 2).min(self.times.refused_max),
                        None => self.times.refused_first,
                    };
                    s.last_rest = Some(rest);
                    s.rest_until = Some(now + rest);
                    Some(rest)
                }
            }
            Outcome::Unreachable => {
                s.unreachable += 1;
                if s.resting(now) {
                    None
                } else {
                    let rest = self.times.unreachable;
                    s.rest_until = Some(now + rest);
                    Some(rest)
                }
            }
        };
        drop(g);
        if let Some(rest) = rest {
            let why = if outcome == Outcome::Refused {
                "YouTube refuses it"
            } else {
                "it cannot be reached"
            };
            info!(
                "pool proxy id={id} rests for {} min: {why}",
                rest.as_secs().div_ceil(60)
            );
        }
    }

    /// The counters of proxy `id`, if it was tried.
    pub fn stats(&self, id: u32) -> Option<PoolStats> {
        let now = Instant::now();
        let g = self.lock();
        let s = g.stats.get(&id)?;
        Some(PoolStats {
            ok: s.ok,
            refused: s.refused,
            unreachable: s.unreachable,
            resting: s
                .rest_until
                .filter(|u| now < *u)
                .map(|_| s.last_rest.unwrap_or(self.times.unreachable)),
        })
    }

    /// For tests: the rest of proxy `id` is over now (its length is kept for the doubling).
    #[doc(hidden)]
    pub fn end_rest(&self, id: u32) {
        if let Some(s) = self.lock().stats.get_mut(&id) {
            s.rest_until = None;
        }
    }

    /// The node report's `proxyPool`: every proxy tried since the start (the [`MAX_REPORTED`]
    /// most recently used), by id. `None` when the pool was never used.
    pub fn report(&self) -> Option<serde_json::Value> {
        let now = Instant::now();
        let g = self.lock();
        if g.stats.is_empty() {
            return None;
        }
        let mut l: Vec<(&u32, &Stats)> = g.stats.iter().collect();
        l.sort_by_key(|(_, s)| std::cmp::Reverse(s.used));
        l.truncate(MAX_REPORTED);
        l.sort_by_key(|(id, _)| **id);
        Some(serde_json::Value::Array(
            l.into_iter()
                .map(|(id, s)| {
                    serde_json::json!({
                        "id": id,
                        "ok": s.ok,
                        "refused": s.refused,
                        "unreachable": s.unreachable,
                        "resting": s.resting(now),
                    })
                })
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(i: u32) -> Proxy {
        Proxy::parse(&format!("socks5://us%40er:s3cret@198.51.100.{i}:1080")).unwrap()
    }

    fn list(ids: &[u32]) -> Vec<(u32, Proxy)> {
        ids.iter().map(|i| (*i, proxy(*i))).collect()
    }

    #[test]
    fn set_reports_changes_and_keeps_clients_of_unchanged_entries() {
        let p = ProxyPool::new();
        assert!(!p.is_active());
        assert!(
            !p.is_configured(),
            "no route until something keeps the list"
        );
        p.mark_configured();
        assert!(
            p.is_configured() && !p.is_active(),
            "configured, list still empty"
        );
        assert!(!p.set(false, vec![]), "off and empty is the start");
        assert!(p.set(true, list(&[1, 2])));
        assert!(!p.set(true, list(&[1, 2])), "the same list");
        let one = p.client(1).unwrap();
        let two = p.client(2).unwrap();
        // 2 changes its address, 3 comes: 1 keeps its client.
        let mut l = list(&[1, 3]);
        l.push((2, proxy(99)));
        assert!(p.set(true, l));
        assert!(Arc::ptr_eq(&one, &p.client(1).unwrap()));
        assert!(!one.is_gone());
        assert!(two.is_gone());
        assert!(!Arc::ptr_eq(&two, &p.client(2).unwrap()));
        // Switched off: everything is gone, the list is empty.
        assert!(p.set(false, list(&[1])));
        assert!(one.is_gone());
        assert!(p.client(1).is_none());
        assert_eq!(p.len(), 0);
        // Duplicate ids: the first stays.
        assert!(p.set(true, vec![(5, proxy(5)), (5, proxy(6))]));
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn picks_go_round_robin_and_skip_resting_proxies() {
        let p = ProxyPool::new();
        p.set(true, list(&[1, 2, 3]));
        assert_eq!(p.picks(2), vec![1, 2]);
        assert_eq!(p.picks(2), vec![2, 3]);
        assert_eq!(p.picks(2), vec![3, 1]);
        assert_eq!(p.picks(2), vec![1, 2]);
        p.tried(2);
        p.record(2, Outcome::Refused);
        assert_eq!(p.picks(2), vec![3, 1]);
        assert_eq!(p.picks(2), vec![1, 3]);
        p.tried(1);
        p.record(1, Outcome::Unreachable);
        p.tried(3);
        p.record(3, Outcome::Refused);
        assert_eq!(p.picks(2), Vec::<u32>::new(), "all resting");
        p.end_rest(1);
        assert_eq!(p.picks(2), vec![1]);
    }

    #[test]
    fn refusals_double_the_rest_up_to_the_most_and_success_clears_it() {
        let min = |n: u64| Duration::from_secs(n * 60);
        let p = ProxyPool::new().with_rest_times(RestTimes {
            refused_first: min(30),
            refused_max: min(100),
            unreachable: min(10),
        });
        p.set(true, list(&[7]));
        p.tried(7);
        p.record(7, Outcome::Refused);
        assert_eq!(p.stats(7).unwrap().resting, Some(min(30)));
        // Refused again while resting (a concurrent resolve): counted, not doubled.
        p.record(7, Outcome::Refused);
        assert_eq!(p.stats(7).unwrap().resting, Some(min(30)));
        assert_eq!(p.stats(7).unwrap().refused, 2);
        p.end_rest(7);
        p.record(7, Outcome::Refused);
        assert_eq!(p.stats(7).unwrap().resting, Some(min(60)));
        p.end_rest(7);
        p.record(7, Outcome::Refused);
        assert_eq!(p.stats(7).unwrap().resting, Some(min(100)), "at most");
        p.end_rest(7);
        p.record(7, Outcome::Ok);
        assert_eq!(p.stats(7).unwrap().resting, None);
        p.record(7, Outcome::Refused);
        assert_eq!(p.stats(7).unwrap().resting, Some(min(30)), "from the start");
        p.end_rest(7);
        p.record(7, Outcome::Unreachable);
        let s = p.stats(7).unwrap();
        assert_eq!((s.ok, s.refused, s.unreachable), (1, 5, 1));
        assert!(s.resting.is_some());
        // Rests and counters survive a new list.
        p.set(true, list(&[7, 8]));
        assert_eq!(p.stats(7).unwrap().unreachable, 1);
        assert_eq!(p.picks(2), vec![8]);
    }

    #[test]
    fn clients_are_capped_and_held_ones_are_not_evicted() {
        let p = ProxyPool::new().with_max_clients(2);
        p.set(true, list(&[1, 2, 3, 4]));
        let held = p.client(1).unwrap();
        drop(p.client(2));
        drop(p.client(3));
        assert_eq!(p.live_clients(), 2, "2 went, 1 is held");
        assert!(Arc::ptr_eq(&held, &p.client(1).unwrap()));
        // Every live client held: the limit is passed rather than breaking a track.
        let three = p.client(3).unwrap();
        let four = p.client(4).unwrap();
        assert_eq!(p.live_clients(), 3);
        drop((three, four, held));
    }

    #[test]
    fn report_shape_and_cap() {
        let p = ProxyPool::new();
        assert_eq!(p.report(), None, "never used");
        p.set(true, list(&[12, 3]));
        p.tried(12);
        p.record(12, Outcome::Ok);
        p.record(12, Outcome::Ok);
        p.tried(3);
        p.record(3, Outcome::Refused);
        assert_eq!(
            p.report().unwrap(),
            serde_json::json!([
                {"id": 3, "ok": 0, "refused": 1, "unreachable": 0, "resting": true},
                {"id": 12, "ok": 2, "refused": 0, "unreachable": 0, "resting": false},
            ])
        );
        let many = ProxyPool::new();
        for id in 1..=(MAX_REPORTED as u32 + 5) {
            many.tried(id);
        }
        let r = many.report().unwrap();
        let ids: Vec<u64> = r
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids.len(), MAX_REPORTED);
        // The most recently used: the first five are out.
        assert_eq!(ids[0], 6);
    }

    #[test]
    fn debug_shows_no_address_or_credentials() {
        let p = ProxyPool::new();
        p.set(true, list(&[12]));
        let c = p.client(12).unwrap();
        for text in [format!("{p:?}"), format!("{c:?}")] {
            assert!(!text.contains("198.51.100"), "{text}");
            assert!(
                !text.contains("s3cret") && !text.contains("us@er"),
                "{text}"
            );
        }
        assert_eq!(format!("{c:?}"), "PoolClient { id: 12 }");
    }
}
