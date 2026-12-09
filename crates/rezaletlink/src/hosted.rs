//! Hosted mode: a key per user, fetched from a key service over HTTP (used by our hosted servers).
//!
//! The service answers `GET <hosted_keys_url>` (Bearer token) with the usable keys:
//! `{"keys": [{"id", "owner", "hash", "maxPlayers", "maxSessions", "loadsPerMinute"}]}`, where
//! `hash` is the SHA-256 of the key in hex. A bot sends the key itself as its Lavalink password;
//! we hash the `Authorization` header and look it up in memory, so requests never wait on the
//! service.
//!
//! The list is refreshed every [`REFRESH`]. A key that disappears from it (revoked, or its owner
//! left the Discord server) is revoked here and its sessions are closed. If the service cannot be
//! reached the current list stays in force for up to [`MAX_STALE`] after it was last fetched; the
//! last good list is also kept in a cache file, so a restart during an outage does not lock
//! everyone out. Past [`MAX_STALE`] every key is off until the service answers again: a key
//! revoked during a long outage does not keep working.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use rl_api::{KeyStore, Limits, Principal};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

/// How often the key list is fetched.
pub const REFRESH: Duration = Duration::from_secs(30);
/// Longest a key list is used after it was fetched (a revocation is late by at most this much
/// while the service is unreachable).
pub const MAX_STALE: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Settings {
    pub keys_url: String,
    /// Name of this server in the live statistics (`hosted_node_name`, default "main").
    pub node: String,
    /// Bearer token for the service (read from `hosted_token_file`).
    pub token: String,
    /// Last good key list (no secrets: only hashes and limits).
    pub cache_file: Option<PathBuf>,
}

/// One entry of the service's list.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    id: i64,
    owner: u64,
    hash: [u8; 32],
    limits: Limits,
}

pub struct HttpKeyStore {
    /// SHA-256 of the key → its principal.
    keys: RwLock<HashMap<[u8; 32], Arc<Principal>>>,
}

impl KeyStore for HttpKeyStore {
    fn authorize(&self, key: &str) -> Option<Arc<Principal>> {
        let hash: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        let keys = self.keys.read().unwrap_or_else(|z| z.into_inner());
        keys.get(&hash).filter(|p| !p.is_revoked()).cloned()
    }

    fn by_id(&self, key_id: i64) -> Option<Arc<Principal>> {
        let keys = self.keys.read().unwrap_or_else(|z| z.into_inner());
        keys.values()
            .find(|p| p.key_id == key_id && !p.is_revoked())
            .cloned()
    }
}

impl HttpKeyStore {
    fn empty() -> Self {
        HttpKeyStore {
            keys: RwLock::new(HashMap::new()),
        }
    }

    /// Replaces the list. Known keys keep their principal (and so their usage counters) and get
    /// the new limits; keys no longer listed are revoked. Returns (keys, added, removed).
    fn apply(&self, entries: Vec<Entry>) -> (usize, usize, usize) {
        let mut keys = self.keys.write().unwrap_or_else(|z| z.into_inner());
        let mut next = HashMap::with_capacity(entries.len());
        let mut added = 0;
        for e in entries {
            let p = match keys.remove(&e.hash) {
                Some(p) if p.key_id == e.id && p.owner == e.owner => {
                    p.set_limits(e.limits);
                    p
                }
                old => {
                    if let Some(old) = old {
                        old.revoke();
                    }
                    added += 1;
                    Principal::new(e.id, e.owner, e.limits)
                }
            };
            next.insert(e.hash, p);
        }
        let removed = keys.len();
        for p in keys.values() {
            p.revoke();
        }
        *keys = next;
        (keys.len(), added, removed)
    }
}

fn parse(body: &Value) -> Result<Vec<Entry>, String> {
    let list = body["keys"].as_array().ok_or("no \"keys\" array")?;
    let limit = |v: &Value, k: &str| -> Result<u32, String> {
        v[k].as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("key {}: bad {k}", v["id"]))
    };
    list.iter()
        .map(|v| {
            let id = v["id"].as_i64().ok_or("key without id")?;
            let owner = v["owner"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("key {id}: bad owner"))?;
            let hex = v["hash"].as_str().unwrap_or("");
            let mut hash = [0u8; 32];
            if hex.len() != 64 {
                return Err(format!("key {id}: bad hash"));
            }
            for (i, b) in hash.iter_mut().enumerate() {
                *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                    .map_err(|_| format!("key {id}: bad hash"))?;
            }
            Ok(Entry {
                id,
                owner,
                hash,
                limits: Limits {
                    max_players: limit(v, "maxPlayers")?,
                    max_sessions: limit(v, "maxSessions")?,
                    loads_per_minute: limit(v, "loadsPerMinute")?,
                    // An older hosted service does not send it: unlimited.
                    max_filtered_players: match v.get("maxFilteredPlayers") {
                        None | Some(Value::Null) => 0,
                        Some(_) => limit(v, "maxFilteredPlayers")?,
                    },
                },
            })
        })
        .collect()
}

