//! YouTube source: url recognition, search (YouTube and YouTube Music), playlist / mix, video info
//! and the **playable audio url** (tries clients in order; has the encrypted url resolved by the
//! signature solver — our own solver or yt-cipher, see `signature`). Response parsing does not
//! memorize paths: the relevant items (`videoRenderer`, `lockupViewModel`,
//! `playlistPanelVideoRenderer`, `musicResponsiveListItemRenderer`) are searched in the tree; it
//! breaks less when YouTube shifts the layout.
//!
//! **VISIONOS** (yt-dlp 2026.08.19's default) gives itag 251 plain and googlevideo serves the
//! whole file without a poToken (measured 06.11.2026) → Opus passes through, first in order.
//! Earlier measurement (same day, older versions): ANDROID_VR gives itag 251 plain but gets stuck
//! on the bot check for most videos; ANDROID gives only itag 18 (MP4: H.264 + AAC) plain and that
//! streams (the live Lavalink's path); MWEB, TVHTML5_SIMPLY, WEB_REMIX give 251 encrypted but
//! without a poToken the url returns 403 after the first chunk — eliminated by the mid-file probe.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::cipher::Cipher;
use crate::http::Http;
use crate::innertube::{Client, Format, InnerTube, VideoInfo};
use crate::prefetch::Prefetch;
use crate::signature::Signer;

/// Clients tried for the audio url, in order.
pub const AUDIO_CLIENT_ORDER: [Client; 6] = [
    Client::VisionOs,
    Client::AndroidVr,
    Client::Android,
    Client::MWeb,
    Client::TvSimply,
    Client::Music,
];

/// Most pages read from a playlist (a page is ~100 tracks).
const MAX_PAGES: usize = 10;
/// Player script and sts cache.
const SCRIPT_TTL: Duration = Duration::from_secs(3600);

/// Track info corresponding to Lavalink `TrackInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub live: bool,
    pub artwork_url: Option<String>,
}

impl Track {
    pub fn url(&self) -> String {
        format!("https://www.youtube.com/watch?v={}", self.id)
    }

    fn default_artwork(id: &str) -> String {
        format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
    }

    fn from_video(v: &VideoInfo) -> Self {
        Track {
            id: v.id.clone(),
            title: v.title.clone(),
            author: v.author.clone(),
            duration_ms: v.duration_ms,
            live: v.live,
            artwork_url: Some(Self::default_artwork(&v.id)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
    /// Index of the track selected with `v=` in the url.
    pub selected: Option<usize>,
}

/// What a YouTube url points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Video(String),
    Playlist {
        playlist: String,
        video: Option<String>,
    },
}

fn is_valid_id(k: &str) -> bool {
    k.len() == 11
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether a list id is a mix, read from the `next` endpoint. `RD…` ids are, except YouTube
/// Music's album and curated lists (`RDCLAK5uy_…`): those are ordinary playlists.
fn is_mix(playlist: &str) -> bool {
    playlist.starts_with("RD") && !playlist.starts_with("RDCLAK")
}

/// The video a mix starts from: the url's selected video, or the one a video mix's id carries
/// (`RD` + the video id, as in `/playlist?list=RDdQw4w9WgXcQ` shared without `v=`).
fn mix_seed<'a>(playlist: &'a str, video: Option<&'a str>) -> Option<&'a str> {
    video.or_else(|| playlist.strip_prefix("RD").filter(|v| is_valid_id(v)))
}

/// youtube.com/watch?v=, youtu.be/, /shorts/, /embed/, /live/, music.youtube.com, /playlist?list=.
pub fn identify(url: &str) -> Option<Target> {
    let a = url.trim();
    let a = a
        .strip_prefix("https://")
        .or_else(|| a.strip_prefix("http://"))
        .unwrap_or(a);
    let (host, rest) = a.split_once('/').unwrap_or((a, ""));
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let host = host.strip_prefix("m.").unwrap_or(host);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = path.split('#').next().unwrap_or("");
    let param = |name: &str| {
        query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| crate::innertube::percent_decode(v.split('#').next().unwrap_or(v)))
    };
    let video = match host {
        "youtu.be" => Some(path.split('/').next().unwrap_or("").to_owned()),
        "youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
            let parts: Vec<&str> = path.split('/').collect();
            match parts.as_slice() {
                ["watch", ..] => param("v"),
                ["shorts" | "embed" | "live" | "v", k, ..] => Some((*k).to_owned()),
                ["playlist", ..] => None,
                _ => return None,
            }
        }
        _ => return None,
    }
    .filter(|k| is_valid_id(k));
    match (param("list"), video) {
        (Some(l), v) if !l.is_empty() => Some(Target::Playlist {
            playlist: l,
            video: v,
        }),
        (_, Some(v)) => Some(Target::Video(v)),
        _ => None,
    }
}

/// `simpleText`, `runs[].text` or `content`.
fn text(v: &Value) -> String {
    if let Some(s) = v["simpleText"].as_str().or(v["content"].as_str()) {
        return s.to_owned();
    }
    v["runs"]
        .as_array()
        .map(|r| r.iter().filter_map(|x| x["text"].as_str()).collect())
        .unwrap_or_default()
}

/// "3:34", "1:02:03" → ms.
pub fn parse_duration(s: &str) -> Option<u64> {
    let mut t = 0u64;
    let mut n = 0;
    for p in s.trim().split(':') {
        t = t * 60 + p.trim().parse::<u64>().ok()?;
        n += 1;
    }
    (1..=3).contains(&n).then_some(t * 1000)
}

/// All objects named `key` in the tree (depth first, in document order).
fn find_all_into<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == key {
                    out.push(x);
                }
                find_all_into(x, key, out);
            }
        }
        Value::Array(l) => l.iter().for_each(|x| find_all_into(x, key, out)),
        _ => {}
    }
}

