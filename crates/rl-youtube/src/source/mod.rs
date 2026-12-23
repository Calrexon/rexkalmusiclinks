//! Source that yields an audio file on the network as 20 ms Opus frames: ranged download →
//! parsing → read-ahead buffer (channel). Four containers: WebM/Opus (frames pass through as they
//! are), MP4/AAC (YouTube itag 18), HLS with fMP4/AAC segments (SoundCloud) and plain MP3
//! (Bandcamp); and live HLS with MPEG-TS/AAC segments (Twitch). AAC and MP3 are decoded →
//! 48 kHz → Opus encoded on tokio's blocking pool.
//! Runs in a separate tokio task; the producer asks with `try_event` **without waiting** (the
//! network never makes the send path wait). Endless internet radio is held back until a few
//! seconds are queued ([`LIVE_PREROLL`]).
//!
//! Seeking: a new source is opened (`open` gets the previous `Info` and the target). If the info
//! has cues, reading starts from that cluster; if the Cues are at the end of the file, that range
//! is downloaded first; with no cues at all, from the first cluster; frames before the target
//! are dropped.
//!
//! Each container's read loop has its own module (`webm`, `mp4_file`, `ogg`, `flac`, `wav`,
//! `adts`, `mp3_file`, `hls_vod`, `live`); the decoders that re-encode to Opus are in `transcode`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use hyper::Uri;
use rl_media::adts::AdtsReader;
use rl_media::encode::{AacToOpus, Mp3ToOpus, PcmToOpus};
use rl_media::fmp4::{self, FragInit};
use rl_media::mp3::{self, FrameReader, Xing};
use rl_media::mp4::{self, MoovLocation, Mp4Info, SampleSplitter};
use rl_media::ogg::{OggReader, packet_samples};
use rl_media::ts::TsDemuxer;
use rl_media::webm::{Info, Parser};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::download::{DownloadStream, Downloader};
use crate::hls::{self, MediaPlaylist};

mod adts;
mod flac;
mod hls_vod;
mod live;
mod mp3_file;
mod mp4_file;
mod ogg;
#[cfg(test)]
mod tests;
mod transcode;
mod wav;
mod webm;

pub(crate) use self::live::live_media_url;
pub use self::ogg::VorbisHead;
#[cfg(test)]
pub(crate) use self::ogg::{OggTimeline, ogg_length_ms};
pub(crate) use self::ogg::{ogg_tail_length, vorbis_start};
use self::{
    adts::*, flac::*, hls_vod::*, live::*, mp3_file::*, mp4_file::*, ogg::*, transcode::*, wav::*,
    webm::*,
};

/// Most frames waiting in the read-ahead (250 × 20 ms = 5 s).
pub const READ_AHEAD: usize = 250;
/// Frames an endless internet radio stream (a live downloader with ADTS, MP3, Ogg Opus or Ogg
/// Vorbis) gathers before the first one is handed out (150 × 20 ms = 3 s), and again after the
/// read-ahead ran completely dry. A radio is sent in real time, so without this the read-ahead
/// holds next to nothing and every short delivery stall or reconnect is heard; with it playback
/// runs this far behind live and the stall is covered. A station that sends a few seconds at
/// once on connect fills it at once. See [`LIVE_PREROLL_MAX_WAIT`].
pub const LIVE_PREROLL: usize = 150;
/// The pre-roll gate ([`LIVE_PREROLL`]) opens after this long even if it is not full (a station
/// slower than real time, a slow connect), and at once when the source has ended (a short file
/// sent without a length).
pub const LIVE_PREROLL_MAX_WAIT: Duration = Duration::from_secs(5);
// The pre-roll must fit in the read-ahead with room for the decoders' batches.
const _: () = assert!(LIVE_PREROLL + 4 * AAC_BATCH <= READ_AHEAD);
/// Most bytes downloaded for Cues at the end of the file.
const MAX_CUES_BYTES: u64 = 4 * 1024 * 1024;

/// Function that resolves the url again (YouTube urls expire after a few hours; 403).
pub type Refresher =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// Url of the file being played: its current value and (if any) its refresher. All openings of
/// the same track (including seeks) share it; when one refreshes, the others use the new url.
pub struct StreamUrl {
    current: Mutex<Uri>,
    refresher: Option<Refresher>,
}