async fn fetch(http: &rl_youtube::http::Http, s: &Settings) -> Result<(Vec<Entry>, Value), String> {
    let auth = format!("Bearer {}", s.token);
    let r = http
        .get(
            &s.keys_url,
            &[("authorization", &auth), ("accept", "application/json")],
        )
        .await?;
    if !r.status.is_success() {
        return Err(format!("HTTP {}", r.status));
    }
    let body = r.json()?;
    Ok((parse(&body)?, body))
}

fn save_cache(path: &PathBuf, body: &Value) {
    let tmp = path.with_extension("tmp");
    let r = std::fs::write(&tmp, body.to_string()).and_then(|_| std::fs::rename(&tmp, path));
    if let Err(e) = r {
        warn!(path = %path.display(), "could not write key cache: {e}");
    }
}

/// The cached list and when it was fetched (the file's time); refused past [`MAX_STALE`].
fn load_cache(path: &PathBuf) -> Result<(Vec<Entry>, Instant), String> {
    let written = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())?;
    let age = SystemTime::now()
        .duration_since(written)
        .unwrap_or(Duration::ZERO);
    let fetched = Instant::now()
        .checked_sub(age)
        .filter(|_| age < MAX_STALE)
        .ok_or_else(|| format!("older than {} min", MAX_STALE.as_secs() / 60))?;
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let entries = parse(&serde_json::from_str(&text).map_err(|e| e.to_string())?)?;
    Ok((entries, fetched))
}

/// The list fetched at `fetched` may no longer be used at `now` ([`MAX_STALE`]); without one,
/// no list is in use anyway.
fn too_old(fetched: Option<Instant>, now: Instant) -> bool {
    fetched.is_some_and(|t| now.saturating_duration_since(t) >= MAX_STALE)
}

/// Loads the list once (service, else cache) and keeps it fresh in the background.
pub async fn start(http: rl_youtube::http::Http, s: Settings) -> Arc<HttpKeyStore> {
    let store = Arc::new(HttpKeyStore::empty());
    // When the list in use was fetched.
    let mut fetched: Option<Instant> = None;
    match fetch(&http, &s).await {
        Ok((entries, body)) => {
            let (n, ..) = store.apply(entries);
            fetched = Some(Instant::now());
            info!(keys = n, "hosted: key list loaded");
            if let Some(c) = &s.cache_file {
                save_cache(c, &body);
            }
        }
        Err(e) => match s.cache_file.as_ref().map(load_cache) {
            Some(Ok((entries, at))) => {
                let (n, ..) = store.apply(entries);
                fetched = Some(at);
                warn!(
                    keys = n,
                    "hosted: service unreachable ({e}); using the cached key list"
                );
            }
            Some(Err(c)) => warn!(
                "hosted: service unreachable ({e}) and the cached list is not usable ({c}); no key works until it answers"
            ),
            None => warn!(
                "hosted: service unreachable ({e}) and no cached list; no key works until it answers"
            ),
        },
    }
    let weak = Arc::downgrade(&store);
    tokio::spawn(async move {
        let mut failing = false;
        loop {
            tokio::time::sleep(REFRESH).await;
            let Some(store) = weak.upgrade() else { return };
            match fetch(&http, &s).await {
                Ok((entries, body)) => {
                    let (n, added, removed) = store.apply(entries);
                    if failing || added > 0 || removed > 0 {
                        info!(keys = n, added, removed, "hosted: key list updated");
                    }
                    failing = false;
                    fetched = Some(Instant::now());
                    if let Some(c) = &s.cache_file {
                        save_cache(c, &body);
                    }
                }
                Err(e) => {
                    if !failing {
                        warn!(
                            "hosted: key list refresh failed ({e}); keeping the current list for up to {} min",
                            MAX_STALE.as_secs() / 60
                        );
                    }
                    failing = true;
                    if too_old(fetched, Instant::now()) {
                        // Every key off (their sessions closed) until the service answers.
                        let (_, _, removed) = store.apply(Vec::new());
                        fetched = None;
                        warn!(
                            removed,
                            "hosted: no fresh key list for {} min; every key is off until the service answers",
                            MAX_STALE.as_secs() / 60
                        );
                    }
                }
            }
        }
    });
    store
}

/// How often live statistics are sent.
pub const REPORT: Duration = Duration::from_secs(10);

/// `…/internal/keys` → `…/internal/report`.
pub fn report_url(keys_url: &str) -> String {
    match keys_url.rfind("/internal/keys") {
        Some(i) => format!("{}/internal/report", &keys_url[..i]),
        None => format!("{}/internal/report", keys_url.trim_end_matches('/')),
    }
}

