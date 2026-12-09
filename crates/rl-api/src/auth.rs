//! Who may use the API. Self-hosted servers use one password (Lavalink's model). A hosted server
//! gives each user their own key, through a [`KeyStore`] (the Postgres one is in `rl-hosted`);
//! the key is sent raw in the `Authorization` header, exactly like a Lavalink password, so the
//! bot needs no change.
//!
//! A key's [`Principal`] carries its limits and its live usage. Sessions belong to the principal
//! that opened them: another key cannot see, resume or control them.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// How requests are authorized.
#[derive(Clone)]
pub enum Auth {
    /// One shared password (default; Lavalink's behaviour).
    Password(String),
    /// A key per user.
    Keys(Arc<dyn KeyStore>),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the password.
        match self {
            Auth::Password(_) => f.write_str("Auth::Password(..)"),
            Auth::Keys(_) => f.write_str("Auth::Keys(..)"),
        }
    }
}

/// The caller of a request: `None` with a password, the key's principal with keys.
pub(crate) type Caller = Option<Arc<Principal>>;

impl Auth {
    /// `Some(caller)` if the `Authorization` header value is accepted.
    pub(crate) fn authorize(&self, header: Option<&str>) -> Option<Caller> {
        let header = header?;
        match self {
            Auth::Password(p) => constant_time_eq(header.as_bytes(), p.as_bytes()).then_some(None),
            Auth::Keys(store) => store.authorize(header).map(Some),
        }
    }