impl StreamUrl {
    /// Url that does not expire (local file, plain HTTP).
    pub fn fixed(u: Uri) -> Arc<Self> {
        Arc::new(StreamUrl {
            current: Mutex::new(u),
            refresher: None,
        })
    }

    /// Url resolved again with `refresher` when it stops working ([`Recovery`]). The new url
    /// must point to the same file (the same format): the download continues from the same byte.
    pub fn refreshable(u: Uri, refresher: Refresher) -> Arc<Self> {
        Arc::new(StreamUrl {
            current: Mutex::new(u),
            refresher: Some(refresher),
        })
    }

    pub fn current(&self) -> Uri {
        self.current
            .lock()
            .map(|u| u.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn can_refresh(&self) -> bool {
        self.refresher.is_some()
    }

    /// `old` is invalid: the new one. If someone else already refreshed, returns that.
    async fn refresh(&self, old: &Uri) -> Result<Uri, String> {
        let current = self.current();
        if &current != old {
            return Ok(current);
        }
        let f = self.refresher.as_ref().ok_or("url cannot be refreshed")?;
        let new: Uri = f()
            .await?
            .parse()
            .map_err(|e| format!("refreshed url is invalid: {e}"))?;
        if let Ok(mut m) = self.current.lock() {
            *m = new.clone();
        }
        info!("audio url resolved again");
        Ok(new)
    }
}

fn is_forbidden(e: &str) -> bool {
    e.contains("403")
}

/// Why a download stopped for good, when resolving the url again may let it go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// 403: the url expired (YouTube urls live a few hours).
    Expired,
    /// 404 / 410: the url points nowhere any more.
    Gone,
    /// Anything else after the downloader's own retries ran out: a network outage, 5xx, 429,
    /// an unexpected status. A fresh url may lead to another server.
    Failed,
}

impl Recovery {
    pub fn of(e: &str) -> Recovery {
        if is_forbidden(e) {
            Recovery::Expired
        } else if e.contains("404") || e.contains("410") {
            Recovery::Gone
        } else {
            Recovery::Failed
        }
    }

    pub const ALL: [Recovery; 3] = [Recovery::Expired, Recovery::Gone, Recovery::Failed];

    pub fn name(self) -> &'static str {
        match self {
            Recovery::Expired => "expired",
            Recovery::Gone => "gone",
            Recovery::Failed => "failed",
        }
    }

    /// Wait before resolving again (`attempt` from 1): none for an expired url, which is
    /// routine; a little for the others, so a short outage can pass.
    fn wait(self, attempt: u32) -> Duration {
        match self {
            Recovery::Expired => Duration::ZERO,
            Recovery::Gone => Duration::from_millis(500),
            Recovery::Failed => Duration::from_secs(u64::from(attempt)),
        }
    }
}

/// Urls resolved again mid-stream, by [`Recovery`] (since start, for `/metrics`).
static RECOVERIES: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// How many times a url was resolved again mid-stream and the download went on, by reason.
pub fn recoveries() -> [(Recovery, u64); 3] {
    Recovery::ALL.map(|r| (r, RECOVERIES[r as usize].load(Ordering::Relaxed)))
}

/// Consecutive url resolutions without new data before giving up.
const MAX_RECOVERIES_IN_A_ROW: u32 = 2;
/// At most this many in one opening (a url that keeps breaking).
const MAX_RECOVERIES: u32 = 5;

/// Stream that resolves the url again when it stops working (403, 404/410, or a failure after
/// the downloader's retries) and continues from the byte where it stopped.
struct RefreshingStream<'a> {
    downloader: &'a Downloader,
    url: Arc<StreamUrl>,
    uri: Uri,
    pos: u64,
    size: Option<u64>,
    stream: DownloadStream,
    /// Consecutive refreshes without progress (so it does not loop if the new url also fails).
    refreshes: u32,
    /// Refreshes in this opening.
    total_refreshes: u32,
}

impl<'a> RefreshingStream<'a> {
    fn open(downloader: &'a Downloader, url: Arc<StreamUrl>, pos: u64, size: Option<u64>) -> Self {
        let uri = url.current();
        let stream = downloader.stream_sized(uri.clone(), pos, size);
        RefreshingStream {
            downloader,
            url,
            uri,
            pos,
            size,
            stream,
            refreshes: 0,
            total_refreshes: 0,
        }
    }

