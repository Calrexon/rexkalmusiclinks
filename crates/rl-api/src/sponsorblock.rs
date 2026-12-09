//! SponsorBlock, compatible with the Lavalink SponsorBlock plugin's API (what lavalink-client
//! and other client libraries call):
//!
//! - `GET / PUT / DELETE /v4/sessions/{s}/players/{g}/sponsorblock/categories`: the categories
//!   to skip for this player (a JSON array of names; [`rl_sources::sponsorblock::CATEGORIES`]).
//! - With categories set, every YouTube track that starts gets `SegmentsLoaded` (when it has
//!   segments in them) and `ChaptersLoaded` (when it has chapters); while it plays, a segment
//!   that comes up is skipped (a seek to its end, `SegmentSkipped`) and `ChapterStarted` marks
//!   each chapter.
//!
//! Only YouTube tracks: segments belong to a video, and the YouTube video a Spotify or Deezer
//! track was matched to is not the one the segments were marked on.

use std::sync::{Arc, Weak};
use std::time::Duration;

use rl_sources::SponsorBlock;
use rl_sources::sponsorblock::{Chapter, Segment};
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::player::Player;
use crate::session::Session;
use crate::track::{SourceName, Track};

/// How often the position is looked at, at most (between segments it sleeps until the next).
const CHECK: Duration = Duration::from_millis(200);
/// A segment ending within this of the position is not worth a seek.
const MIN_SKIP_MS: u64 = 1_000;

fn segment(s: &Segment) -> Value {
    json!({"category": s.category, "start": s.start_ms, "end": s.end_ms})
}

fn chapter(c: &Chapter) -> Value {
    json!({"name": c.name, "start": c.start_ms, "end": c.end_ms,
           "duration": c.end_ms - c.start_ms})
}

/// For a player with categories whose YouTube track just started: loads the segments and
/// chapters, sends their events, then skips segments as they come up, until the track changes,
/// the categories change or the player goes away.
pub fn follow(
    session: Weak<Session>,
    player: Arc<Player>,
    client: Arc<SponsorBlock>,
    track: Track,
) {
    if track.source != SourceName::YouTube || track.live {
        return;
    }
    let generation = player.sponsor_generation();
    let categories = player.sponsor_categories();
    if categories.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let guild = player.guild.to_string();
        let video = match client.video(&track.id).await {
            Ok(v) => v,
            Err(e) => {
                debug!(guild = %guild, "SponsorBlock lookup failed: {e}");
                return;
            }
        };
        if player.sponsor_generation() != generation {
            return;
        }
        let send = |m: Value| match session.upgrade() {
            Some(s) => {
                s.send(m.to_string(), true);
                true
            }
            None => false,
        };
        let segments = video.only(&categories);
        if !segments.is_empty()
            && !send(
                json!({"op": "event", "type": "SegmentsLoaded", "guildId": guild,
                    "segments": segments.iter().map(segment).collect::<Vec<_>>()}),
            )
        {
            return;
        }
        let chapters = video.chapters;
        if !chapters.is_empty()
            && !send(
                json!({"op": "event", "type": "ChaptersLoaded", "guildId": guild,
                    "chapters": chapters.iter().map(chapter).collect::<Vec<_>>()}),
            )
        {
            return;
        }
        if segments.is_empty() && chapters.is_empty() {
            return;
        }
        // The chapter last announced.
        let mut in_chapter: Option<usize> = None;
        // A segment is skipped once; it is armed again only when the position is seen before
        // it (a seek back), not while a seek to its end has not landed yet.
        let mut armed = vec![true; segments.len()];
        loop {
            if player.sponsor_generation() != generation {
                return;
            }
            // In the track's own time, as the segments and the seek to their end are.
            let Some((position, paused)) = player.source_position() else {
                return;
            };
            for (a, s) in armed.iter_mut().zip(&segments) {
                if position < s.start_ms {
                    *a = true;
                }
            }
            if !paused {
                // Inside a segment: skip to its end (and past segments that overlap it).
                if let Some(i) = (0..segments.len()).find(|&i| {
                    let s = &segments[i];
                    armed[i] && s.start_ms <= position && position + MIN_SKIP_MS < s.end_ms
                }) {
                    let s = &segments[i];
                    let mut end = s.end_ms;
                    while let Some(n) = segments
                        .iter()
                        .find(|n| n.start_ms <= end && n.end_ms > end)
                    {
                        end = n.end_ms;
                    }
                    let end = end.min(track.duration_ms.saturating_sub(500)).max(position);
                    for (a, n) in armed.iter_mut().zip(&segments) {
                        if n.start_ms <= end && n.end_ms > position {
                            *a = false;
                        }
                    }
                    info!(guild = %guild, category = %s.category, from = position, to = end, "SponsorBlock: segment skipped");
                    player.seek(end);
                    if !send(
                        json!({"op": "event", "type": "SegmentSkipped", "guildId": guild,
                                    "segment": segment(s)}),
                    ) {
                        return;
                    }
                    tokio::time::sleep(CHECK).await;
                    continue;
                }
                let now = chapters
                    .iter()
                    .position(|c| c.start_ms <= position && position < c.end_ms);
                if now.is_some() && now != in_chapter {
                    in_chapter = now;
                    let c = &chapters[now.unwrap_or(0)];
                    if !send(
                        json!({"op": "event", "type": "ChapterStarted", "guildId": guild,
                                    "chapter": chapter(c)}),
                    ) {
                        return;
                    }
                }
            }
            // Until the next segment or chapter starts, looking again at least every CHECK.
            let next = segments
                .iter()
                .map(|s| s.start_ms)
                .chain(chapters.iter().map(|c| c.start_ms))
                .filter(|&t| t > position)
                .min();
            // Past the last segment it keeps watching (at CHECK): a seek back must be skipped
            // again. It ends with the track (the generation) or the player.
            let wait = match next {
                Some(t) if !paused => {
                    Duration::from_millis(t - position).clamp(Duration::from_millis(10), CHECK)
                }
                _ => CHECK,
            };
            tokio::time::sleep(wait).await;
        }
    });
}

/// `PUT …/sponsorblock/categories` body: a list of known category names.
pub fn parse_categories(body: &[u8]) -> Result<Vec<String>, String> {
    let v: Vec<String> =
        serde_json::from_slice(body).map_err(|_| "expected a JSON array of category names")?;
    let mut out = Vec::new();
    for c in v {
        let c = c.trim().to_ascii_lowercase();
        if !rl_sources::sponsorblock::CATEGORIES.contains(&c.as_str()) {
            return Err(format!(
                "unknown category {c:?}; known: {}",
                rl_sources::sponsorblock::CATEGORIES.join(", ")
            ));
        }
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}
