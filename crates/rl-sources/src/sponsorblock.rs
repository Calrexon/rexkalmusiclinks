//! SponsorBlock (sponsor.ajay.app): segments of YouTube videos that viewers marked (sponsor,
//! intro, outro…) and chapters. Asked by the first 4 hex characters of the video id's SHA-256
//! (SponsorBlock's private lookup: the server does not learn which video is played); the
//! answer holds every video with that prefix and is filtered here.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache::TtlCache;
use crate::encoding::percent_encode;
use crate::transport::Transport;

const API: &str = "https://sponsor.ajay.app/api/skipSegments/";
const USER_AGENT: &str = concat!(
    "RezaletLink/",
    env!("CARGO_PKG_VERSION"),
    " (https://rezaletlink.com)"
);
const CACHE_LIMIT: usize = 2_000;
/// Segments change as viewers vote; a short while is enough for repeats in a queue.
const CACHE_TTL: Duration = Duration::from_secs(1800);

/// The categories clients may ask for (the Lavalink plugin's list).
pub const CATEGORIES: [&str; 8] = [
    "sponsor",
    "selfpromo",
    "interaction",
    "intro",
    "outro",
    "preview",
    "music_offtopic",
    "filler",
];

/// A part to skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub category: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// A named chapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub name: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Everything known about one video.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoSegments {
    /// Every skip segment, any category, sorted by start.
    pub segments: Vec<Segment>,
    /// Sorted by start.
    pub chapters: Vec<Chapter>,
}

impl VideoSegments {
    /// The segments in `categories`.
    pub fn only(&self, categories: &[String]) -> Vec<Segment> {
        self.segments
            .iter()
            .filter(|s| categories.contains(&s.category))
            .cloned()
            .collect()
    }
}

pub struct SponsorBlock {
    transport: Arc<dyn Transport>,
    cache: TtlCache<VideoSegments>,
}

impl std::fmt::Debug for SponsorBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SponsorBlock")
    }
}

impl SponsorBlock {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        let mut cache = TtlCache::new(CACHE_LIMIT);
        cache.set_ttl(CACHE_TTL);
        SponsorBlock { transport, cache }
    }

    /// The segments (every category) and chapters of a YouTube video.
    pub async fn video(&self, id: &str) -> Result<VideoSegments, String> {
        if let Some(v) = self.cache.get(id) {
            return Ok(v);
        }
        let hash = Sha256::digest(id.as_bytes());
        let prefix: String = hash[..2].iter().map(|b| format!("{b:02x}")).collect();
        let mut categories: Vec<String> = CATEGORIES.iter().map(|c| format!("\"{c}\"")).collect();
        categories.push("\"chapter\"".into());
        let url = format!(
            "{API}{prefix}?categories={}&actionTypes={}",
            percent_encode(&format!("[{}]", categories.join(","))),
            percent_encode("[\"skip\",\"chapter\"]")
        );
        let r = self
            .transport
            .request(
                false,
                &url,
                &[("user-agent", USER_AGENT), ("accept", "application/json")],
                None,
            )
            .await
            .map_err(|e| format!("SponsorBlock request failed: {e}"))?;
        // 404: no video with this prefix has segments.
        let v = match r.status {
            404 => VideoSegments::default(),
            200..=299 => {
                let all: Value = serde_json::from_slice(&r.body)
                    .map_err(|_| "SponsorBlock answered something that is not JSON")?;
                parse(&all, id)
            }
            s => return Err(format!("SponsorBlock answered HTTP {s}")),
        };
        self.cache.put(id.to_owned(), v.clone());
        Ok(v)
    }
}

fn parse(all: &Value, id: &str) -> VideoSegments {
    let mut out = VideoSegments::default();
    let Some(video) = all
        .as_array()
        .and_then(|a| a.iter().find(|v| v["videoID"].as_str() == Some(id)))
    else {
        return out;
    };
    for s in video["segments"].as_array().into_iter().flatten() {
        let (Some(start), Some(end)) = (s["segment"][0].as_f64(), s["segment"][1].as_f64()) else {
            continue;
        };
        let (start_ms, end_ms) = ((start * 1000.0) as u64, (end * 1000.0) as u64);
        if end_ms <= start_ms {
            continue;
        }
        let category = s["category"].as_str().unwrap_or("").to_owned();
        match s["actionType"].as_str() {
            Some("chapter") => out.chapters.push(Chapter {
                name: s["description"].as_str().unwrap_or("").trim().to_owned(),
                start_ms,
                end_ms,
            }),
            Some("skip") if CATEGORIES.contains(&category.as_str()) => out.segments.push(Segment {
                category,
                start_ms,
                end_ms,
            }),
            _ => {}
        }
    }
    out.segments.sort_by_key(|s| s.start_ms);
    out.chapters.sort_by_key(|c| c.start_ms);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the real service (`cargo test -p rl-sources -- --ignored sponsorblock_live`).
    #[tokio::test]
    #[ignore = "network"]
    async fn sponsorblock_live() {
        let http = rl_youtube::http::Http::new().unwrap();
        let sb = SponsorBlock::new(Arc::new(http));
        let v = sb.video("kJQP7kiw5Fk").await.unwrap();
        assert!(!v.segments.is_empty(), "{v:?}");
        assert!(v.segments.iter().all(|s| s.end_ms > s.start_ms));
    }

    #[test]
    fn parses_only_that_video() {
        let all: Value = serde_json::from_str(
            r#"[{"videoID":"other","segments":[{"category":"sponsor","actionType":"skip","segment":[1,2]}]},
                {"videoID":"abc","segments":[
                  {"category":"outro","actionType":"skip","segment":[200.5,210]},
                  {"category":"sponsor","actionType":"skip","segment":[10,20.25]},
                  {"category":"chapter","actionType":"chapter","segment":[0,60],"description":" Intro "},
                  {"category":"poi_highlight","actionType":"poi","segment":[5,5]},
                  {"category":"sponsor","actionType":"skip","segment":[30,30]}]}]"#,
        )
        .unwrap();
        let v = parse(&all, "abc");
        assert_eq!(
            v.segments,
            vec![
                Segment {
                    category: "sponsor".into(),
                    start_ms: 10_000,
                    end_ms: 20_250
                },
                Segment {
                    category: "outro".into(),
                    start_ms: 200_500,
                    end_ms: 210_000
                },
            ]
        );
        assert_eq!(v.chapters[0].name, "Intro");
        assert_eq!(v.only(&["outro".into()]).len(), 1);
        assert_eq!(parse(&all, "nope"), VideoSegments::default());
    }
}