fn find_all<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
    let mut c = Vec::new();
    find_all_into(v, key, &mut c);
    c
}

fn dedup(l: Vec<Track>) -> Vec<Track> {
    let mut seen = std::collections::HashSet::new();
    l.into_iter()
        .filter(|t| seen.insert(t.id.clone()))
        .collect()
}

/// YouTube search (`videoRenderer`).
pub fn parse_search(v: &Value) -> Vec<Track> {
    let l = find_all(&v["contents"], "videoRenderer")
        .into_iter()
        .filter_map(|r| {
            let id = r["videoId"].as_str()?.to_owned();
            let duration = parse_duration(&text(&r["lengthText"]));
            Some(Track {
                title: text(&r["title"]),
                author: text(if r["ownerText"].is_null() {
                    &r["longBylineText"]
                } else {
                    &r["ownerText"]
                }),
                duration_ms: duration.unwrap_or(0),
                live: duration.is_none(),
                artwork_url: Some(Track::default_artwork(&id)),
                id,
            })
        })
        .filter(|t| is_valid_id(&t.id))
        .collect();
    dedup(l)
}

/// YouTube Music search (`musicResponsiveListItemRenderer`).
pub fn parse_music_search(v: &Value) -> Vec<Track> {
    let l = find_all(&v["contents"], "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|r| {
            let id = r["playlistItemData"]["videoId"].as_str()?.to_owned();
            let column = |i: usize| {
                &r["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"]
            };
            let second: Vec<&str> = column(1)["runs"]
                .as_array()
                .map(|r| r.iter().filter_map(|x| x["text"].as_str()).collect())
                .unwrap_or_default();
            let parts: Vec<&[&str]> = second.split(|s| s.trim() == "•").collect();
            let author = parts.first().map(|p| p.concat()).unwrap_or_default();
            let duration = second.iter().rev().find_map(|s| parse_duration(s));
            Some(Track {
                title: text(column(0)),
                author,
                duration_ms: duration.unwrap_or(0),
                live: false,
                artwork_url: Some(Track::default_artwork(&id)),
                id,
            })
        })
        .filter(|t| is_valid_id(&t.id))
        .collect();
    dedup(l)
}

/// A playlist item in the new layout (`lockupViewModel`).
fn parse_lockup(r: &Value) -> Option<Track> {
    let id = r["contentId"].as_str()?.to_owned();
    let m = &r["metadata"]["lockupMetadataViewModel"];
    let rows = &m["metadata"]["contentMetadataViewModel"]["metadataRows"];
    let author = rows[0]["metadataParts"][0]["text"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let duration = find_all(&r["contentImage"], "thumbnailBadgeViewModel")
        .into_iter()
        .find_map(|b| b["text"].as_str().and_then(parse_duration));
    let title = m["title"]["content"].as_str().unwrap_or_default();
    Some(Track {
        title: title.to_owned(),
        author,
        duration_ms: duration.unwrap_or(0),
        live: duration.is_none(),
        artwork_url: Some(Track::default_artwork(&id)),
        id,
    })
}

/// Playlist page: the new `lockupViewModel` and the old `playlistVideoRenderer` layouts.
/// Returns: (tracks, next page token).
pub fn parse_playlist_page(v: &Value) -> (Vec<Track>, Option<String>) {
    // The first page is under `contents`, continuation pages under `onResponseReceivedActions`
    // (an empty `contents` also comes in the continuation response; so the actions are checked
    // first).
    let root = if v["onResponseReceivedActions"].is_array() {
        &v["onResponseReceivedActions"]
    } else {
        &v["contents"]
    };
    let mut l: Vec<Track> = find_all(root, "lockupViewModel")
        .into_iter()
        .filter(|r| r["contentType"] == "LOCKUP_CONTENT_TYPE_VIDEO")
        .filter_map(parse_lockup)
        .collect();
    l.extend(
        find_all(root, "playlistVideoRenderer")
            .into_iter()
            .filter_map(|r| {
                let id = r["videoId"].as_str()?.to_owned();
                let duration = r["lengthSeconds"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok());
                Some(Track {
                    title: text(&r["title"]),
                    author: text(&r["shortBylineText"]),
                    duration_ms: duration.unwrap_or(0) * 1000,
                    live: duration.is_none(),
                    artwork_url: Some(Track::default_artwork(&id)),
                    id,
                })
            }),
    );
    let continuation = find_all(root, "continuationCommand")
        .into_iter()
        .find_map(|c| c["token"].as_str().map(str::to_owned));
    (
        dedup(l.into_iter().filter(|t| is_valid_id(&t.id)).collect()),
        continuation,
    )
}

pub fn parse_playlist_name(v: &Value) -> String {
    v["metadata"]["playlistMetadataRenderer"]["title"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            find_all(&v["header"], "pageHeaderViewModel")
                .first()
                .map(|h| text(&h["title"]["dynamicTextViewModel"]["text"]))
        })
        .unwrap_or_default()
}