    /// File size (given, or from the first response).
    fn total(&self) -> Option<u64> {
        self.size.or_else(|| self.stream.total())
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, String> {
        loop {
            match self.stream.next_chunk().await {
                Some(Ok(b)) => {
                    self.pos += b.len() as u64;
                    self.refreshes = 0;
                    return Ok(Some(b));
                }
                None => return Ok(None),
                Some(Err(e)) => {
                    let e = e.to_string();
                    if !self.url.can_refresh()
                        || self.refreshes >= MAX_RECOVERIES_IN_A_ROW
                        || self.total_refreshes >= MAX_RECOVERIES
                    {
                        return Err(e);
                    }
                    let why = Recovery::of(&e);
                    self.refreshes += 1;
                    self.total_refreshes += 1;
                    let wait = why.wait(self.refreshes);
                    warn!(pos = self.pos, %e, reason = why.name(), ?wait, "download stopped, resolving the url again");
                    tokio::time::sleep(wait).await;
                    self.uri = self.url.refresh(&self.uri).await?;
                    RECOVERIES[why as usize].fetch_add(1, Ordering::Relaxed);
                    self.stream =
                        self.downloader
                            .stream_sized(self.uri.clone(), self.pos, self.size);
                }
            }
        }
    }
}

/// A single closed range; on 403 / 404 / 410 the url is refreshed once.
async fn fetch_range(
    downloader: &Downloader,
    url: &StreamUrl,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, String> {
    let uri = url.current();
    match downloader.range(uri.clone(), start, end).await {
        Err(e) if Recovery::of(&e.to_string()) != Recovery::Failed && url.can_refresh() => {
            let new = url.refresh(&uri).await?;
            RECOVERIES[Recovery::of(&e.to_string()) as usize].fetch_add(1, Ordering::Relaxed);
            downloader
                .range(new, start, end)
                .await
                .map_err(|e| e.to_string())
        }
        r => r.map_err(|e| e.to_string()),
    }
}

/// Container type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Webm,
    Mp4,
    /// HLS media playlist (the url) with fMP4 AAC segments.
    Hls,
    /// A plain MPEG-1 Layer III file.
    Mp3,
    /// A live HLS stream (master or media playlist url) with MPEG-TS AAC segments.
    Live,
    /// Bare AAC in ADTS frames (`.aac` files, internet radio).
    Adts,
    /// Ogg Opus (`.opus`/`.ogg` files, internet radio).
    Ogg,
    /// WAV with PCM samples.
    Wav,
    /// Native FLAC.
    Flac,
    /// Ogg Vorbis (files, internet radio).
    Vorbis,
}

/// The header read in one opening; given back when seeking.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceInfo {
    Webm(Info),
    Mp4(Arc<Mp4Info>),
    Hls(Arc<HlsInfo>),
    Mp3(Arc<Mp3Info>),
    Live(Arc<LiveInfo>),
    Wav(rl_media::wav::WavFormat),
    Flac(Arc<rl_media::flac::FlacHeader>),
    Vorbis(Arc<VorbisHead>),
}

impl SourceInfo {
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            SourceInfo::Webm(b) => b.duration_ms(),
            SourceInfo::Mp4(b) => Some(b.duration_ms()),
            SourceInfo::Hls(b) => Some(b.segment_ms.iter().sum()),
            SourceInfo::Mp3(b) => b.duration_ms(),
            SourceInfo::Live(_) => None,
            SourceInfo::Wav(f) => f.duration_ms(),
            SourceInfo::Flac(h) => h.duration_ms(),
            SourceInfo::Vorbis(h) => h.total_ms,
        }
    }

    /// Number of seek points (WebM Cues; in MP4 every sample is a point; HLS: segments).
    pub fn seek_points(&self) -> usize {
        match self {
            SourceInfo::Webm(b) => b.cues.len(),
            SourceInfo::Mp4(b) => b.samples.len(),
            SourceInfo::Hls(b) => b.segment_ms.len(),
            SourceInfo::Mp3(b) => b
                .xing
                .as_ref()
                .and_then(|x| x.toc.as_ref())
                .map_or(0, |t| t.len()),
            SourceInfo::Live(_) => 0,
            // Any frame is a seek point.
            SourceInfo::Wav(_) => 1,
            SourceInfo::Flac(h) => h.seek_table.len(),
            SourceInfo::Vorbis(h) => usize::from(h.total_ms.is_some()),
        }
    }
}

