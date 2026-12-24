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
use crate::outbound::YtRoute;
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
    /// The route that resolved the url: everything done with it (downloads, the head fetched
    /// ahead, HLS) must use the same one ([`crate::download::Downloader::on_route`]).
    pub route: YtRoute,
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
    /// `youtube_proxy`: the fallback route for audio urls.
    proxy_route: Option<ProxyRoute>,
    /// The direct route's resolve limit and session renewal.
    direct: RouteSession,
    /// Counters of finished resolves (the process-wide ones unless a test gives its own).
    health: Arc<crate::health::Health>,
    /// The proxy pool, the last route of audio urls (the process-wide one unless a test gives
    /// its own; empty and unused outside hosted mode).
    pool: Arc<crate::pool::ProxyPool>,
}

/// Audio url resolves that run at once over one route; the others wait their turn. A burst of
/// concurrent resolves on a new session (a restart restoring every player at once) gets that
/// session flagged by YouTube (seen live 19.12.2026: 14 at once all refused, one by one fine).
pub const RESOLVES_PER_ROUTE: usize = 2;

/// Least time between two renewals of a route's visitor id ([`YouTube::with_session_renewal`]).
pub const SESSION_RENEWAL_INTERVAL: Duration = Duration::from_secs(60);

/// Longest a resolve waits for its turn on one route ([`RESOLVES_PER_ROUTE`]); then it fails
/// with [`QUEUE_BUSY`] ([`YouTube::with_resolve_queue_wait`]). Only the wait is bounded, not the
/// resolve itself.
pub const RESOLVE_QUEUE_WAIT: Duration = Duration::from_secs(60);

/// Start of the error of a resolve that waited [`RESOLVE_QUEUE_WAIT`] without getting its turn.
/// It is about this server, not YouTube's answer: no fallback route, hold or session renewal.
pub const QUEUE_BUSY: &str = "YouTube is busy on this server: ";

/// What one route keeps besides its InnerTube client: the permits of its resolves, how many wait
/// for one, and when its visitor id was last renewed.
#[derive(Clone)]
pub(crate) struct RouteSession {
    permits: Arc<tokio::sync::Semaphore>,
    waiting: Arc<std::sync::atomic::AtomicUsize>,
    queue_wait: Duration,
    renewed: Arc<std::sync::Mutex<Option<Instant>>>,
    interval: Duration,
}

/// Counts a resolve in [`RouteSession::waiting`] while it waits (also if it is dropped).
struct Waiting<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl RouteSession {
    fn new() -> Self {
        RouteSession {
            permits: Arc::new(tokio::sync::Semaphore::new(RESOLVES_PER_ROUTE)),
            waiting: Default::default(),
            queue_wait: RESOLVE_QUEUE_WAIT,
            renewed: Default::default(),
            interval: SESSION_RENEWAL_INTERVAL,
        }
    }

    /// One of the route's permits, waiting at most `queue_wait`; on timeout the error says how
    /// many other resolves were ahead (running or waiting).
    async fn turn(&self) -> Result<tokio::sync::SemaphorePermit<'_>, RouteFailure> {
        use std::sync::atomic::Ordering;
        let fail = |text: String, busy| RouteFailure {
            errors: vec![text],
            refused: false,
            proxy_down: false,
            busy,
            local: false,
        };
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(&self.waiting);
        match tokio::time::timeout(self.queue_wait, self.permits.acquire()).await {
            Ok(Ok(p)) => Ok(p),
            // Never closed.
            Ok(Err(_)) => Err(fail("resolver stopped".into(), false)),
            Err(_) => {
                let running = RESOLVES_PER_ROUTE.saturating_sub(self.permits.available_permits());
                let others = self.waiting.load(Ordering::Relaxed).saturating_sub(1);
                let n = running + others;
                let songs = if n == 1 { "song was" } else { "songs were" };
                Err(fail(
                    format!("{QUEUE_BUSY}{n} {songs} already waiting; try again"),
                    true,
                ))
            }
        }
    }

    /// Whether a refused session may be renewed now (at most once per `interval`); if so, the
    /// time is taken.
    fn renewal_due(&self) -> bool {
        let mut r = self.renewed.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if r.is_some_and(|at| now.duration_since(at) < self.interval) {
            return false;
        }
        *r = Some(now);
        true
    }
}