/// Mix (`next` response, `playlistPanelVideoRenderer`).
pub fn parse_mix(v: &Value) -> Playlist {
    let tracks = dedup(
        find_all(&v["contents"], "playlistPanelVideoRenderer")
            .into_iter()
            .filter_map(|r| {
                let id = r["videoId"].as_str()?.to_owned();
                let duration = parse_duration(&text(&r["lengthText"]));
                Some(Track {
                    title: text(&r["title"]),
                    author: text(&r["shortBylineText"]),
                    duration_ms: duration.unwrap_or(0),
                    live: duration.is_none(),
                    artwork_url: Some(Track::default_artwork(&id)),
                    id,
                })
            })
            .filter(|t| is_valid_id(&t.id))
            .collect(),
    );
    let name = find_all(&v["contents"], "playlist")
        .into_iter()
        .find_map(|p| p["title"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "YouTube Mix".into());
    Playlist {
        name,
        tracks,
        selected: None,
    }
}

/// Playable audio url.
#[derive(Debug, Clone)]
pub struct AudioUrl {
    pub url: String,
    pub client: Client,
    pub format: Format,
    pub track: Track,
    /// Track loudness relative to YouTube's reference (dB): the format's `loudnessDb`, otherwise
    /// `playerConfig.audioConfig.loudnessDb`.
    pub loudness_db: Option<f32>,
    /// A live stream: `url` is its HLS master playlist (`hlsManifestUrl`) and `format` only
    /// names it (itag 0, no length).
    pub live: bool,
}

/// Size of the range [`YouTube::probe`] asks for.
const PROBE_BYTES: u64 = 64 * 1024;

/// Where the probe reads: the last [`PROBE_BYTES`] of the file; without a length, 4/5 into the
/// size estimated from the bitrate and duration (within 0.1% of the real size for itag 18,
/// measured 13.11.2026), so it is past the part a limited url serves but inside the file.
fn probe_start(f: &Format) -> u64 {
    if let Some(len) = f.content_length {
        return len.saturating_sub(PROBE_BYTES);
    }
    let estimate = f.bitrate.saturating_mul(f.duration_ms.unwrap_or(0)) / 8000;
    if estimate > 0 {
        estimate / 5 * 4
    } else {
        1_000_000
    }
}

/// Best of the formats that have a url: first WebM/Opus (251, then the highest bitrate),
/// otherwise itag 18 (MP4/AAC). Formats without a url (SABR) do not count.
fn select_format(l: &[Format]) -> Option<&Format> {
    let with_url = || l.iter().filter(|f| f.url.is_some() || f.cipher.is_some());
    with_url()
        .find(|f| f.itag == 251)
        .or_else(|| {
            with_url()
                .filter(|f| f.is_webm_opus())
                .max_by_key(|f| f.bitrate)
        })
        .or_else(|| with_url().find(|f| f.itag == 18))
}

#[derive(Clone)]
pub struct YouTube {
    it: InnerTube,
    signer: Option<Signer>,
    script: Arc<Mutex<Option<(String, u64, Instant)>>>,
    /// Clients tried for the audio url (default `AUDIO_CLIENT_ORDER`).
    order: Vec<Client>,
    /// Audio urls resolved when the track was loaded, before the play command.
    prefetched: Prefetch<AudioUrl>,
}

/// How long a prefetched audio url may be used (googlevideo urls live for hours).
const PREFETCH_TTL: std::time::Duration = std::time::Duration::from_secs(300);
/// At most this many prefetched urls are kept (a few hundred bytes each). Every player going
/// through a playlist holds one for most of each track (`upnext`), so this is well above the
/// players of a busy node; when full, the oldest is dropped.
const PREFETCH_CAPACITY: usize = 2048;
/// A prefetched url older than this is resolved again when its track is prepared to play later
/// ([`YouTube::prepare_audio`]): it would expire ([`PREFETCH_TTL`]) before the play command.
pub const PREPARE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(240);

/// Start of the error when no client gave an audio url; the rest lists each client's answer.
pub const NO_AUDIO_URL: &str = "no playable audio url: ";

/// A [`NO_AUDIO_URL`] error explained for two readers: `message` for the bot's users (no client
/// names or raw YouTube statuses), `cause` for the server's owner (what to do, then YouTube's
/// answers). Lavalink clients usually show `message` and log `cause`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explained {
    pub message: &'static str,
    pub cause: String,
}