    /// The caller a restored session belonged to: `Some(None)` with a password; with keys the key
    /// of that id if it is still valid. `None`: the session cannot be restored.
    pub(crate) fn caller_by_key_id(&self, key_id: Option<i64>) -> Option<Caller> {
        match (self, key_id) {
            (Auth::Password(_), None) => Some(None),
            (Auth::Keys(store), Some(id)) => store.by_id(id).filter(|p| !p.is_revoked()).map(Some),
            _ => None,
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Looks up keys. Called on every request, so it must answer from memory.
pub trait KeyStore: Send + Sync {
    /// The principal of a valid, unrevoked key.
    fn authorize(&self, key: &str) -> Option<Arc<Principal>>;
    /// The principal of a key by its database id (to restore sessions after a restart).
    fn by_id(&self, _key_id: i64) -> Option<Arc<Principal>> {
        None
    }
}

/// Limits of one key. `0` means unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Players across all sessions of the key.
    pub max_players: u32,
    /// Open sessions (a sharded bot opens one per shard group).
    pub max_sessions: u32,
    /// `loadtracks` and identifier plays per minute.
    pub loads_per_minute: u32,
    /// Players with audio filters on at the same time. Filtering decodes and encodes the audio
    /// again (about 5 ms of CPU per second of audio, where a plain player costs almost nothing),
    /// so this keeps one key from taking the server's CPU.
    pub max_filtered_players: u32,
}

/// One key: its owner, limits and current usage. The store keeps the same `Arc` across refreshes
/// (so the usage counters survive) and updates limits and revocation in place.
pub struct Principal {
    /// Database id of the key.
    pub key_id: i64,
    /// Discord user id of the owner.
    pub owner: u64,
    max_players: AtomicU32,
    max_sessions: AtomicU32,
    loads_per_minute: AtomicU32,
    max_filtered_players: AtomicU32,
    revoked: AtomicBool,
    pub(crate) players: AtomicUsize,
    pub(crate) sessions: AtomicUsize,
    /// Players of this key with filters on.
    pub(crate) filtered: AtomicUsize,
    loads: Mutex<Bucket>,
}

/// Token bucket for loads: refills `loads_per_minute` per minute, holds at most that many.
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Principal {
    pub fn new(key_id: i64, owner: u64, limits: Limits) -> Arc<Self> {
        Arc::new(Principal {
            key_id,
            owner,
            max_players: AtomicU32::new(limits.max_players),
            max_sessions: AtomicU32::new(limits.max_sessions),
            loads_per_minute: AtomicU32::new(limits.loads_per_minute),
            max_filtered_players: AtomicU32::new(limits.max_filtered_players),
            revoked: AtomicBool::new(false),
            players: AtomicUsize::new(0),
            sessions: AtomicUsize::new(0),
            filtered: AtomicUsize::new(0),
            loads: Mutex::new(Bucket {
                tokens: limits.loads_per_minute as f64,
                at: Instant::now(),
            }),
        })
    }

    pub fn limits(&self) -> Limits {
        Limits {
            max_players: self.max_players.load(Ordering::Relaxed),
            max_sessions: self.max_sessions.load(Ordering::Relaxed),
            loads_per_minute: self.loads_per_minute.load(Ordering::Relaxed),
            max_filtered_players: self.max_filtered_players.load(Ordering::Relaxed),
        }
    }

    pub fn set_limits(&self, l: Limits) {
        self.max_players.store(l.max_players, Ordering::Relaxed);
        self.max_sessions.store(l.max_sessions, Ordering::Relaxed);
        self.loads_per_minute
            .store(l.loads_per_minute, Ordering::Relaxed);
        self.max_filtered_players
            .store(l.max_filtered_players, Ordering::Relaxed);
    }

    /// The key was revoked (or its owner lost access): its sessions are closed by the next sweep.
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Relaxed);
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Relaxed)
    }

    /// Players currently open under this key.
    pub fn player_count(&self) -> usize {
        self.players.load(Ordering::Relaxed)
    }

    /// Players with filters on under this key.
    pub fn filtered_count(&self) -> usize {
        self.filtered.load(Ordering::Relaxed)
    }

    /// Sessions currently open under this key.
    pub fn session_count(&self) -> usize {
        self.sessions.load(Ordering::Relaxed)
    }

    /// Reserves `counter` below `max` (0 = unlimited); false if the limit is reached.
    fn reserve(counter: &AtomicUsize, max: u32) -> bool {
        let mut n = counter.load(Ordering::Relaxed);
        loop {
            if max != 0 && n >= max as usize {
                return false;
            }
            match counter.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
    }

    pub(crate) fn reserve_player(&self) -> bool {
        Self::reserve(&self.players, self.max_players.load(Ordering::Relaxed))
    }

    pub(crate) fn reserve_filtered(&self) -> bool {
        Self::reserve(
            &self.filtered,
            self.max_filtered_players.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn reserve_session(&self) -> bool {
        Self::reserve(&self.sessions, self.max_sessions.load(Ordering::Relaxed))
    }

    pub(crate) fn release(counter: &AtomicUsize, n: usize) {
        if n == 0 {
            return;
        }
        let mut c = counter.load(Ordering::Relaxed);
        loop {
            match counter.compare_exchange_weak(
                c,
                c.saturating_sub(n),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(now) => c = now,
            }
        }
    }

    /// Takes one load from the bucket; false if the key is over its rate.
    pub(crate) fn take_load(&self) -> bool {
        let per_minute = self.loads_per_minute.load(Ordering::Relaxed);
        if per_minute == 0 {
            return true;
        }
        let mut b = self.loads.lock().unwrap_or_else(|z| z.into_inner());
        let now = Instant::now();
        let refill = now.duration_since(b.at).as_secs_f64() * per_minute as f64 / 60.0;
        b.tokens = (b.tokens + refill).min(per_minute as f64);
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Same principal (both `None` in password mode).
pub(crate) fn same(a: &Caller, b: &Caller) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.key_id == b.key_id,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password() {
        let a = Auth::Password("secret".into());
        assert!(matches!(a.authorize(Some("secret")), Some(None)));
        assert!(a.authorize(Some("secreT")).is_none());
        assert!(a.authorize(Some("")).is_none());
        assert!(a.authorize(None).is_none());
    }

    #[test]
    fn limits() {
        let p = Principal::new(
            1,
            7,
            Limits {
                max_players: 2,
                max_sessions: 1,
                loads_per_minute: 3,
                max_filtered_players: 1,
            },
        );
        assert!(p.reserve_filtered() && !p.reserve_filtered());
        Principal::release(&p.filtered, 1);
        assert!(p.reserve_filtered());
        assert!(p.reserve_player() && p.reserve_player());
        assert!(!p.reserve_player());
        Principal::release(&p.players, 1);
        assert!(p.reserve_player());
        assert!(p.reserve_session() && !p.reserve_session());
        assert!(p.take_load() && p.take_load() && p.take_load());
        assert!(!p.take_load());
        p.set_limits(Limits {
            max_players: 0,
            max_sessions: 1,
            loads_per_minute: 0,
            max_filtered_players: 0,
        });
        assert!(p.reserve_filtered());
        assert!(p.reserve_player() && p.take_load());
    }
}
