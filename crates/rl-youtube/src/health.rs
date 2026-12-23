//! YouTube audio url health: cumulative counters since the process started, for the node report
//! and `/metrics`. Plain numbers only: no video ids, titles, urls or addresses.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use crate::innertube::Client;
use crate::outbound::YtRoute;

/// Counters of finished [`crate::youtube::YouTube::resolve_audio_url`] calls and what happened
/// on the way. Every `YouTube` counts into the process-wide one ([`health`]) unless a test gives
/// it its own ([`crate::youtube::YouTube::with_health`]).
#[derive(Default)]
pub struct Health {
    /// Calls that gave an audio url, by the route that resolved it: `[direct, proxy, pool]`.
    resolved: [AtomicU64; 3],
    /// The same, by the client that gave it, by [`Client::ALL`].
    by_client: [AtomicU64; Client::ALL.len()],
    /// Calls that gave no audio url (queue timeouts included).
    failed: AtomicU64,
    /// Visitor ids renewed after YouTube refused a session.
    renewals: AtomicU64,
    /// Holds of the direct route started ("using youtube_proxy for N min").
    holds: AtomicU64,
    /// Resolves that waited too long for their turn ([`crate::youtube::RESOLVE_QUEUE_WAIT`]).
    queue_timeouts: AtomicU64,
}

/// A read of [`Health`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub resolved_direct: u64,
    pub resolved_proxy: u64,
    /// Resolved on a pool proxy ([`crate::pool`]).
    pub resolved_pool: u64,
    pub failed: u64,
    /// Clients with a non-zero count, in [`Client::ALL`] order, by their logged name.
    pub by_client: Vec<(&'static str, u64)>,
    pub renewals: u64,
    pub holds: u64,
    pub queue_timeouts: u64,
}

static HEALTH: LazyLock<Arc<Health>> = LazyLock::new(Default::default);

/// The process-wide counters.
pub fn shared() -> Arc<Health> {
    HEALTH.clone()
}

/// A read of the process-wide counters.
pub fn health() -> HealthSnapshot {
    HEALTH.snapshot()
}

fn add(a: &AtomicU64) {
    a.fetch_add(1, Ordering::Relaxed);
}

impl Health {
    pub(crate) fn resolved(&self, route: YtRoute, client: Client) {
        add(&self.resolved[match route {
            YtRoute::Direct => 0,
            YtRoute::Proxy => 1,
            YtRoute::Pool(_) => 2,
        }]);
        if let Some(i) = Client::ALL.iter().position(|c| *c == client) {
            add(&self.by_client[i]);
        }
    }

    pub(crate) fn failed(&self) {
        add(&self.failed);
    }

    pub(crate) fn renewal(&self) {
        add(&self.renewals);
    }

    pub(crate) fn hold(&self) {
        add(&self.holds);
    }

    pub(crate) fn queue_timeout(&self) {
        add(&self.queue_timeouts);
    }

    pub fn snapshot(&self) -> HealthSnapshot {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        HealthSnapshot {
            resolved_direct: get(&self.resolved[0]),
            resolved_proxy: get(&self.resolved[1]),
            resolved_pool: get(&self.resolved[2]),
            failed: get(&self.failed),
            by_client: Client::ALL
                .iter()
                .zip(&self.by_client)
                .map(|(c, n)| (c.name(), get(n)))
                .filter(|(_, n)| *n > 0)
                .collect(),
            renewals: get(&self.renewals),
            holds: get(&self.holds),
            queue_timeouts: get(&self.queue_timeouts),
        }
    }
}

impl HealthSnapshot {
    /// The node report's `youtube` object.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "resolved": {
                "direct": self.resolved_direct,
                "proxy": self.resolved_proxy,
                "pool": self.resolved_pool,
            },
            "failed": self.failed,
            "byClient": self
                .by_client
                .iter()
                .map(|(c, n)| ((*c).to_owned(), (*n).into()))
                .collect::<serde_json::Map<String, serde_json::Value>>(),
            "renewals": self.renewals,
            "holds": self.holds,
            "queueTimeouts": self.queue_timeouts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape() {
        let h = Health::default();
        assert_eq!(
            h.snapshot().json(),
            serde_json::json!({
                "resolved": {"direct": 0, "proxy": 0, "pool": 0},
                "failed": 0,
                "byClient": {},
                "renewals": 0,
                "holds": 0,
                "queueTimeouts": 0,
            })
        );
        h.resolved(YtRoute::Direct, Client::VisionOs);
        h.resolved(YtRoute::Direct, Client::VisionOs);
        h.resolved(YtRoute::Proxy, Client::MWeb);
        h.resolved(YtRoute::Pool(12), Client::AndroidVr);
        h.failed();
        h.renewal();
        h.hold();
        h.queue_timeout();
        assert_eq!(
            h.snapshot().json(),
            serde_json::json!({
                "resolved": {"direct": 2, "proxy": 1, "pool": 1},
                "failed": 1,
                "byClient": {"VISIONOS": 2, "ANDROID_VR": 1, "MWEB": 1},
                "renewals": 1,
                "holds": 1,
                "queueTimeouts": 1,
            })
        );
    }
}