/// The report: this server's totals and the tracks started since the last one (title, author,
/// source, length; nothing about who played them or where).
fn report_body(node: &str, o: &rl_api::Observer) -> Value {
    let stats = o.stats();
    serde_json::json!({
        "node": node,
        "players": stats["players"],
        "playingPlayers": stats["playingPlayers"],
        "uptimeMs": stats["uptime"],
        "memoryUsed": stats["memory"]["used"],
        "cpuCores": stats["cpu"]["cores"],
        // Its own meter: `stats` measures since the last WS stats tick, often a second or two.
        "processLoad": o.process_load(),
        "startedTotal": o.started_total(),
        "metrics": o.node_metrics(),
        "tracks": o.take_started().iter().map(|t| t.json()).collect::<Vec<_>>(),
        // For the admin panel: which bots use each key, and how much.
        "keys": o.key_usage(),
    })
}

/// Sends live statistics to the hosted service every [`REPORT`]. A failed report is dropped
/// (its tracks too): this is a live view, not a record.
pub fn start_reporting(http: rl_youtube::http::Http, s: Settings, observer: rl_api::Observer) {
    let url = report_url(&s.keys_url);
    tokio::spawn(async move {
        let auth = format!("Bearer {}", s.token);
        let mut failing = false;
        loop {
            tokio::time::sleep(REPORT).await;
            let body = report_body(&s.node, &observer);
            let r = http
                .post_json(&url, &[("authorization", &auth)], &body)
                .await;
            match r {
                Ok(r) if r.status.is_success() => {
                    if failing {
                        info!("hosted: live statistics are reaching the service again");
                    }
                    failing = false;
                }
                Ok(r) => {
                    if !failing {
                        warn!("hosted: live statistics refused: HTTP {}", r.status);
                    }
                    failing = true;
                }
                Err(e) => {
                    if !failing {
                        warn!("hosted: live statistics not sent ({e})");
                    }
                    failing = true;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hash_hex(key: &str) -> String {
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn list(keys: &[(i64, &str, u32)]) -> Vec<Entry> {
        let v = json!({"keys": keys.iter().map(|(id, key, players)| json!({
            "id": id, "owner": "100000000000000001", "hash": hash_hex(key),
            "maxPlayers": players, "maxSessions": 2, "loadsPerMinute": 60,
        })).collect::<Vec<_>>()});
        parse(&v).unwrap()
    }

    #[test]
    fn lookup_refresh_and_revoke() {
        let s = HttpKeyStore::empty();
        s.apply(list(&[(1, "rl_a", 5), (2, "rl_b", 5)]));
        let a = s.authorize("rl_a").expect("key a");
        assert_eq!(
            (a.key_id, a.owner, a.limits().max_players),
            (1, 100000000000000001, 5)
        );
        assert!(s.authorize("rl_c").is_none());
        assert!(s.authorize("").is_none());

        // New limits apply to the same principal; key b is gone.
        let (n, added, removed) = s.apply(list(&[(1, "rl_a", 9)]));
        assert_eq!((n, added, removed), (1, 0, 1));
        let a2 = s.authorize("rl_a").unwrap();
        assert!(Arc::ptr_eq(&a, &a2));
        assert_eq!(a.limits().max_players, 9);
        assert!(s.authorize("rl_b").is_none());

        s.apply(vec![]);
        assert!(a.is_revoked());
        assert!(s.authorize("rl_a").is_none());
    }

    #[test]
    fn a_list_is_used_for_an_hour_at_most() {
        let now = Instant::now();
        assert!(!too_old(None, now));
        assert!(!too_old(Some(now), now));
        assert!(!too_old(
            Some(now),
            now + MAX_STALE - Duration::from_secs(1)
        ));
        assert!(too_old(Some(now), now + MAX_STALE));
        // A cache file written just now is used; one older than MAX_STALE is not.
        let dir = std::env::temp_dir().join(format!("rl-key-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keys.json");
        let body = json!({"keys": [{"id": 1, "owner": "100000000000000001",
            "hash": hash_hex("rl_a"), "maxPlayers": 5, "maxSessions": 2, "loadsPerMinute": 60}]});
        save_cache(&path, &body);
        let (entries, at) = load_cache(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(!too_old(Some(at), Instant::now()));
        let old = SystemTime::now() - MAX_STALE - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(load_cache(&path).unwrap_err().contains("older than 60 min"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn report_address() {
        assert_eq!(
            report_url("http://127.0.0.1:3200/internal/keys"),
            "http://127.0.0.1:3200/internal/report"
        );
        assert_eq!(
            report_url("http://h:1/x/internal/keys"),
            "http://h:1/x/internal/report"
        );
        assert_eq!(report_url("http://h:1/"), "http://h:1/internal/report");
    }

    #[test]
    fn bad_lists_are_rejected() {
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({"keys": [{"id": 1, "owner": "x", "hash": "00", "maxPlayers": 1, "maxSessions": 1, "loadsPerMinute": 1}]})).is_err());
        assert!(parse(&json!({"keys": [{"id": 1, "owner": "1", "hash": "zz".repeat(32), "maxPlayers": 1, "maxSessions": 1, "loadsPerMinute": 1}]})).is_err());
        assert!(parse(&json!({"keys": []})).unwrap().is_empty());
    }
}