/// How long the direct route is held after YouTube refused it ([`YouTube::with_hold_times`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldTimes {
    /// The first hold; it doubles each time direct is refused again right after one, up to `max`.
    pub first: Duration,
    pub max: Duration,
}

impl Default for HoldTimes {
    fn default() -> Self {
        HoldTimes {
            first: Duration::from_secs(15 * 60),
            max: Duration::from_secs(120 * 60),
        }
    }
}

/// The `youtube_proxy` route: its own InnerTube client (own connections, own visitor id) and the
/// hold of the direct route.
#[derive(Clone)]
struct ProxyRoute {
    it: InnerTube,
    hold: Arc<std::sync::Mutex<Hold>>,
    times: HoldTimes,
    session: RouteSession,
}

/// While `until` is ahead, audio urls are resolved through the proxy without trying direct.
#[derive(Debug, Default)]
struct Hold {
    until: Option<Instant>,
    /// The last hold's length; `None` once direct worked again.
    last: Option<Duration>,
}

/// "15 min", or seconds for a short (test) hold.
fn minutes(d: Duration) -> String {
    if d >= Duration::from_secs(60) {
        format!("{} min", d.as_secs() / 60)
    } else {
        format!("{} s", d.as_secs_f32())
    }
}

impl ProxyRoute {
    fn lock(&self) -> std::sync::MutexGuard<'_, Hold> {
        self.hold.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn direct_held(&self) -> bool {
        self.lock().until.is_some_and(|u| Instant::now() < u)
    }

    /// YouTube refused the direct address: hold it (unless a hold is already running; several
    /// resolves failing at once count once). Whether a hold was started.
    fn direct_refused(&self) -> bool {
        let mut h = self.lock();
        let now = Instant::now();
        if h.until.is_some_and(|u| now < u) {
            return false;
        }
        let hold = match h.last {
            Some(d) => (d * 2).min(self.times.max),
            None => self.times.first,
        };
        h.last = Some(hold);
        h.until = Some(now + hold);
        info!(
            "YouTube refuses the direct address: using youtube_proxy for {}",
            minutes(hold)
        );
        true
    }

    /// Direct gave an audio url: the hold ends and starts from the first length next time.
    fn direct_worked(&self) {
        let mut h = self.lock();
        if h.last.is_some() {
            h.last = None;
            h.until = None;
            info!("YouTube accepts the direct address again: youtube_proxy is no longer used");
        }
    }
}

/// Why no client of one route gave an audio url.
struct RouteFailure {
    errors: Vec<String>,
    /// One of the answers is about the address, not the video: the probe's 403, a bot check, a
    /// 429.
    refused: bool,
    /// The route's proxy could not open a connection.
    proxy_down: bool,
    /// The resolve did not get its turn in time ([`RESOLVE_QUEUE_WAIT`]): YouTube was not asked.
    busy: bool,
    /// YouTube was not asked for a reason of this server (a pool proxy that left the list).
    local: bool,
}

impl RouteFailure {
    /// A failure that did not reach YouTube for a reason of this server.
    fn local(text: String) -> Self {
        RouteFailure {
            errors: vec![text],
            refused: false,
            proxy_down: false,
            busy: false,
            local: true,
        }
    }

    /// YouTube answered about the video itself (private, removed, age, region, …): no other
    /// route would get another answer.
    fn about_the_video(&self) -> bool {
        !self.refused && !self.proxy_down && !self.busy && !self.local
    }

    fn text(&self) -> String {
        if self.busy {
            // Not a YouTube answer: shown as it is (`explain` leaves it alone).
            return self.errors.join("; ");
        }
        format!("{NO_AUDIO_URL}{}", self.errors.join("; "))
    }
}

/// The error when both routes were tried: both lists of answers. A route that did not get its
/// turn says so alone ("try again" is what helps).
fn both_failed(direct: &RouteFailure, proxy: &RouteFailure) -> String {
    if let Some(busy) = [direct, proxy].into_iter().find(|f| f.busy) {
        return busy.text();
    }
    format!(
        "{NO_AUDIO_URL}direct: {}; through youtube_proxy: {}",
        direct.errors.join("; "),
        proxy.errors.join("; ")
    )
}