/// A live stream: no duration, no seeking.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveInfo {
    pub sample_rate: u32,
}

/// MP3 file header: what seeking needs (CBR position from the bit rate, or the Xing table).
#[derive(Debug, Clone, PartialEq)]
pub struct Mp3Info {
    pub sample_rate: u32,
    pub bitrate: u32,
    /// Position of the first audio frame (after ID3v2 and the Xing / Info frame).
    pub audio_start: u64,
    /// File size, if known.
    pub size: Option<u64>,
    pub xing: Option<Xing>,
}

/// Frames decoded before the target after a seek (they fill the bit reservoir and the
/// filterbank; their output is dropped).
const MP3_WARMUP_FRAMES: u64 = 3;

impl Mp3Info {
    fn frame_ms(&self) -> f64 {
        mp3::FRAME_SAMPLES as f64 * 1000.0 / f64::from(self.sample_rate.max(1))
    }

    pub fn duration_ms(&self) -> Option<u64> {
        if let Some(n) = self.xing.as_ref().and_then(|x| x.frames) {
            return Some((f64::from(n) * self.frame_ms()) as u64);
        }
        let bytes = self.size?.checked_sub(self.audio_start)?;
        Some(bytes * 8 * 1000 / u64::from(self.bitrate.max(1)))
    }

    /// Time of the frame starting at byte `pos` (inverse of [`Self::seek`]): CBR from the bit
    /// rate, VBR from the Xing table. Whole frames, so the timeline stays on frame boundaries.
    fn time_at(&self, pos: u64) -> u64 {
        let frame_ms = self.frame_ms();
        let offset = pos.saturating_sub(self.audio_start) as f64;
        let toc = self
            .xing
            .as_ref()
            .and_then(|x| Some((x.toc.as_ref()?, x.bytes?)));
        let index = match (toc, self.duration_ms()) {
            (Some((toc, bytes)), Some(duration)) if bytes > 0 && toc.len() == 100 => {
                let at = offset / f64::from(bytes) * 256.0;
                let mut percent = 100.0;
                for i in 0..100 {
                    let a = f64::from(toc[i]);
                    let b = if i < 99 { f64::from(toc[i + 1]) } else { 256.0 };
                    if at < b || i == 99 {
                        let frac = if b > a {
                            ((at - a) / (b - a)).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        percent = i as f64 + frac;
                        break;
                    }
                }
                (percent / 100.0 * duration as f64 / frame_ms).round()
            }
            _ => (offset * f64::from(self.sample_rate.max(1))
                / (144.0 * f64::from(self.bitrate.max(1))))
            .round(),
        };
        (index * frame_ms) as u64
    }

    /// Where to start reading for `target_ms` (a few frames before it): the byte position.
    fn seek(&self, target_ms: u64) -> u64 {
        let frame_ms = self.frame_ms();
        let index = ((target_ms as f64 / frame_ms) as u64).saturating_sub(MP3_WARMUP_FRAMES);
        let start_ms = (index as f64 * frame_ms) as u64;
        let toc = self
            .xing
            .as_ref()
            .and_then(|x| Some((x.toc.as_ref()?, x.bytes?)));
        let offset = match (toc, self.duration_ms()) {
            (Some((toc, bytes)), Some(duration)) if duration > 0 && toc.len() == 100 => {
                let percent = (start_ms as f64 * 100.0 / duration as f64).clamp(0.0, 99.999);
                let i = percent as usize;
                let a = f64::from(toc[i]);
                let b = if i < 99 { f64::from(toc[i + 1]) } else { 256.0 };
                let at = a + (b - a) * (percent - i as f64);
                (at / 256.0 * f64::from(bytes)) as u64
            }
            _ => {
                (index as f64 * 144.0 * f64::from(self.bitrate)
                    / f64::from(self.sample_rate.max(1))) as u64
            }
        };
        self.audio_start + offset
    }
}

/// HLS stream header: the init segment's audio track and the segment durations. No segment urls:
/// they are signed and expire, so every opening (seek) reads the playlist again.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsInfo {
    pub init: FragInit,
    pub segment_ms: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SourceEvent {
    /// Header read: once per opening before the first frame, and again later when more is
    /// known (an Ogg Vorbis file's length, read while it plays). The latest one counts.
    Info(Box<SourceInfo>),
    /// An Opus frame and its media time (ms).
    Frame {
        data: Vec<u8>,
        time_ms: u64,
    },
    Finished,
    Error(String),
}

pub struct NetworkSource {
    receiver: mpsc::Receiver<SourceEvent>,
    task: JoinHandle<()>,
    /// Endless internet radio only ([`LIVE_PREROLL`]); `None` for everything else.
    gate: Option<PrerollGate>,
}

/// Holds back an endless radio stream's events until [`LIVE_PREROLL`] frames are queued, for
/// at most [`LIVE_PREROLL_MAX_WAIT`] or until the source has ended. `Info` is held too: tokio's
/// channel cannot be peeked, and the player needs the header only together with the audio.
///
/// It closes again only after a complete underrun: the queue found empty while the source still
/// runs, after at least `LIVE_PREROLL` frames were handed out since it last opened. With a full
/// pre-roll the queue cannot run dry before that anyway (it held that many), so the count only
/// matters when the gate opened on the time limit with a thin queue: then the decoders'
/// batches (16 frames) empty the queue between them, and closing on that would play a fraction
/// of a second and go silent again. Such a stream plays as it comes, as it did before the gate,
/// until a pre-roll's worth has gone out; if its queue is still thin then, the next batch gap
/// closes the gate and the pre-roll is gathered (about 3 s of silence, after about 3 s of
/// audio). This happens after a time-limit opening with less than a batch queued: a connect
/// slower than about 4.7 s, or a dropout whose audio comes back more than about 4.7 s after
/// the queue ran dry. A gap the gate adds is never longer than `LIVE_PREROLL_MAX_WAIT`.
#[derive(Debug)]
struct PrerollGate {
    /// Closed since this instant; `None` when open.
    closed_since: Option<std::time::Instant>,
    /// Frames handed out since the gate last opened.
    given: usize,
}

impl PrerollGate {
    fn closed(now: std::time::Instant) -> Self {
        PrerollGate {
            closed_since: Some(now),
            given: 0,
        }
    }

