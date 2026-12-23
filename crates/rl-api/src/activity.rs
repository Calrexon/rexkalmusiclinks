//! What the server is doing, for a live view (the hosted service shows it on the website): the
//! tracks that started recently and the totals. Only public track metadata is kept (title,
//! author, source, length); never who played it or where.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::session::State;
use crate::track::Track;

/// Tracks kept between two reads.
const KEEP: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedTrack {
    pub title: String,
    pub author: String,
    /// "youtube" or "spotify".
    pub source: &'static str,
    pub duration_ms: u64,
    pub live: bool,
    /// Unix time, milliseconds.
    pub at_ms: u64,
}

impl StartedTrack {
    pub fn json(&self) -> Value {
        json!({
            "title": self.title,
            "author": self.author,
            "source": self.source,
            "durationMs": self.duration_ms,
            "live": self.live,
            "at": self.at_ms,
        })
    }
}

#[derive(Default)]
pub(crate) struct Activity {
    recent: Mutex<VecDeque<StartedTrack>>,
    started: AtomicU64,
}

impl Activity {
    pub fn track_started(&self, t: &Track) {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let entry = StartedTrack {
            title: t.title.clone(),
            author: t.author.clone(),
            source: t.source.name(),
            duration_ms: t.duration_ms,
            live: t.live,
            at_ms,
        };
        self.started.fetch_add(1, Ordering::Relaxed);
        let mut q = self.recent.lock().unwrap_or_else(|z| z.into_inner());
        if q.len() >= KEEP {
            q.pop_front();
        }
        q.push_back(entry);
    }

    fn take(&self) -> Vec<StartedTrack> {
        self.recent
            .lock()
            .unwrap_or_else(|z| z.into_inner())
            .drain(..)
            .collect()
    }

    /// The recently started tracks without removing them (for the dashboard).
    pub fn snapshot(&self) -> Vec<StartedTrack> {
        self.recent
            .lock()
            .unwrap_or_else(|z| z.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Read-only view of a running server.
#[derive(Clone)]
pub struct Observer {
    pub(crate) state: Arc<State>,
}

impl Observer {
    /// Lavalink `Stats` (players, playingPlayers, uptime, memory, cpu).
    pub fn stats(&self) -> Value {
        self.state.stats(None)
    }

    /// Players and playing players, without the CPU measurement `stats` takes.
    pub fn player_counts(&self) -> (usize, usize) {
        self.state.player_counts()
    }

    /// This process's CPU share (0–1) since the last call, measured apart from `stats` (whose
    /// window every WS session's tick shortens). For one caller at a steady pace.
    pub fn process_load(&self) -> f64 {
        self.state.report_load()
    }

    /// What each hosted key is used by now ([`State::key_usage`](crate::session::State)).
    pub fn key_usage(&self) -> Vec<Value> {
        self.state.key_usage()
    }

    /// Tracks started since the last call, oldest first (at most the last 50).
    pub fn take_started(&self) -> Vec<StartedTrack> {
        self.state.activity.take()
    }

    /// Counters, frames, voice ping and DAVE state for the hosted service's node screen.
    pub fn node_metrics(&self) -> Value {
        self.state.node_metrics()
    }

    /// Tracks started since the server began.
    pub fn started_total(&self) -> u64 {
        self.state.activity.started.load(Ordering::Relaxed)
    }
}