/// Why the routes before the pool gave no audio url: the error as it reads without the pool,
/// and each route's failure, named as in that error.
struct Earlier {
    text: String,
    failures: Vec<(&'static str, RouteFailure)>,
}

impl Earlier {
    fn one(name: &'static str, f: RouteFailure) -> Self {
        Earlier {
            text: f.text(),
            failures: vec![(name, f)],
        }
    }

    /// Whether the pool may be tried: every earlier route failed, at least one was refused by
    /// address, and none was busy or answered about the video. (A dead `youtube_proxy` is
    /// neither: it never reached YouTube.)
    fn pool_may_help(&self) -> bool {
        let f = || self.failures.iter().map(|(_, f)| f);
        f().any(|f| f.refused) && !f().any(|f| f.busy || f.about_the_video())
    }
}

/// The error when the pool was tried too: every route's answers, pool proxies by id only.
fn pool_failed(earlier: &Earlier, pool: &[(u32, RouteFailure)]) -> String {
    let mut parts: Vec<String> = earlier
        .failures
        .iter()
        .map(|(name, f)| format!("{name}: {}", f.errors.join("; ")))
        .collect();
    parts.extend(
        pool.iter()
            .map(|(id, f)| format!("through pool proxy #{id}: {}", f.errors.join("; "))),
    );
    format!("{NO_AUDIO_URL}{}", parts.join("; "))
}

/// An [`Http`] error below HTTP: no connection, a broken tunnel or TLS, a connection closed
/// before the answer, a timeout. (Statuses and bodies that are not JSON are answers.)
fn is_transport_error(e: &str) -> bool {
    e.starts_with("connection:") || e.starts_with("body:") || e == "timeout"
}

/// A player answer saying the address is refused: an HTTP 429, or the bot check.
fn refuses_the_address(text: &str) -> bool {
    text.contains("HTTP 429") || text.contains("not a bot")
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
                "YouTube plays age-restricted videos only for signed-in accounts. Set `youtube_tv_refresh_tokens` or `youtube_android_vr_refresh_tokens` (run `rezaletlink get-oauth-token tv`), or `youtube_cookies` / `youtube_cookie_file`.",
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
                "YouTube flagged this server's IP address and asks it to sign in (\"confirm you're not a bot\"). It may lift after a few hours; to fix it for good, set `youtube_tv_refresh_tokens` or `youtube_android_vr_refresh_tokens` (run `rezaletlink get-oauth-token tv`), `youtube_cookies`, `proxy`, or `ip_block` (see \"Outgoing connections\" in the docs).",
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

    /// Live engines of the local signature solver; `None` without one (yt-cipher or no solver).
    pub fn signature_engines(&self) -> Option<usize> {
        self.signer.as_ref().and_then(Signer::engines)
    }

    /// Choosing the signature solver (local or yt-cipher).
    pub fn with_signer(http: Http, signer: Option<Signer>) -> Self {
        Self::with_auth(http, signer, Arc::new(crate::auth::YtAuth::default()))
    }

    /// With auth (OAuth/cookies) for LOGIN_REQUIRED/bot-check cases.
    pub fn with_auth(http: Http, signer: Option<Signer>, auth: Arc<crate::auth::YtAuth>) -> Self {
        YouTube {
            it: InnerTube::with_auth(http, auth),
            signer,
            script: Arc::new(Mutex::new(None)),
            order: AUDIO_CLIENT_ORDER.to_vec(),
            prefetched: Prefetch::new(PREFETCH_TTL, PREFETCH_CAPACITY),
            proxy_route: None,
            direct: RouteSession::new(),
            health: crate::health::shared(),
            pool: crate::pool::shared(),
        }
    }

    /// Another proxy pool than the process-wide one ([`crate::pool::shared`]; tests).
    pub fn with_proxy_pool(mut self, pool: Arc<crate::pool::ProxyPool>) -> Self {
        self.pool = pool;
        self
    }

    /// The proxy pool audio urls fall back to last.
    pub fn proxy_pool(&self) -> &Arc<crate::pool::ProxyPool> {
        &self.pool
    }

    /// For tests: count into `health` instead of the process-wide counters.
    #[doc(hidden)]
    pub fn with_health(mut self, health: Arc<crate::health::Health>) -> Self {
        self.health = health;
        self
    }

    /// What this client's counters say (the process-wide ones: [`crate::health::health`]).
    pub fn health(&self) -> crate::health::HealthSnapshot {
        self.health.snapshot()
    }

    /// Change the client order (testing: to force the fallback path).
    pub fn with_client_order(mut self, order: Vec<Client>) -> Self {
        if !order.is_empty() {
            self.order = order;
        }
        self
    }

    /// `youtube_proxy`: audio urls are resolved directly first; when YouTube refuses the direct
    /// address (the probe's 403, a bot check, a 429) the resolve is repeated through `proxy`,
    /// and for a while ([`HoldTimes`]) audio urls go through the proxy without trying direct.
    /// Search, playlists and track info stay direct.
    pub fn with_youtube_proxy(mut self, proxy: crate::outbound::Proxy) -> Result<Self, String> {
        let http = Http::youtube_proxy(proxy)?;
        self.proxy_route = Some(ProxyRoute {
            it: self.it.with_http(http),
            hold: Default::default(),
            times: HoldTimes::default(),
            session: RouteSession {
                interval: self.direct.interval,
                queue_wait: self.direct.queue_wait,
                ..RouteSession::new()
            },
        });
        Ok(self)
    }

    /// How long direct is held after a refusal (tests: short holds). Needs `youtube_proxy`.
    pub fn with_hold_times(mut self, times: HoldTimes) -> Self {
        if let Some(r) = &mut self.proxy_route {
            r.times = times;
        }
        self
    }

    /// For tests: InnerTube requests of both routes go to `origin` ([`InnerTube::with_origin`]).
    #[doc(hidden)]
    pub fn with_innertube_origin(mut self, origin: &str) -> Self {
        self.it = self.it.with_origin(origin);
        if let Some(r) = &mut self.proxy_route {
            r.it = r.it.clone().with_origin(origin);
        }
        self
    }

    pub fn innertube(&self) -> &InnerTube {
        &self.it
    }

    pub fn auth(&self) -> &Arc<crate::auth::YtAuth> {
        self.it.auth()
    }

    fn effective_order(&self) -> Vec<Client> {
        let mut v = self.order.clone();
        let auth = self.it.auth();
        if auth.has_token(crate::auth::OAuthKind::AndroidVr) && !v.contains(&Client::AndroidVrOauth)
        {
            v.push(Client::AndroidVrOauth);
        }
        if auth.has_token(crate::auth::OAuthKind::Tv) && !v.contains(&Client::TvOauth) {
            v.push(Client::TvOauth);
        }
        v
    }

    /// The InnerTube client of the `youtube_proxy` route, if there is one.
    pub fn proxy_innertube(&self) -> Option<&InnerTube> {
        self.proxy_route.as_ref().map(|r| &r.it)
    }

    /// The current hold of the direct route, while it runs ([`HoldTimes`]).
    pub fn direct_hold(&self) -> Option<Duration> {
        let r = self.proxy_route.as_ref()?;
        let h = r.lock();
        h.until.filter(|u| Instant::now() < *u).and(h.last)
    }

    /// The length of the last hold, running or over (`None` once direct worked again).
    #[doc(hidden)]
    pub fn last_direct_hold(&self) -> Option<Duration> {
        self.proxy_route.as_ref()?.lock().last
    }

    /// For tests: the running hold is over now (its length is kept, as when it runs out).
    #[doc(hidden)]
    pub fn end_direct_hold(&self) {
        if let Some(r) = &self.proxy_route {
            r.lock().until = None;
        }
    }

    /// `route` for logs: only with `youtube_proxy` or on a pool proxy (otherwise the logs stay
    /// as they were).
    pub fn route_label(&self, route: YtRoute) -> Option<&'static str> {
        match route {
            YtRoute::Pool(_) => Some(route.name()),
            _ => self.proxy_route.as_ref().map(|_| route.name()),
        }
    }