    /// While closed: opens it if `queued` frames fill the pre-roll, the source has `ended` or
    /// the wait is over. Whether it is open.
    fn try_open(&mut self, queued: usize, ended: bool, now: std::time::Instant) -> bool {
        let Some(since) = self.closed_since else {
            return true;
        };
        if queued >= LIVE_PREROLL
            || ended
            || now.saturating_duration_since(since) >= LIVE_PREROLL_MAX_WAIT
        {
            self.closed_since = None;
            self.given = 0;
            true
        } else {
            false
        }
    }

    /// The queue was found empty while the source still runs.
    fn ran_dry(&mut self, now: std::time::Instant) {
        if self.closed_since.is_none() && self.given >= LIVE_PREROLL {
            self.closed_since = Some(now);
        }
    }
}

impl Drop for NetworkSource {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl NetworkSource {
    /// Opens `url` to play from `target_ms`. `info`: the previously read header of the same url
    /// (when seeking; otherwise read from the start). `size`: the file size if known (so the
    /// first range does not go past the end of the file).
    pub fn open(
        downloader: Downloader,
        url: Arc<StreamUrl>,
        container: Container,
        target_ms: u64,
        info: Option<SourceInfo>,
        size: Option<u64>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(READ_AHEAD);
        let gate = (downloader.config().live
            && matches!(
                container,
                Container::Adts | Container::Mp3 | Container::Ogg | Container::Vorbis
            ))
        .then(|| PrerollGate::closed(std::time::Instant::now()));
        let task = tokio::spawn(async move {
            let s = match container {
                Container::Webm => {
                    let b = match info {
                        Some(SourceInfo::Webm(b)) => Some(b),
                        _ => None,
                    };
                    run_webm(&downloader, url, target_ms, b, size, &sender).await
                }
                Container::Mp4 => {
                    let b = match info {
                        Some(SourceInfo::Mp4(b)) => Some(b),
                        _ => None,
                    };
                    run_mp4(&downloader, url, target_ms, b, size, &sender).await
                }
                Container::Hls => {
                    let b = match info {
                        Some(SourceInfo::Hls(b)) => Some(b),
                        _ => None,
                    };
                    run_hls(&downloader, url, target_ms, b, &sender).await
                }
                Container::Mp3 => {
                    let b = match info {
                        Some(SourceInfo::Mp3(b)) => Some(b),
                        _ => None,
                    };
                    run_mp3(&downloader, url, target_ms, b, size, &sender).await
                }
                Container::Live => run_live(&downloader, url, target_ms, &sender).await,
                Container::Adts => run_adts(&downloader, url, target_ms, size, &sender).await,
                Container::Ogg => run_ogg(&downloader, url, target_ms, size, &sender).await,
                Container::Wav => {
                    let f = match info {
                        Some(SourceInfo::Wav(f)) => Some(f),
                        _ => None,
                    };
                    run_wav(&downloader, url, target_ms, f, size, &sender).await
                }
                Container::Vorbis => {
                    let h = match info {
                        Some(SourceInfo::Vorbis(h)) => Some(h),
                        _ => None,
                    };
                    run_vorbis(&downloader, url, target_ms, h, size, &sender).await
                }
                Container::Flac => {
                    let h = match info {
                        Some(SourceInfo::Flac(h)) => Some(h),
                        _ => None,
                    };
                    run_flac(&downloader, url, target_ms, h, size, &sender).await
                }
            };
            if let Err(e) = s {
                let _ = sender.send(SourceEvent::Error(e)).await;
            }
        });
        NetworkSource {
            receiver,
            task,
            gate,
        }
    }

