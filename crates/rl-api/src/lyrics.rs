//! Lyrics, compatible with the LavaLyrics plugin's API (what lavalink-client and other client
//! libraries call), from source plugins that find lyrics (interface 1.1 `lyrics`, asked first,
//! in load order) and from LRCLIB ([`rl_sources::lyrics`], when `lyrics` is on):
//!
//! - `GET /v4/lyrics?track=<encoded>`: the lyrics of a track; 204 when there are none.
//! - `GET /v4/sessions/{s}/players/{g}/track/lyrics`: of the player's current track.
//! - `POST /v4/sessions/{s}/players/{g}/lyrics/subscribe` / `DELETE` the same: on every track
//!   start `LyricsFoundEvent` (with the lyrics) or `LyricsNotFoundEvent`, then a
//!   `LyricsLineEvent` as each timed line comes up (`skipped` for lines jumped over by a seek).
//!
//! `skipTrackSource=true` passes over the plugin whose name is the track's `sourceName` (as
//! LavaLyrics passes over the track's own source); LRCLIB is never a track's source.

use std::sync::{Arc, Weak};
use std::time::Duration;

use rl_sources::{Lyrics, LyricsClient, LyricsQuery};

use crate::loader::PluginSource;
use serde_json::{Value, json};
use tracing::debug;

use crate::player::Player;
use crate::session::Session;
use crate::track::{SourceName, Track};

/// How often a subscribed player's position is looked at, at most (between lines it sleeps
/// until the next one is due).
const LINE_CHECK: Duration = Duration::from_millis(250);

/// Where lyrics are looked up: the plugins that find lyrics, then LRCLIB.
pub struct Finder {
    lrclib: Option<Arc<LyricsClient>>,
    plugins: Option<Arc<dyn PluginSource>>,
}

/// Lyrics and who found them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// LavaLyrics `sourceName`: `lrclib` or the plugin's name.
    pub source_name: String,
    /// LavaLyrics `provider`.
    pub provider: String,
    pub lyrics: Lyrics,
}

/// A player's lyrics subscription.
#[derive(Clone)]
pub struct Subscription {
    pub finder: Arc<Finder>,
    /// `skipTrackSource`.
    pub skip_track_source: bool,
}

impl Finder {
    /// `None` when there is nowhere to look (no LRCLIB, no plugin that finds lyrics): the
    /// lyrics endpoints then answer 404, like a Lavalink without LavaLyrics.
    pub fn new(
        lrclib: Option<Arc<LyricsClient>>,
        plugins: Option<Arc<dyn PluginSource>>,
    ) -> Option<Arc<Self>> {
        let plugins = plugins.filter(|p| p.has_lyrics());
        if lrclib.is_none() && plugins.is_none() {
            return None;
        }
        Some(Arc::new(Finder { lrclib, plugins }))
    }

    /// The lyrics of `track`, `Ok(None)` when there are none.
    pub async fn find(
        &self,
        track: &Track,
        skip_track_source: bool,
    ) -> Result<Option<Found>, String> {
        if track.live {
            return Ok(None);
        }
        if let Some(p) = &self.plugins {
            let skip = skip_track_source.then(|| track.source_name());
            if let Some(f) = p.lyrics(track, skip).await {
                return Ok(Some(f));
            }
        }
        let Some(client) = &self.lrclib else {
            return Ok(None);
        };
        let found = client
            .find(&LyricsQuery {
                title: &track.title,
                author: &track.author,
                duration_ms: track.duration_ms,
                youtube: track.source == SourceName::YouTube,
            })
            .await?;
        Ok(found.map(|lyrics| Found {
            source_name: "lrclib".into(),
            provider: "LRCLIB".into(),
            lyrics,
        }))
    }
}

/// LavaLyrics' `Lyrics` object.
pub fn object(f: &Found) -> Value {
    let l = &f.lyrics;
    json!({
        "sourceName": f.source_name,
        "provider": f.provider,
        "text": l.text,
        "lines": l.lines.iter().map(|x| json!({
            "timestamp": x.timestamp_ms,
            "duration": x.duration_ms,
            "line": x.line,
            "plugin": {},
        })).collect::<Vec<_>>(),
        "plugin": {},
    })
}

/// For a subscribed player whose track just started: finds its lyrics, sends
/// `LyricsFoundEvent` / `LyricsNotFoundEvent`, then `LyricsLineEvent`s as the lines come up,
/// until the track changes or the player goes away.
pub(crate) fn follow(session: Weak<Session>, player: Arc<Player>, sub: Subscription, track: Track) {
    let generation = player.lyrics_generation();
    tokio::spawn(async move {
        let guild = player.guild.to_string();
        let found = sub.finder.find(&track, sub.skip_track_source).await;
        if player.lyrics_generation() != generation {
            return;
        }
        let send = |m: Value| match session.upgrade() {
            Some(s) => {
                s.send(m.to_string(), true);
                true
            }
            None => false,
        };
        let lyrics = match found {
            Ok(Some(l)) => l,
            Ok(None) | Err(_) => {
                if let Err(e) = found {
                    debug!(guild = %guild, "lyrics lookup failed: {e}");
                }
                send(json!({"op": "event", "type": "LyricsNotFoundEvent", "guildId": guild}));
                return;
            }
        };
        if !send(
            json!({"op": "event", "type": "LyricsFoundEvent", "guildId": guild,
                        "lyrics": object(&lyrics)}),
        ) {
            return;
        }
        let lines = lyrics.lyrics.lines;
        // The next line to announce.
        let mut next = 0usize;
        loop {
            if player.lyrics_generation() != generation || !player.lyrics_subscribed() {
                return;
            }
            // In the track's own time, as the line timestamps are.
            let Some((position, paused)) = player.source_position() else {
                return;
            };
            // The last line that has started.
            let reached = lines.partition_point(|l| l.timestamp_ms <= position);
            if reached < next {
                // A seek backwards: carry on from there without repeating lines.
                next = reached;
            }
            while next < reached {
                // Jumped over (a seek), not just passed between two looks.
                let skipped = next + 1 < reached
                    && lines[next + 1].timestamp_ms + (LINE_CHECK.as_millis() as u64) < position;
                let l = &lines[next];
                let m = json!({"op": "event", "type": "LyricsLineEvent", "guildId": guild,
                    "lineIndex": next, "skipped": skipped,
                    "line": {"timestamp": l.timestamp_ms, "duration": l.duration_ms,
                             "line": l.line, "plugin": {}}});
                if !send(m) {
                    return;
                }
                next += 1;
            }
            if next >= lines.len() {
                return;
            }
            let wait = if paused {
                LINE_CHECK
            } else {
                Duration::from_millis(lines[next].timestamp_ms.saturating_sub(position))
                    .clamp(Duration::from_millis(10), LINE_CHECK)
            };
            tokio::time::sleep(wait).await;
        }
    });
}