    /// Least time between two renewals of a route's visitor id after YouTube refused it
    /// (default [`SESSION_RENEWAL_INTERVAL`]; tests: shorter). Both routes.
    pub fn with_session_renewal(mut self, interval: Duration) -> Self {
        self.direct.interval = interval;
        if let Some(r) = &mut self.proxy_route {
            r.session.interval = interval;
        }
        self
    }

    /// Longest a resolve waits for its turn on a route (default [`RESOLVE_QUEUE_WAIT`]; tests:
    /// shorter). Both routes.
    pub fn with_resolve_queue_wait(mut self, wait: Duration) -> Self {
        self.direct.queue_wait = wait;
        if let Some(r) = &mut self.proxy_route {
            r.session.queue_wait = wait;
        }
        self
    }

    /// For tests: the wait between two session renewals is over now (both routes).
    #[doc(hidden)]
    pub fn end_session_renewal_wait(&self) {
        for s in std::iter::once(&self.direct).chain(self.proxy_route.as_ref().map(|r| &r.session))
        {
            *s.renewed.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    /// The resolve side of a pool proxy's clients, made on its first use: an InnerTube client
    /// with a visitor id of its own and the same settings as the direct route's.
    fn pool_resolver<'a>(
        &self,
        c: &'a crate::pool::PoolClient,
    ) -> Result<&'a crate::pool::Resolver, String> {
        c.resolver(|proxy| {
            Ok(crate::pool::Resolver {
                it: self.it.with_http(Http::youtube_pool(proxy.clone())?),
                session: RouteSession {
                    interval: self.direct.interval,
                    queue_wait: self.direct.queue_wait,
                    ..RouteSession::new()
                },
            })
        })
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
                    fetch_head(&u, &yt.pool);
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
    /// clients are tried in `AUDIO_CLIENT_ORDER`, WebM/Opus preferred. With `youtube_proxy`
    /// ([`YouTube::with_youtube_proxy`]) direct comes first, the proxy when direct is refused.
    pub async fn resolve_audio_url(&self, video: &str) -> Result<AudioUrl, String> {
        let r = self.resolve_routes(video).await;
        match &r {
            Ok(u) => self.health.resolved(u.route, u.client),
            Err(_) => self.health.failed(),
        }
        r
    }

    /// [`YouTube::resolve_audio_url`] without the counting: direct and `youtube_proxy`, then
    /// the proxy pool when they were refused ([`crate::pool`]).
    async fn resolve_routes(&self, video: &str) -> Result<AudioUrl, String> {
        let earlier = match self.resolve_earlier(video).await {
            Ok(u) => return Ok(u),
            Err(e) => e,
        };
        if !earlier.pool_may_help() || !self.pool.is_active() {
            return Err(earlier.text);
        }
        // Every pool proxy resting: the pool is skipped.
        let picks = self.pool.picks(crate::pool::PICKS_PER_RESOLVE);
        if picks.is_empty() {
            return Err(earlier.text);
        }
        let mut failed = Vec::new();
        for id in picks {
            let route = YtRoute::Pool(id);
            self.pool.tried(id);
            let f = match self.resolve_on(route, video).await {
                Ok(u) => {
                    self.pool.record(id, crate::pool::Outcome::Ok);
                    return Ok(u);
                }
                Err(f) => f,
            };
            self.log_failure(route, video, &f);
            // A busy queue or a proxy that left the list says nothing about the proxy.
            let about_the_video = f.about_the_video();
            if f.proxy_down {
                self.pool.record(id, crate::pool::Outcome::Unreachable);
            } else if f.refused {
                self.pool.record(id, crate::pool::Outcome::Refused);
            }
            failed.push((id, f));
            // YouTube answered about the video through the pool too: another proxy would not
            // change that.
            if about_the_video {
                break;
            }
        }
        Err(pool_failed(&earlier, &failed))
    }

    /// Direct and `youtube_proxy` as before the pool existed (same logs, holds and errors).
    async fn resolve_earlier(&self, video: &str) -> Result<AudioUrl, Earlier> {
        let Some(pr) = &self.proxy_route else {
            return self.resolve_on(YtRoute::Direct, video).await.map_err(|f| {
                if !f.busy {
                    let errors = &f.errors;
                    warn!(video, ?errors, "no client gave an audio url");
                }
                Earlier::one("direct", f)
            });
        };
        if pr.direct_held() {
            let proxy = match self.resolve_on(YtRoute::Proxy, video).await {
                Ok(u) => return Ok(u),
                Err(p) => p,
            };
            self.log_failure(YtRoute::Proxy, video, &proxy);
            if !proxy.proxy_down {
                return Err(Earlier::one("through youtube_proxy", proxy));
            }
            // A dead proxy is never worse than none: direct is tried too.
            warn!("youtube_proxy cannot be reached: trying the direct address");
            return match self.resolve_on(YtRoute::Direct, video).await {
                Ok(u) => {
                    pr.direct_worked();
                    Ok(u)
                }
                Err(d) => {
                    self.log_failure(YtRoute::Direct, video, &d);
                    Err(Earlier {
                        text: both_failed(&d, &proxy),
                        failures: vec![("direct", d), ("through youtube_proxy", proxy)],
                    })
                }
            };
        }
        let direct = match self.resolve_on(YtRoute::Direct, video).await {
            Ok(u) => {
                pr.direct_worked();
                return Ok(u);
            }
            Err(d) => d,
        };
        self.log_failure(YtRoute::Direct, video, &direct);
        if !direct.refused && !direct.busy {
            // About the video (private, age-restricted, removed, …): the proxy would get the same.
            return Err(Earlier::one("direct", direct));
        }
        // A direct queue that stayed full (a burst of refused passes ahead of this one) is no
        // reason to fail while a second route stands by: the proxy is asked, without a hold.
        if direct.refused && pr.direct_refused() {
            self.health.hold();
        }
        match self.resolve_on(YtRoute::Proxy, video).await {
            Ok(u) => Ok(u),
            Err(p) => {
                self.log_failure(YtRoute::Proxy, video, &p);
                if p.proxy_down {
                    warn!("youtube_proxy cannot be reached");
                }
                Err(Earlier {
                    text: both_failed(&direct, &p),
                    failures: vec![("direct", direct), ("through youtube_proxy", p)],
                })
            }
        }
    }

    /// (A pass that did not get its turn was logged when it gave up waiting.)
    fn log_failure(&self, route: YtRoute, video: &str, f: &RouteFailure) {
        if f.busy {
            return;
        }
        let errors = &f.errors;
        warn!(
            video,
            route = route.name(),
            pool_id = route.pool_id(),
            ?errors,
            "no client gave an audio url"
        );
    }

    /// At most [`RESOLVES_PER_ROUTE`] passes of one route run at once. A pass that YouTube
    /// refused renews the route's visitor id (at most once per interval). A pass that does not
    /// get its turn within [`RESOLVE_QUEUE_WAIT`] fails as busy, without asking YouTube.
    async fn resolve_on(&self, route: YtRoute, video: &str) -> Result<AudioUrl, RouteFailure> {
        match (route, &self.proxy_route) {
            (YtRoute::Pool(id), _) => {
                // Held until the pass is over: not evicted meanwhile.
                let Some(c) = self.pool.client(id) else {
                    return Err(RouteFailure::local("pool proxy left the pool".into()));
                };
                let r = self
                    .pool_resolver(&c)
                    .map_err(|e| RouteFailure::local(format!("pool proxy: {e}")))?;
                self.resolve_with(route, &r.it, &r.session, video).await
            }
            (YtRoute::Proxy, Some(p)) => self.resolve_with(route, &p.it, &p.session, video).await,
            // (`Proxy` without `youtube_proxy` is never asked for.)
            _ => {
                self.resolve_with(YtRoute::Direct, &self.it, &self.direct, video)
                    .await
            }
        }
    }

    /// [`YouTube::resolve_on`] over the client and session of `route`.
    async fn resolve_with(
        &self,
        route: YtRoute,
        it: &InnerTube,
        session: &RouteSession,
        video: &str,
    ) -> Result<AudioUrl, RouteFailure> {
        // One permit per pass: a resolve holds none while it waits for another route or a
        // refresh, so nothing waits on itself.
        let _permit = match session.turn().await {
            Ok(p) => p,
            Err(f) => {
                if f.busy {
                    self.health.queue_timeout();
                    warn!(
                        route = self.route_label(route),
                        "an audio url resolve waited too long for its turn"
                    );
                }
                return Err(f);
            }
        };
        let r = self.resolve_pass(route, it, video).await;
        if let Err(f) = &r
            && f.refused
            && session.renewal_due()
        {
            it.forget_visitor();
            self.health.renewal();
            info!(
                route = self.route_label(route),
                "YouTube refused this session: a new visitor id is taken"
            );
        }
        r
    }

    /// One try of every client over one route (`it`: that route's client).
    async fn resolve_pass(
        &self,
        route: YtRoute,
        it: &InnerTube,
        video: &str,
    ) -> Result<AudioUrl, RouteFailure> {
        let failures_before = it.http().proxy_failures();
        // On a pool proxy, a failure below HTTP (connection, tunnel, TLS, timeout, a connection
        // closed before YouTube answered) counts as the proxy not reaching YouTube: it is not an
        // answer about the video.
        let pool = matches!(route, YtRoute::Pool(_));
        let mut transport = false;
        let proxy_down =
            |transport: bool| transport || it.http().proxy_failures() != failures_before;
        let mut errors = Vec::new();
        let mut refused = false;
        if let Err(e) = it.ensure_visitor().await {
            transport |= pool && is_transport_error(&e);
            warn!(pool_id = route.pool_id(), "could not get a visitor id: {e}");
        }
        for client in self.effective_order() {
            // The proxy could not be reached: the other clients would wait for it too.
            if proxy_down(transport) {
                errors.push(match route {
                    YtRoute::Pool(_) => "pool proxy cannot be reached".into(),
                    _ => "youtube_proxy cannot be reached".into(),
                });
                break;
            }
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
            let c = match it.player(client, video, script.as_ref().map(|b| b.1)).await {
                Ok(c) => c,
                Err(e) => {
                    refused |= refuses_the_address(&e);
                    transport |= pool && is_transport_error(&e);
                    errors.push(e);
                    continue;
                }
            };
            if c.status != "OK" {
                let reason = c.reason.unwrap_or_default();
                refused |= refuses_the_address(&reason);
                errors.push(format!("{}: {} {}", client.name(), c.status, reason));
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
                    route,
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
            if let Err((e, refusal)) = Self::probe(it.http(), &url, client, format).await {
                refused |= refusal;
                transport |= pool && is_transport_error(&e);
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
                route = self.route_label(route),
                "audio url found"
            );
            return Ok(AudioUrl {
                url,
                client,
                format: format.clone(),
                track: Track::from_video(v),
                loudness_db,
                live: false,
                route,
            });
        }
        Err(RouteFailure {
            errors,
            refused,
            proxy_down: proxy_down(transport),
            busy: false,
            local: false,
        })
    }

    /// Asks for a range near the end of the url, over `http` (the route that resolved it). The
    /// error says whether the answer refuses the address (403 or 429).
    async fn probe(
        http: &Http,
        url: &str,
        client: Client,
        format: &Format,
    ) -> Result<(), (String, bool)> {
        let start = probe_start(format);
        let range = format!("bytes={start}-{}", start + PROBE_BYTES - 1);
        let c = http
            .get(
                url,
                &[("range", &range), ("user-agent", client.user_agent())],
            )
            .await
            .map_err(|e| (e, false))?;
        if c.status.as_u16() == 206 {
            Ok(())
        } else {
            Err((
                format!("url does not stream (HTTP {} near the end)", c.status),
                matches!(c.status.as_u16(), 403 | 429),
            ))
        }
    }

    /// Video info only (without resolving the url; ANDROID_VR is enough).
    /// Track info of one video. Tries the audio clients in order (VISIONOS first): a single
    /// client was fragile, ANDROID_VR sometimes answers LOGIN_REQUIRED ("confirm you're not a
    /// bot") for a while (seen 07.11.2026 while VISIONOS kept working).
    pub async fn video(&self, video: &str) -> Result<Track, String> {
        let mut errors = Vec::new();
        for client in self.effective_order() {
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
/// ([`crate::download::Downloader::fetch_head`]); once per url. Over the route that resolved it
/// (a pool proxy of `pool`).
fn fetch_head(u: &AudioUrl, pool: &Arc<crate::pool::ProxyPool>) {
    if !u.live
        && let Ok(d) = crate::download::shared()
    {
        d.with_proxy_pool(pool.clone())
            .with_user_agent(u.client.user_agent())
            .on_route(crate::outbound::RouteCell::new(u.route))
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
        assert!(bot.cause.contains("`proxy`"));
        assert!(bot.cause.contains("get-oauth-token tv"));
        assert!(bot.cause.contains("`youtube_cookies`"));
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