    /// Next event without waiting; `None` = none yet (or an internet radio's pre-roll is still
    /// gathering, [`LIVE_PREROLL`]).
    pub fn try_event(&mut self) -> Option<SourceEvent> {
        let Some(gate) = self.gate.as_mut() else {
            return self.receiver.try_recv().ok();
        };
        if gate.closed_since.is_some()
            && !gate.try_open(
                self.receiver.len(),
                self.task.is_finished(),
                std::time::Instant::now(),
            )
        {
            return None;
        }
        match self.receiver.try_recv() {
            Ok(e) => {
                if matches!(e, SourceEvent::Frame { .. }) {
                    gate.given += 1;
                }
                Some(e)
            }
            Err(mpsc::error::TryRecvError::Empty) => {
                if !self.task.is_finished() {
                    gate.ran_dry(std::time::Instant::now());
                }
                None
            }
            Err(mpsc::error::TryRecvError::Disconnected) => None,
        }
    }

    /// Next event, waiting (for tests and tools). Not held by the pre-roll gate.
    pub async fn next_event(&mut self) -> Option<SourceEvent> {
        self.receiver.recv().await
    }

    /// Number of frames ready in the read-ahead (approximate); 0 while an internet radio's
    /// pre-roll is gathering.
    pub fn ready(&self) -> usize {
        match &self.gate {
            Some(g) if g.closed_since.is_some() => 0,
            _ => self.receiver.len(),
        }
    }

    /// Whether this source has the pre-roll gate (an endless internet radio stream).
    pub fn has_preroll(&self) -> bool {
        self.gate.is_some()
    }

    /// Whether the pre-roll gate is holding the stream back now.
    pub fn preroll_waiting(&self) -> bool {
        self.gate.as_ref().is_some_and(|g| g.closed_since.is_some())
    }
}

/// A whole (small) file: playlist, init or media segment.
pub(crate) async fn fetch_all(downloader: &Downloader, uri: Uri) -> Result<Vec<u8>, String> {
    let mut stream = downloader.stream(uri, 0);
    let mut v = Vec::new();
    while let Some(c) = stream.next_chunk().await {
        v.extend_from_slice(&c.map_err(|e| e.to_string())?);
        if v.len() > MAX_HLS_FILE {
            return Err("HLS file too large".into());
        }
    }
    Ok(v)
}

/// Limits concurrently running AAC jobs to the number of cores.
fn aac_workers() -> &'static tokio::sync::Semaphore {
    static S: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(4, |n| n.get()))
    })
}