/// Explains a [`NO_AUDIO_URL`] error; `None` for other errors. The most telling reason wins
/// when the clients disagree (a private video is private for all of them; a bot check on one
/// client says less than an age gate on another).
pub fn explain(error: &str) -> Option<Explained> {
    let raw = error.strip_prefix(NO_AUDIO_URL)?;
    let details = raw.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| details.contains(n));
    let (message, hint) = if has(&["private video", "video is private"]) {
        ("This video is private on YouTube.", None)
    } else if has(&[
        "has been removed",
        "video unavailable",
        "no longer available",
        "terminated",
        "does not exist",
    ]) {
        (
            "This video is unavailable on YouTube: it was removed or blocked.",
            None,
        )
    } else if has(&[
        "confirm your age",
        "age-restricted",
        "age restricted",
        "inappropriate for some users",
    ]) {
        (
            "This video is age-restricted on YouTube, so it cannot be played here.",
            Some(
                "YouTube plays age-restricted videos only for signed-in accounts, and RezaletLink does not sign in.",
            ),
        )
    } else if has(&["members-only", "members only", "join this channel"]) {
        ("This video is for the channel's members only.", None)
    } else if has(&[
        "not available in your country",
        "your country",
        "copyright grounds",
    ]) {
        (
            "This video is blocked in the country the music server is in.",
            Some(
                "YouTube blocks this video in the server's country; through a `proxy` in another country it can play.",
            ),
        )
    } else if has(&["premieres in", "live event will begin", "will begin in"]) {
        (
            "This video has not started yet (premiere or scheduled live stream).",
            None,
        )
    } else if has(&["not a bot"]) {
        (
            "YouTube is blocking the music server right now, so other songs may fail too. The server's owner needs to fix this.",
            Some(
                "YouTube flagged this server's IP address and asks it to sign in (\"confirm you're not a bot\"). It may lift after a few hours; to fix it for good, set `proxy` or `ip_block` (see \"Outgoing connections\" in the docs).",
            ),
        )
    } else if has(&["connection:", "timeout"]) {
        (
            "The music server could not reach YouTube. Try again in a moment.",
            Some(
                "The server could not connect to YouTube: check its internet connection, DNS, firewall and `proxy`.",
            ),
        )
    } else {
        (
            "YouTube did not give playable audio for this video. Try again or pick another video.",
            Some(
                "No YouTube client gave a stream that works. If many videos fail this way, update RezaletLink.",
            ),
        )
    };
    let cause = match hint {
        Some(h) => format!("{h} YouTube's answers: {raw}"),
        None => format!("YouTube's answers: {raw}"),
    };
    Some(Explained { message, cause })
}

impl YouTube {
    /// With yt-cipher (or without a solver). To choose the solver, [`YouTube::with_signer`].
    pub fn new(http: Http, cipher: Option<Cipher>) -> Self {
        Self::with_signer(http, cipher.map(Signer::Remote))
    }

    /// Choosing the signature solver (local or yt-cipher).
    pub fn with_signer(http: Http, signer: Option<Signer>) -> Self {
        YouTube {
            it: InnerTube::new(http),
            signer,
            script: Arc::new(Mutex::new(None)),
            order: AUDIO_CLIENT_ORDER.to_vec(),
            prefetched: Prefetch::new(PREFETCH_TTL, PREFETCH_CAPACITY),
        }
    }

    /// Change the client order (testing: to force the fallback path).
    pub fn with_client_order(mut self, order: Vec<Client>) -> Self {
        if !order.is_empty() {
            self.order = order;
        }
        self
    }

    pub fn innertube(&self) -> &InnerTube {
        &self.it
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Track>, String> {
        let start = std::time::Instant::now();
        let raw = self.it.search_raw(query).await?;
        let fetched = start.elapsed();
        let tracks = parse_search(&raw);
        debug!(
            target: "rl_youtube::http",
            fetch_ms = fetched.as_millis() as u64,
            parse_us = (start.elapsed() - fetched).as_micros() as u64,
            tracks = tracks.len(),
            "search timing"
        );
        Ok(tracks)
    }

    pub async fn music_search(&self, query: &str) -> Result<Vec<Track>, String> {
        Ok(parse_music_search(&self.it.music_search_raw(query).await?))
    }

    /// Playlist or mix (`RD…`). `video`: the track selected in the url.
    pub async fn playlist(&self, playlist: &str, video: Option<&str>) -> Result<Playlist, String> {
        let mut l = if is_mix(playlist) {
            // With no video to start from (My Mix `RDMM`, YouTube Music's `RDTMAK5uy_…`),
            // YouTube picks one.
            parse_mix(
                &self
                    .it
                    .next_raw(mix_seed(playlist, video), playlist)
                    .await?,
            )
        } else {
            let first = self.it.playlist_raw(playlist).await?;
            if let Some(h) = first["alerts"][0]["alertRenderer"]["text"].as_object() {
                let h = text(&Value::Object(h.clone()));
                if first["contents"].is_null() {
                    return Err(format!("playlist could not be opened: {h}"));
                }
            }
            let name = parse_playlist_name(&first);
            let (mut tracks, mut continuation) = parse_playlist_page(&first);
            let mut page = 1;
            while let Some(c) = continuation.take() {
                if page >= MAX_PAGES {
                    info!(playlist, page, "playlist limit: remaining pages not read");
                    break;
                }
                let (t, c2) = parse_playlist_page(&self.it.continuation_raw(&c).await?);
                if t.is_empty() {
                    break;
                }
                tracks.extend(t);
                continuation = c2;
                page += 1;
            }
            Playlist {
                name,
                tracks: dedup(tracks),
                selected: None,
            }
        };
        if l.tracks.is_empty() {
            return Err("playlist is empty or could not be read".into());
        }
        l.selected = video.and_then(|v| l.tracks.iter().position(|t| t.id == v));
        Ok(l)
    }

    async fn script_and_sts(&self) -> Result<(String, u64), String> {
        let c = self
            .signer
            .as_ref()
            .ok_or("signature solver not configured")?;
        let mut b = self.script.lock().await;
        if let Some((u, s, at)) = b.as_ref()
            && at.elapsed() < SCRIPT_TTL
        {
            return Ok((u.clone(), *s));
        }
        let u = self.it.player_script_url().await?;
        let s = c.sts(&u).await?;
        info!(script = %u, sts = s, solver = c.name(), "player script");
        *b = Some((u.clone(), s, Instant::now()));
        Ok((u, s))
    }

    /// Starts resolving the audio url of `video` in the background (when the track is loaded);
    /// the next [`YouTube::audio_url`] for it uses (or waits for) this result.
    pub fn prefetch_audio_url(&self, video: &str) {
        self.prefetch(video, false);
    }

    /// Like [`YouTube::prefetch_audio_url`], for a track played later (the next one of a
    /// playlist): the first seconds of its audio are fetched too, in the background, so it starts
    /// without waiting for googlevideo. Not for a track about to be played: on a cold connection
    /// the whole head takes longer (300–400 ms seen) than the first bytes of a normal stream.
    pub fn prepare_audio(&self, video: &str) {
        self.prefetch(video, true);
    }

    fn prefetch(&self, video: &str, head: bool) {
        let (yt, id) = (self.clone(), video.to_owned());
        // A url for later must still be fresh when it is played.
        let max_age = if head { PREPARE_MAX_AGE } else { PREFETCH_TTL };
        let started =
            self.prefetched.start_within(
                video,
                max_age,
                async move { yt.resolve_audio_url(&id).await },
            );
        if started {
            debug!(video, head, "audio url prefetch started");
        }
        // The head from the url just started, or one resolved (or resolving) without its head,
        // e.g. since the track was loaded. Not once the play command has taken the url: the
        // stream opening it now would only stop the head fetch.
        if head && let Some(cell) = self.prefetched.peek(video) {
            let (yt, id) = (self.clone(), video.to_owned());
            tokio::spawn(async move {
                if let Ok(u) = cell.await
                    && yt.prefetched.peek(&id).is_some()
                {
                    fetch_head(&u);
                }
            });
        }
    }

    /// Playable audio url of the video: the prefetched one if there is a fresh one, otherwise
    /// resolved now ([`YouTube::resolve_audio_url`]).
    pub async fn audio_url(&self, video: &str) -> Result<AudioUrl, String> {
        if let Some(u) = self.prefetched.take(video).await {
            debug!(video, "audio url from prefetch");
            return Ok(u);
        }
        self.resolve_audio_url(video).await
    }

    /// Resolves the audio url now, ignoring prefetched results (e.g. refreshing an expired url);
    /// clients are tried in `AUDIO_CLIENT_ORDER`, WebM/Opus preferred.
    pub async fn resolve_audio_url(&self, video: &str) -> Result<AudioUrl, String> {
        let mut errors = Vec::new();
        if let Err(e) = self.it.ensure_visitor().await {
            warn!("could not get a visitor id: {e}");
        }
        for client in self.order.clone() {
            let script = if client.needs_player_script() {
                match self.script_and_sts().await {
                    Ok(b) => Some(b),
                    Err(e) => {
                        errors.push(format!("{}: {e}", client.name()));
                        continue;
                    }
                }
            } else {
                None
            };
            let c = match self
                .it
                .player(client, video, script.as_ref().map(|b| b.1))
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            if c.status != "OK" {
                errors.push(format!(
                    "{}: {} {}",
                    client.name(),
                    c.status,
                    c.reason.unwrap_or_default()
                ));
                continue;
            }
            // A live stream has no file to download: its HLS playlist is played instead.
            if let (Some(v), Some(hls)) = (&c.video, &c.hls)
                && v.live
            {
                return Ok(AudioUrl {
                    url: hls.clone(),
                    client,
                    format: Format {
                        itag: 0,
                        mime: "application/vnd.apple.mpegurl".into(),
                        bitrate: 0,
                        content_length: None,
                        duration_ms: None,
                        url: Some(hls.clone()),
                        cipher: None,
                        loudness_db: None,
                    },
                    track: Track::from_video(v),
                    loudness_db: None,
                    live: true,
                });
            }
            let Some(format) = select_format(&c.formats) else {
                errors.push(format!(
                    "{}: no WebM/Opus or itag 18 with url",
                    client.name()
                ));
                continue;
            };
            let url = match (&format.cipher, &format.url, &script, &self.signer) {
                (None, Some(u), _, _) if !client.needs_player_script() => u.clone(),
                (_, _, Some((b, _)), Some(signer)) => match signer.resolve(format, b).await {
                    Ok(u) => u,
                    Err(e) => {
                        errors.push(format!("{}: {e}", client.name()));
                        continue;
                    }
                },
                _ => {
                    errors.push(format!("{}: no url (SABR)", client.name()));
                    continue;
                }
            };
            // Before accepting the url, ask for a small range near the end of the file: the web
            // clients' url returns 403 after the first chunk without a poToken (M6 measurement),
            // and ANDROID_VR's itag 18 url only serves about the first minute (13.11.2026: a
            // 1:43 track stopped at 0:33). Playback should not die partway; such a url is
            // eliminated here.
            if let Err(e) = self.probe(&url, client, format).await {
                errors.push(format!("{}: {e}", client.name()));
                continue;
            }
            let Some(v) = &c.video else {
                errors.push(format!("{}: no videoDetails", client.name()));
                continue;
            };
            let loudness_db = format.loudness_db.or_else(|| {
                c.raw["playerConfig"]["audioConfig"]["loudnessDb"]
                    .as_f64()
                    .map(|x| x as f32)
            });
            debug!(
                video,
                client = client.name(),
                itag = format.itag,
                loudness_db,
                "audio url found"
            );
            return Ok(AudioUrl {
                url,
                client,
                format: format.clone(),
                track: Track::from_video(v),
                loudness_db,
                live: false,
            });
        }
        warn!(video, ?errors, "no client gave an audio url");
        Err(format!("{NO_AUDIO_URL}{}", errors.join("; ")))
    }

    async fn probe(&self, url: &str, client: Client, format: &Format) -> Result<(), String> {
        let start = probe_start(format);
        let range = format!("bytes={start}-{}", start + PROBE_BYTES - 1);
        let c = self
            .it
            .http()
            .get(
                url,
                &[("range", &range), ("user-agent", client.user_agent())],
            )
            .await?;
        if c.status.as_u16() == 206 {
            Ok(())
        } else {
            Err(format!(
                "url does not stream (HTTP {} near the end)",
                c.status
            ))
        }
    }

    /// Video info only (without resolving the url; ANDROID_VR is enough).
    /// Track info of one video. Tries the audio clients in order (VISIONOS first): a single
    /// client was fragile, ANDROID_VR sometimes answers LOGIN_REQUIRED ("confirm you're not a
    /// bot") for a while (seen 07.11.2026 while VISIONOS kept working).
    pub async fn video(&self, video: &str) -> Result<Track, String> {
        let mut errors = Vec::new();
        for client in self.order.iter().copied() {
            match self.it.player(client, video, None).await {
                Ok(c) => match (&c.video, c.status.as_str()) {
                    (Some(v), "OK") => return Ok(Track::from_video(v)),
                    _ => errors.push(format!(
                        "{}: {} {}",
                        client.name(),
                        c.status,
                        c.reason.unwrap_or_default()
                    )),
                },
                Err(e) => errors.push(format!("{}: {e}", client.name())),
            }
        }
        Err(format!("video could not be opened: {}", errors.join("; ")))
    }
}

/// Starts fetching the first seconds of `u`'s audio in the background
/// ([`crate::download::Downloader::fetch_head`]); once per url.
fn fetch_head(u: &AudioUrl) {
    if !u.live
        && let Ok(d) = crate::download::shared()
    {
        d.with_user_agent(u.client.user_agent())
            .fetch_head(&u.url, u.format.content_length);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn explanations() {
        use super::{NO_AUDIO_URL, explain};
        let m = |d: &str| explain(&format!("{NO_AUDIO_URL}{d}")).unwrap();
        // Seen on the hosted server, 2026-11-27.
        let age = m(
            "VISIONOS: LOGIN_REQUIRED Sign in to confirm your age; ANDROID_VR: LOGIN_REQUIRED Sign in to confirm your age",
        );
        assert!(age.message.contains("age-restricted"));
        assert!(
            age.cause
                .starts_with("YouTube plays age-restricted videos only")
        );
        assert!(
            age.cause
                .ends_with("ANDROID_VR: LOGIN_REQUIRED Sign in to confirm your age")
        );
        // The age gate says more than another client's bot check.
        assert!(m("VISIONOS: LOGIN_REQUIRED Sign in to confirm you're not a bot; WEB: LOGIN_REQUIRED Sign in to confirm your age").message.contains("age-restricted"));
        // Seen on a self-hosted server, 2026-12-05.
        let bot = m(
            "VISIONOS: LOGIN_REQUIRED Sign in to confirm you\u{2019}re not a bot; TVHTML5_SIMPLY: UNPLAYABLE Sign in to confirm you\u{2019}re not a bot",
        );
        assert!(bot.message.contains("blocking the music server"));
        assert!(bot.cause.contains("`proxy` or `ip_block`"));
        assert!(
            m("VISIONOS: LOGIN_REQUIRED Private video")
                .message
                .contains("private")
        );
        let private = m("VISIONOS: LOGIN_REQUIRED Private video");
        assert_eq!(
            private.cause,
            "YouTube's answers: VISIONOS: LOGIN_REQUIRED Private video"
        );
        assert!(
            m("VISIONOS: ERROR Video unavailable")
                .message
                .contains("unavailable")
        );
        assert!(m("VISIONOS: UNPLAYABLE The uploader has not made this video available in your country").message.contains("country"));
        // Seen on the hosted server, 2026-11-20.
        assert!(
            m("connection: client error (Connect); connection: client error (Connect)")
                .message
                .contains("could not reach YouTube")
        );
        assert!(
            m("WEB: no url (SABR); VISIONOS: url does not stream (HTTP 403 near the end)")
                .message
                .contains("did not give")
        );
        // Client names never reach the message.
        assert!(!m("VISIONOS: x; ANDROID_VR: y").message.contains("VISIONOS"));
        // Other errors are left alone.
        assert_eq!(explain("HTTP audio: connection refused"), None);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn the_probe_reads_near_the_end() {
        let f = |content_length, bitrate, duration_ms| Format {
            itag: 18,
            mime: "video/mp4".into(),
            bitrate,
            content_length,
            duration_ms,
            url: None,
            cipher: None,
            loudness_db: None,
        };
        // The last 64 KiB: past the first minute an ANDROID_VR itag 18 url serves.
        assert_eq!(probe_start(&f(Some(1_524_195), 0, None)), 1_458_659);
        assert_eq!(probe_start(&f(Some(1000), 0, None)), 0);
        // No length: 4/5 into the estimate (330 kbit/s for 103 s ≈ 4.2 MB).
        assert_eq!(probe_start(&f(None, 330_000, Some(103_000))), 3_399_000);
        assert_eq!(probe_start(&f(None, 0, None)), 1_000_000);
    }

    #[test]
    fn url_recognition() {
        let v = |s: &str| Some(Target::Video(s.into()));
        assert_eq!(
            identify("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            v("dQw4w9WgXcQ")
        );
        assert_eq!(
            identify("https://youtu.be/dQw4w9WgXcQ?si=abc"),
            v("dQw4w9WgXcQ")
        );
        assert_eq!(identify("youtube.com/shorts/dQw4w9WgXcQ"), v("dQw4w9WgXcQ"));
        assert_eq!(
            identify("https://m.youtube.com/watch?feature=x&v=dQw4w9WgXcQ#t=3"),
            v("dQw4w9WgXcQ")
        );
        assert_eq!(
            identify("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            v("dQw4w9WgXcQ")
        );
        assert_eq!(
            identify("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ"),
            Some(Target::Playlist {
                playlist: "RDdQw4w9WgXcQ".into(),
                video: Some("dQw4w9WgXcQ".into())
            })
        );
        assert_eq!(
            identify("https://www.youtube.com/playlist?list=PLx"),
            Some(Target::Playlist {
                playlist: "PLx".into(),
                video: None
            })
        );
        assert_eq!(identify("https://www.youtube.com/watch?v=short"), None);
        assert_eq!(identify("https://open.spotify.com/track/x"), None);
        assert_eq!(identify("https://www.youtube.com/@channel"), None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3:34"), Some(214_000));
        assert_eq!(parse_duration("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration("LIVE"), None);
        assert_eq!(parse_duration(""), None);
    }

    const SEARCH: &str = include_str!("../tests/data/search.json");
    const MUSIC: &str = include_str!("../tests/data/music.json");
    const PLAYLIST: &str = include_str!("../tests/data/playlist.json");
    const MIX: &str = include_str!("../tests/data/mix.json");

    #[test]
    fn search() {
        let l = parse_search(&serde_json::from_str(SEARCH).unwrap());
        assert!(l.len() >= 3, "{l:?}");
        assert_eq!(l[0].id, "cpp69ghR1IM");
        assert!(l[0].title.contains("Şımarık"));
        assert_eq!(l[0].duration_ms, 192_000);
        assert!(!l[0].author.is_empty());
    }

    #[test]
    fn music_search() {
        let l = parse_music_search(&serde_json::from_str(MUSIC).unwrap());
        assert!(!l.is_empty());
        assert_eq!(l[0].id, "JJPlzNajdUs");
        assert_eq!(l[0].author, "Tarkan");
        assert_eq!(l[0].duration_ms, 236_000);
    }

    #[test]
    fn playlist_and_continuation() {
        let v: Value = serde_json::from_str(PLAYLIST).unwrap();
        let (l, continuation) = parse_playlist_page(&v);
        assert!(l.len() >= 3);
        assert_eq!(l[0].id, "fOT0BUpITw8");
        assert_eq!(l[0].author, "Peso Pluma");
        assert_eq!(l[0].duration_ms, 235_000);
        assert!(continuation.is_some());
        assert_eq!(parse_playlist_name(&v), "Popular Music Videos");
        // Continuation page: empty `contents` + tracks in the actions.
        let continuation_page = json!({"contents": {"x": []}, "onResponseReceivedActions": [{"appendContinuationItemsAction":
            {"continuationItems": [v["contents"].clone()]}}]});
        assert_eq!(parse_playlist_page(&continuation_page).0.len(), l.len());
        // The old layout is read too.
        let old = json!({"contents": {"x": [{"playlistVideoRenderer": {
            "videoId": "dQw4w9WgXcQ", "title": {"runs": [{"text": "A"}]},
            "shortBylineText": {"runs": [{"text": "B"}]}, "lengthSeconds": "10"}}]}});
        assert_eq!(parse_playlist_page(&old).0[0].duration_ms, 10_000);
    }

    #[test]
    fn mix() {
        let l = parse_mix(&serde_json::from_str(MIX).unwrap());
        assert!(l.tracks.len() >= 3);
        assert_eq!(l.tracks[0].id, "dQw4w9WgXcQ");
        assert_eq!(l.tracks[0].duration_ms, 214_000);
    }

    #[test]
    fn mix_seed_video() {
        // The url's video wins; without one, a video mix's id carries it.
        assert_eq!(
            mix_seed("RDzG-9B_iGIw8", Some("dQw4w9WgXcQ")),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(mix_seed("RDzG-9B_iGIw8", None), Some("zG-9B_iGIw8"));
        // Other RD lists (My Mix, album radios) carry no video id.
        assert_eq!(mix_seed("RDMM", None), None);
        // YouTube Music album and curated lists are ordinary playlists, not mixes.
        assert!(is_mix("RDzG-9B_iGIw8") && is_mix("RDMM"));
        assert!(is_mix("RDTMAK5uy_nGQKSMIkpr4o9VI_2i56pkGliD6FQRo50"));
        assert!(!is_mix("RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"));
        assert!(!is_mix("PLrAXtmErZgOeiKm4sgNOknGvNjby9efdf"));
        assert_eq!(
            mix_seed("RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs", None),
            None
        );
    }

    #[test]
    fn format_selection() {
        let f = |itag, mime: &str, bitrate| Format {
            itag,
            mime: mime.into(),
            bitrate,
            content_length: None,
            duration_ms: None,
            url: Some("https://x".into()),
            cipher: None,
            loudness_db: None,
        };
        let l = vec![
            f(140, "audio/mp4", 130),
            f(250, "audio/webm; codecs=\"opus\"", 70),
            f(249, "audio/webm; codecs=\"opus\"", 50),
        ];
        assert_eq!(select_format(&l).unwrap().itag, 250);
        let mut l2 = l.clone();
        l2.push(f(251, "audio/webm; codecs=\"opus\"", 140));
        assert_eq!(select_format(&l2).unwrap().itag, 251);
        assert!(select_format(&l[..1]).is_none());
        // 251 without a url does not count; itag 18 is the fallback.
        let mut l3 = vec![f(18, "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"", 500)];
        let mut without_url = f(251, "audio/webm; codecs=\"opus\"", 140);
        without_url.url = None;
        l3.push(without_url);
        assert_eq!(select_format(&l3).unwrap().itag, 18);
    }
}
