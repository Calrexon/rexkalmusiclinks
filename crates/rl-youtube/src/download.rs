//! Ranged download ([K]): 512 KiB chunks from an audio url with **closed-range** requests
//! (`Range: bytes=a-b`; googlevideo returns 403 for open-ended requests). If the connection drops
//! or no data arrives for a while, the request is repeated **from the byte where it stopped**;
//! after a given number of consecutive failures, an error.
//!
//! Chunk size: when the read-ahead is full the download waits. With one large request the
//! connection then sits idle in the middle of a response and googlevideo closes it after ~30 s
//! (seen live every ~32 s, each time after ~550 KB that fit in the buffers). 512 KiB chunks fit in
//! the buffers, so each request completes and nothing is left hanging; a 4-minute track still
//! needs about the same number of requests (~8).
//!
//! Seeking: the stream is dropped (the task stops when `DownloadStream` is dropped), a new stream
//! is opened from the new position. YouTube-specific parts (`range=` parameter, url expiry) in M6.
//!
//! Live streams (`Config::live`, internet radio): one open-ended request without a range; when it
//! breaks (an error or silence) the stream is asked for again (a radio has no "byte where it
//! stopped"). A clean end of the body ends it: a file sent without a length must not replay.
//!
//! User-given urls (`Config::public_only`): only public addresses are reached ([`crate::guard`]).
//!
//! Local files ([`Downloader::local`], Lavalink's `local` source): a downloader that reads
//! `file://localhost/…` urls ([`file_url`]) from one folder and nothing else; every other
//! downloader refuses `file://` (hyper has no such scheme). The rest of the pipeline (probing,
//! lengths, seeking, every container) is the same as for HTTP.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode, Uri, header};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;

use crate::guard::check_uri;
use crate::outbound::Connector;
use hyper_util::rt::TokioExecutor;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Number of bytes asked for in one request.
    pub chunk: u64,
    /// At most this many consecutive retries (without progress).
    pub retries: u32,
    /// If no data arrives for this long, the connection is dropped and the request repeated.
    pub idle_timeout: Duration,
    /// Wait before the first retry; doubled on every failure.
    pub initial_backoff: Duration,
    /// Least wait after a server said it is overloaded (HTTP 429 or 503): retrying it within
    /// a second only gets more of the same (a radio station answered six requests in 9 s with
    /// 429, 10.12.2026). Without `Retry-After` the wait is the larger of this and the normal one.
    pub busy_backoff: Duration,
    /// Most wait a 429/503 `Retry-After` may ask for (it is clamped to `busy_backoff..=this`):
    /// a player would rather give up than wait minutes for its audio.
    pub busy_backoff_max: Duration,
    /// Number of chunks waiting in the channel (backpressure). A chunk is at most
    /// [`READ_BUFFER`] in size. One is enough: the source keeps 5 s of frames ahead anyway.
    pub channel: usize,
    /// User-Agent of the requests (on googlevideo, the one of the client that gave the url).
    pub user_agent: &'static str,
    /// An endless stream (internet radio): no range requests; when the connection breaks the
    /// stream is opened again.
    pub live: bool,
    /// Only public addresses (urls given by users; see [`crate::guard`]). Fixed when the
    /// downloader is made ([`Downloader::new`]).
    pub public_only: bool,
    /// A fetch that may never be used (the head of a track played later,
    /// [`Downloader::fetch_head`]): failures are logged at debug level only. (A 429 still marks
    /// the address as failing.)
    pub speculative: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            chunk: CHUNK,
            retries: 5,
            idle_timeout: Duration::from_secs(10),
            initial_backoff: Duration::from_millis(250),
            busy_backoff: Duration::from_secs(2),
            busy_backoff_max: Duration::from_secs(5),
            channel: 1,
            user_agent: "rezaletlink/0.1",
            live: false,
            public_only: false,
            speculative: false,
        }
    }
}

/// Default request size (see the module docs).
pub const CHUNK: u64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadError(pub String);

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "download: {}", self.0)
    }
}

impl std::error::Error for DownloadError {}

/// Upper limit of hyper's per-connection read buffer (default ~400 KB). Every chunk in the channel
/// is a slice of this buffer, so it keeps the whole buffer alive; a large buffer meant MBs of
/// memory per player (load test: 4.4 → 1.0 MB, `docs/yuk-denemesi.md`). 16 KB with a one-chunk
/// channel: 1000 players 702 → 329 MB; real YouTube downloads still run ~2400× real time.
const READ_BUFFER: usize = 16 * 1024;

pub(crate) type HttpClient = Client<HttpsConnector<Connector>, Empty<Bytes>>;

#[derive(Clone)]
pub struct Downloader {
    client: HttpClient,
    /// The client of the `youtube_proxy` route ([`Downloader::with_youtube_proxy`]): its own
    /// connection pool.
    proxy_client: Option<HttpClient>,
    /// The route of the track this downloader is for ([`Downloader::on_route`]); `None`: direct.
    route: Option<crate::outbound::RouteCell>,
    /// The proxy pool a pool route's downloads go through ([`crate::pool`]).
    pool: Arc<crate::pool::ProxyPool>,
    config: Config,
    /// Reads local files under this folder (canonical) instead of the network.
    local_root: Option<Arc<std::path::PathBuf>>,
}

/// A download stream. The background task stops when it is dropped.
pub struct DownloadStream {
    receiver: mpsc::Receiver<Result<Bytes, DownloadError>>,
    total: Arc<AtomicU64>,
    headers: Arc<Mutex<Option<header::HeaderMap>>>,
    requests: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl DownloadStream {
    /// Next data; `None` = file finished.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, DownloadError>> {
        self.receiver.recv().await
    }

    /// Without waiting: `Ok(None)` no data yet, `Err(())` stream finished.
    #[allow(clippy::result_unit_err)]
    pub fn try_chunk(&mut self) -> Result<Option<Result<Bytes, DownloadError>>, ()> {
        match self.receiver.try_recv() {
            Ok(v) => Ok(Some(v)),
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(()),
        }
    }

    /// Headers of the first successful response (content type, `icy-name`, …).
    pub fn headers(&self) -> Option<header::HeaderMap> {
        self.headers.lock().ok().and_then(|h| h.clone())
    }

    /// Total size of the file (known after the first response).
    pub fn total(&self) -> Option<u64> {
        Some(self.total.load(Ordering::Relaxed)).filter(|&t| t > 0)
    }

    /// Number of HTTP requests made so far.
    pub fn request_count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }
}

impl Drop for DownloadStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `Content-Range: bytes a-b/total` → total.
fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit_once('/')?.1.trim().parse().ok()
}

impl fmt::Debug for Downloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Downloader")
            .field("config", &self.config)
            .finish()
    }
}

pub(crate) fn build_client(connector: Connector) -> Result<HttpClient, DownloadError> {
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(Arc::new(rustls::crypto::ring::default_provider()))
        .map_err(|e| DownloadError(format!("TLS config: {e}")))?
        .https_or_http()
        .enable_http1()
        .wrap_connector(connector);
    Ok(Client::builder(TokioExecutor::new())
        .http1_max_buf_size(READ_BUFFER)
        .build(https))
}

impl Downloader {
    pub fn new(config: Config) -> Result<Self, DownloadError> {
        Ok(Downloader {
            client: build_client(Connector::new(config.public_only))?,
            proxy_client: None,
            route: None,
            pool: crate::pool::shared(),
            config,
            local_root: None,
        })
    }

    /// Another proxy pool than the process-wide one ([`crate::pool::shared`]; tests).
    pub fn with_proxy_pool(mut self, pool: Arc<crate::pool::ProxyPool>) -> Self {
        self.pool = pool;
        self
    }

    /// Adds the client of the `youtube_proxy` route: YouTube tracks resolved through the proxy
    /// ([`Downloader::on_route`]) are downloaded through it, on a connection pool of their own.
    pub fn with_youtube_proxy(
        mut self,
        proxy: crate::outbound::Proxy,
    ) -> Result<Self, DownloadError> {
        let failures = Arc::new(AtomicU64::new(0));
        self.proxy_client = Some(build_client(Connector::youtube_proxy(
            self.config.public_only,
            proxy,
            failures,
        ))?);
        Ok(self)
    }

    /// The same downloader for one YouTube track: every request goes over the route in `route`
    /// (read at each opening, so a url resolved again over the other route is downloaded over
    /// it). Same connection pools.
    pub fn on_route(&self, route: crate::outbound::RouteCell) -> Self {
        Downloader {
            route: Some(route),
            ..self.clone()
        }
    }

    /// The client of the current route. The proxy route without a proxy client is an error, not
    /// a silent direct download (the url would not work from the direct address anyway).
    ///
    /// A pool route whose proxy left the pool (or the pool was switched off) fails with
    /// [`pool_proxy_gone`], which every stream handles like an expired url: the url is resolved
    /// again from the first route.
    /// On a pool route it also gives that proxy's clients: the stream checks before each
    /// request that the proxy is still in the pool.
    #[allow(clippy::type_complexity)]
    fn route_client(
        &self,
    ) -> Result<(HttpClient, Option<Arc<crate::pool::PoolClient>>), DownloadError> {
        use crate::outbound::YtRoute;
        let Some(cell) = &self.route else {
            return Ok((self.client.clone(), None));
        };
        match cell.get() {
            YtRoute::Direct => Ok((self.client.clone(), None)),
            YtRoute::Proxy => {
                self.proxy_client.clone().map(|c| (c, None)).ok_or_else(|| {
                    DownloadError("youtube_proxy is not set up for downloads".into())
                })
            }
            YtRoute::Pool(id) => {
                let client = match cell.pool_client(id) {
                    Some(c) => c,
                    None => {
                        let c = self.pool.client(id).ok_or_else(pool_proxy_gone)?;
                        cell.hold(c.clone());
                        c
                    }
                };
                Ok((client.download_client()?, Some(client)))
            }
        }
    }

    /// A downloader of local files under `root` only ([`file_url`]); it never touches the network.
    pub fn local(root: &std::path::Path) -> Result<Self, DownloadError> {
        let root = std::fs::canonicalize(root)
            .map_err(|e| DownloadError(format!("local folder {}: {e}", root.display())))?;
        if !root.is_dir() {
            return Err(DownloadError(format!(
                "local folder {} is not a folder",
                root.display()
            )));
        }
        let mut d = Downloader::new(Config::default())?;
        d.local_root = Some(Arc::new(root));
        Ok(d)
    }

    /// Whether this downloader reads local files ([`Downloader::local`]).
    pub fn is_local(&self) -> bool {
        self.local_root.is_some()
    }

    /// The file a `file://` url names, if it is a file inside this downloader's folder. Every
    /// refusal reads the same, so a path outside the folder tells nothing about what is there.
    pub fn local_file(&self, url: &Uri) -> Result<std::path::PathBuf, String> {
        let root = self.local_root.as_ref().ok_or("local files are off")?;
        let path = path_of(url)?;
        std::fs::canonicalize(&path)
            .ok()
            .filter(|real| real.starts_with(root.as_path()) && real.is_file())
            .ok_or_else(|| "no such file in the local folder".to_owned())
    }

    /// A downloader with another User-Agent, on the same connection pool.
    pub fn with_user_agent(&self, user_agent: &'static str) -> Self {
        Downloader {
            config: Config {
                user_agent,
                ..self.config
            },
            ..self.clone()
        }
    }

    /// The same downloader for an endless stream ([`Config::live`]).
    pub fn live(&self) -> Self {
        Downloader {
            config: Config {
                live: true,
                ..self.config
            },
            ..self.clone()
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Stream downloading `url` from byte `start` to the end.
    pub fn stream(&self, url: Uri, start: u64) -> DownloadStream {
        self.stream_sized(url, start, None)
    }

    /// If the size is known in advance (YouTube `contentLength`), the first request does not go
    /// past the end of the file either; googlevideo returns 403 for a range past the end of the
    /// file (M6 finding).
    pub fn stream_sized(&self, url: Uri, start: u64, size: Option<u64>) -> DownloadStream {
        self.open(url, start, size, None)
    }

    /// `end`: only up to this byte ([`Downloader::range`]); a whole stream (`None`) may begin
    /// with a head fetched ahead ([`Downloader::fetch_head`]).
    fn open(&self, url: Uri, start: u64, size: Option<u64>, end: Option<u64>) -> DownloadStream {
        let (sender, receiver) = mpsc::channel(self.config.channel);
        let total = Arc::new(AtomicU64::new(size.unwrap_or(0)));
        let requests = Arc::new(AtomicU64::new(0));
        let headers = Arc::new(Mutex::new(None));
        if self.local_root.is_some() {
            let file = self.local_file(&url);
            let total2 = total.clone();
            let task = tokio::task::spawn_blocking(move || read_file(file, start, sender, &total2));
            return DownloadStream {
                receiver,
                total,
                headers,
                requests,
                task,
            };
        }
        let (client, pool) = match self.route_client() {
            Ok(c) => c,
            Err(e) => {
                let task = tokio::spawn(async move {
                    let _ = sender.send(Err(e)).await;
                });
                return DownloadStream {
                    receiver,
                    total,
                    headers,
                    requests,
                    task,
                };
            }
        };
        let head = if end.is_none() && start == 0 && !self.config.live {
            heads::take(&url)
        } else {
            None
        };
        let task = tokio::spawn(run(
            client,
            self.config,
            url,
            start,
            sender,
            Shared {
                total: total.clone(),
                headers: headers.clone(),
                end,
                head,
                pool,
            },
            requests.clone(),
        ));
        DownloadStream {
            receiver,
            total,
            headers,
            requests,
            task,
        }
    }

    /// A single closed range (`start..=end`), in full (e.g. Cues at the end of the file).
    pub async fn range(&self, url: Uri, start: u64, end: u64) -> Result<Vec<u8>, DownloadError> {
        let config = Config {
            chunk: end - start + 1,
            ..self.config
        };
        let mut stream = Downloader {
            config,
            ..self.clone()
        }
        .open(url, start, None, Some(end));
        let mut v = Vec::new();
        while (v.len() as u64) < end - start + 1 {
            match stream.next_chunk().await {
                Some(Ok(b)) => v.extend_from_slice(&b),
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }
        v.truncate((end - start + 1) as usize);
        Ok(v)
    }

    /// Starts fetching the first [`HEAD`] bytes of `url` in the background and keeps them, so the
    /// stream that later opens the url from its start begins with them instead of waiting for a
    /// connection and a first response (a track played later: the next one of a playlist). A
    /// stream opened before the fetch has finished does not wait for it and asks for those bytes
    /// itself, as it does after an error or a slow answer. Returns whether a fetch was started.
    pub fn fetch_head(&self, url: &str, size: Option<u64>) -> bool {
        let Ok(uri) = url.parse::<Uri>() else {
            return false;
        };
        let end = size.unwrap_or(HEAD).min(HEAD);
        if self.local_root.is_some() || self.config.live || end == 0 {
            return false;
        }
        // No retries: a stream opened later asks for these bytes itself anyway.
        let mut d = self.clone();
        d.config.retries = 0;
        d.config.speculative = true;
        let u = uri.clone();
        let fetch = async move {
            let t = std::time::Instant::now();
            let r = tokio::time::timeout(HEAD_WAIT, d.range(u, 0, end - 1)).await;
            let ms = t.elapsed().as_millis() as u64;
            match r {
                Ok(Ok(mut v)) if v.len() as u64 == end => {
                    debug!(target: HEAD_LOG, bytes = v.len(), ms, "audio head fetched ahead");
                    // The vector grew by doubling; `Bytes` would keep all of it while the head
                    // waits (up to twice the 64 KiB).
                    v.shrink_to_fit();
                    Some(Bytes::from(v))
                }
                Ok(Ok(_)) => {
                    debug!(target: HEAD_LOG, ms, "audio head fetch came back short");
                    None
                }
                Ok(Err(e)) => {
                    debug!(target: HEAD_LOG, ms, %e, "audio head fetch failed");
                    None
                }
                Err(_) => {
                    debug!(target: HEAD_LOG, ms, "audio head fetch too slow");
                    None
                }
            }
        };
        heads::start(&uri, fetch)
    }
}

/// The error of a download on a pool proxy after it left the pool. It says "403" on purpose:
/// every stream resolves an url again on a 403 (the whole-file stream on any error, a single
/// range and HLS only on 403), and the new url comes from the first route. No id: the text is
/// classified, and an id must not change how.
fn pool_proxy_gone() -> DownloadError {
    DownloadError(
        "a pool proxy left the pool (handled like a 403: the url is resolved again)".into(),
    )
}

/// Log target of the head prefetch (its lines carry no url, unlike this module's own).
const HEAD_LOG: &str = "rl_youtube::head";

/// How many bytes [`Downloader::fetch_head`] keeps: ~3–4 s of YouTube's Opus audio, enough to
/// start while the next request is on its way.
pub const HEAD: u64 = 64 * 1024;
/// A head fetch taking longer than this is given up.
const HEAD_WAIT: Duration = Duration::from_secs(3);

/// Whether the head of `url` fetched by [`Downloader::fetch_head`] has arrived (tests and
/// diagnostics).
pub fn head_ready(url: &str) -> bool {
    url.parse::<Uri>().is_ok_and(|u| heads::ready(&u))
}

/// The one downloader every player uses: one TLS config and one connection pool, so keep-alive
/// connections are reused across tracks and players. (A connection [`Downloader::fetch_head`]
/// opened is kept only for hyper's default 90 s idle time: the head itself is what makes the next
/// track start sooner.) With `youtube_proxy` ([`crate::outbound::install_youtube_proxy`]) it also
/// has that route's client, used by the tracks resolved through it ([`Downloader::on_route`]).
pub fn shared() -> Result<Downloader, DownloadError> {
    static SHARED: std::sync::OnceLock<Downloader> = std::sync::OnceLock::new();
    if let Some(d) = SHARED.get() {
        return Ok(d.clone());
    }
    let mut d = Downloader::new(Config::default())?;
    if let Some(p) = crate::outbound::youtube_proxy() {
        d = d.with_youtube_proxy(p.clone())?;
    }
    Ok(SHARED.get_or_init(|| d).clone())
}

/// The prefetched audio-head cache now: `(entries, bytes)`; `bytes` counts the heads that have
/// arrived (those still on their way hold none yet). Locks the cache briefly (diagnostics).
pub fn head_cache_usage() -> (usize, usize) {
    heads::usage()
}

/// Heads fetched ahead, by url; each is used once.
mod heads {
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use futures_util::FutureExt;
    use futures_util::future::{BoxFuture, Shared};
    use hyper::Uri;
    use tokio::task::AbortHandle;
    use tracing::debug;

    use super::HEAD_LOG;

    /// A head being fetched or fetched: awaited by the background task and the stream.
    pub(super) type Head = Shared<BoxFuture<'static, Option<Bytes>>>;

    /// As long as a prefetched audio url lives (`youtube::PREFETCH_TTL`).
    const TTL: Duration = Duration::from_secs(300);
    /// A head older than this is fetched again when its url is prepared again: it would expire
    /// before the track plays (`youtube::PREPARE_MAX_AGE`).
    const REPLACE_AFTER: Duration = crate::youtube::PREPARE_MAX_AGE;
    /// At most this many (64 KiB each: 32 MiB); about one per player playing a playlist, from
    /// the 2nd second of a track until the next one opens. When full, expired and failed heads
    /// go; if it is still full no new fetch starts. A head waiting for its track is never
    /// dropped for a newer one: the oldest is the one that plays soonest, and dropping it would
    /// download it again (or not have it when the track starts).
    const CAPACITY: usize = 512;

    type Entry = (Instant, Head, AbortHandle);

    fn map() -> &'static Mutex<HashMap<String, Entry>> {
        static M: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
        M.get_or_init(Default::default)
    }

    /// A head that came back empty (the fetch failed, was too slow or short): it is fetched
    /// again when its url is prepared again.
    fn failed(head: &Head) -> bool {
        matches!(head.peek(), Some(None))
    }

    pub(super) fn start(
        url: &Uri,
        fetch: impl Future<Output = Option<Bytes>> + Send + 'static,
    ) -> bool {
        let mut m = map().lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let key = url.to_string();
        if m.get(&key)
            .is_some_and(|(at, head, _)| now.duration_since(*at) < REPLACE_AFTER && !failed(head))
        {
            return false;
        }
        if m.len() >= CAPACITY && !m.contains_key(&key) {
            m.retain(|_, (at, head, abort)| {
                let keep = now.duration_since(*at) < TTL && !failed(head);
                if !keep {
                    abort.abort();
                }
                keep
            });
            if m.len() >= CAPACITY {
                debug!(target: HEAD_LOG, "head cache full, not fetched");
                return false;
            }
        }
        // A panic in the fetch becomes "no head": a panicked `Shared` would panic every later
        // `peek` of it.
        let fetch = std::panic::AssertUnwindSafe(fetch)
            .catch_unwind()
            .map(|r| r.ok().flatten());
        let head: Head = fetch.boxed().shared();
        let driver = head.clone();
        let task = tokio::spawn(async move {
            let _ = driver.await;
        });
        if let Some((_, _, old)) = m.insert(key, (now, head, task.abort_handle())) {
            old.abort();
        }
        true
    }

    pub(super) fn usage() -> (usize, usize) {
        let m = map().lock().unwrap_or_else(|p| p.into_inner());
        let bytes = m
            .values()
            .filter_map(|(_, h, _)| h.peek().and_then(|b| b.as_ref()).map(Bytes::len))
            .sum();
        (m.len(), bytes)
    }

    /// Whether the head of `url` has arrived.
    pub(super) fn ready(url: &Uri) -> bool {
        let m = map().lock().unwrap_or_else(|p| p.into_inner());
        m.get(&url.to_string())
            .is_some_and(|(_, h, _)| matches!(h.peek(), Some(Some(_))))
    }

    /// The head of `url` for a stream opening it: only one that has arrived. One still on its
    /// way is not waited for (the stream asks for those bytes itself) and is stopped, so the
    /// same bytes are not downloaded twice at once.
    pub(super) fn take(url: &Uri) -> Option<Head> {
        let mut m = map().lock().unwrap_or_else(|p| p.into_inner());
        let (at, head, abort) = m.remove(&url.to_string())?;
        if at.elapsed() >= TTL {
            abort.abort();
            return None;
        }
        if head.peek().is_none() {
            debug!(target: HEAD_LOG, "head still on its way, stopped");
            abort.abort();
            return None;
        }
        Some(head)
    }
}

/// `file://localhost/<path>` for a local file ([`Downloader::local`]); the path is percent-encoded
/// with forward slashes (`C:\music\a b.mp3` → `file://localhost/C:/music/a%20b.mp3`).
pub fn file_url(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://localhost");
    if !text.starts_with('/') {
        out.push('/');
    }
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The path of a [`file_url`].
fn path_of(url: &Uri) -> Result<std::path::PathBuf, String> {
    if url.scheme_str() != Some("file") || url.host() != Some("localhost") {
        return Err("not a local file url".into());
    }
    let raw = url.path().as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = raw.get(i + 1..i + 3).ok_or("bad local file url")?;
            let hex = std::str::from_utf8(hex).map_err(|_| "bad local file url")?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| "bad local file url")?);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(bytes).map_err(|_| "bad local file url")?;
    // `/C:/music/x.mp3` on Windows is `C:/music/x.mp3`.
    let text = match text.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() && cfg!(windows) => text[1..].to_owned(),
        _ => text,
    };
    Ok(std::path::PathBuf::from(text))
}

/// Reads a local file from `start` in [`READ_BUFFER`] pieces into the channel (on a blocking
/// thread; it stops when the stream is dropped).
fn read_file(
    file: Result<std::path::PathBuf, String>,
    start: u64,
    sender: mpsc::Sender<Result<Bytes, DownloadError>>,
    total: &AtomicU64,
) {
    use std::io::{Read, Seek, SeekFrom};
    let opened = file.and_then(|path| {
        let mut f = std::fs::File::open(&path).map_err(|e| format!("cannot open file: {e}"))?;
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        Ok((f, len))
    });
    let (mut f, len) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = sender.blocking_send(Err(DownloadError(e)));
            return;
        }
    };
    total.store(len, Ordering::Relaxed);
    let mut buf = vec![0u8; READ_BUFFER];
    loop {
        match f.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if sender
                    .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                    .is_err()
                {
                    return;
                }
            }
            Err(e) => {
                let _ = sender.blocking_send(Err(DownloadError(format!("cannot read file: {e}"))));
                return;
            }
        }
    }
}

/// Result of a single request.
enum Outcome {
    /// End of file reached.
    Finished,
    /// Chunk finished or connection dropped; continue from `pos`.
    Continue {
        progressed: bool,
        error: Option<String>,
    },
    /// The server is overloaded (HTTP 429 or 503): retried like `Continue` without progress,
    /// but more slowly ([`Config::busy_backoff`]).
    Busy {
        error: String,
        /// What its `Retry-After` header asked for, if it had one that parses.
        retry_after: Option<Duration>,
    },
    /// Receiver gone or unrecoverable error.
    Stop,
}

/// Wait before the next attempt after a 429/503: what `Retry-After` asked for, clamped to
/// `busy_backoff..=busy_backoff_max`; without it, the normal `backoff` but at least
/// `busy_backoff`.
fn busy_wait(config: &Config, backoff: Duration, retry_after: Option<Duration>) -> Duration {
    match retry_after {
        // Not `clamp`: it panics if a config has the bounds the wrong way round.
        Some(asked) => asked.max(config.busy_backoff).min(config.busy_backoff_max),
        None => backoff.max(config.busy_backoff),
    }
}

/// A `Retry-After` value: delta-seconds (`120`) or an IMF-fixdate HTTP-date
/// (`Sun, 06 Nov 1994 08:49:37 GMT`) after `now`. Anything else (a date in the past, the obsolete
/// RFC 850 and asctime date forms, garbage) is `None`.
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(imf_fixdate(value)?);
    at.duration_since(now).ok().filter(|d| !d.is_zero())
}

/// Seconds since 1970 of an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`, RFC 9110 5.6.7).
fn imf_fixdate(value: &str) -> Option<u64> {
    let mut parts = value.split(' ');
    let (_weekday, day, month, year, time, zone) = (
        parts.next().filter(|w| w.len() == 4 && w.ends_with(','))?,
        parts.next().filter(|d| d.len() == 2)?,
        parts.next()?,
        parts.next().filter(|y| y.len() == 4)?,
        parts.next().filter(|t| t.len() == 8)?,
        parts.next()?,
    );
    if zone != "GMT" || parts.next().is_some() {
        return None;
    }
    let number = |s: &str| -> Option<u64> {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|m| *m == month)? as u64 + 1;
    let (day, year) = (number(day)?, number(year)?);
    let mut hms = time.split(':');
    let (h, m, s) = (
        number(hms.next()?)?,
        number(hms.next()?)?,
        number(hms.next()?)?,
    );
    if !(1..=31).contains(&day) || year < 1970 || h > 23 || m > 59 || s > 60 {
        return None;
    }
    // Days from 1970-01-01 to the date (Howard Hinnant's `days_from_civil`).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = (era * 146_097 + doe).checked_sub(719_468)?;
    Some(days * 86_400 + h * 3600 + m * 60 + s)
}

/// What a download task shares with its stream.
struct Shared {
    total: Arc<AtomicU64>,
    headers: Arc<Mutex<Option<header::HeaderMap>>>,
    /// Stop at this byte ([`Downloader::range`]): without it the task would ask for the next
    /// chunk before the finished range drops the stream.
    end: Option<u64>,
    /// The first bytes, fetched ahead ([`Downloader::fetch_head`]; maybe still on the way).
    head: Option<heads::Head>,
    /// The pool proxy the stream goes through: once it leaves the pool, the stream stops with
    /// [`pool_proxy_gone`] before its next request (the url is then resolved again).
    pool: Option<Arc<crate::pool::PoolClient>>,
}

async fn run(
    client: HttpClient,
    config: Config,
    url: Uri,
    start: u64,
    sender: mpsc::Sender<Result<Bytes, DownloadError>>,
    mut shared: Shared,
    request_counter: Arc<AtomicU64>,
) {
    let mut pos = start;
    // The first bytes were fetched ahead: they go first, the rest is asked for from where they
    // end. Only if they have arrived: on a cold connection the whole head takes longer than the
    // first bytes of this stream would (300–400 ms seen live), so an unfinished one is not
    // waited for.
    if let Some(head) = shared.head.take()
        && let Some(Some(h)) = head.peek().cloned()
    {
        debug!(target: HEAD_LOG, bytes = h.len(), "stream began with a head fetched ahead");
        pos += h.len() as u64;
        if sender.send(Ok(h)).await.is_err() {
            return;
        }
    }
    let total = &shared.total;
    let mut failures = 0u32;
    loop {
        let known = Some(total.load(Ordering::Relaxed)).filter(|&t| t > 0);
        if known.is_some_and(|t| pos >= t) || shared.end.is_some_and(|e| pos > e) {
            return;
        }
        let end = match known {
            Some(t) => (pos + config.chunk - 1).min(t - 1),
            None => pos + config.chunk - 1,
        };
        if let Some(p) = shared.pool.as_ref().filter(|p| p.is_gone()) {
            debug!(pool_id = p.id(), "pool proxy left the pool: stream stopped");
            let _ = sender.send(Err(pool_proxy_gone())).await;
            return;
        }
        request_counter.fetch_add(1, Ordering::Relaxed);
        let outcome = single_request(&client, &config, &url, &mut pos, end, &sender, &shared).await;
        let (progressed, error, busy) = match outcome {
            Outcome::Finished | Outcome::Stop => return,
            Outcome::Continue { progressed, error } => (progressed, error, None),
            Outcome::Busy { error, retry_after } => (false, Some(error), Some(retry_after)),
        };
        if progressed {
            failures = 0;
        }
        if let Some(e) = error {
            failures += 1;
            if failures > config.retries {
                let _ = sender
                    .send(Err(DownloadError(format!(
                        "no progress in {} attempts, last error: {e}",
                        config.retries + 1
                    ))))
                    .await;
                return;
            }
            let backoff = config.initial_backoff * 2u32.pow(failures - 1).min(64);
            let wait = match busy {
                Some(asked) => busy_wait(&config, backoff, asked),
                None => backoff,
            };
            if config.speculative {
                debug!(target: HEAD_LOG, pos, attempt = failures, %e, "head fetch interrupted, will retry");
            } else {
                warn!(pos, attempt = failures, %e, ?wait, "download interrupted, will retry");
            }
            tokio::time::sleep(wait).await;
        }
    }
}

async fn single_request(
    client: &HttpClient,
    config: &Config,
    url: &Uri,
    pos: &mut u64,
    end: u64,
    sender: &mpsc::Sender<Result<Bytes, DownloadError>>,
    shared: &Shared,
) -> Outcome {
    let total = &*shared.total;
    // googlevideo may answer 302 and send the request to another server (seen live from
    // 09.11.2026): follow it, for this request only; the next chunk asks the original url again.
    let mut target = url.clone();
    let mut hops = 0;
    let response = loop {
        if config.public_only {
            if let Err(e) = check_uri(&target) {
                let _ = sender.send(Err(DownloadError(e))).await;
                return Outcome::Stop;
            }
        }
        let mut request =
            Request::get(target.clone()).header(header::USER_AGENT, config.user_agent);
        if !config.live {
            request = request.header(header::RANGE, format!("bytes={}-{}", *pos, end));
        }
        let request = match request.body(Empty::new()) {
            Ok(r) => r,
            Err(e) => {
                let _ = sender
                    .send(Err(DownloadError(format!("request: {e}"))))
                    .await;
                return Outcome::Stop;
            }
        };
        debug!(url = %target, start = *pos, end, "range request");
        let response =
            match tokio::time::timeout(config.idle_timeout, client.request(request)).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    // The guard refusing an address: retrying cannot help.
                    let text = format!("{e:?}");
                    if let Some(i) = text.find("address not allowed") {
                        let reason = text[i..].split('"').next().unwrap_or("address not allowed");
                        let _ = sender.send(Err(DownloadError(reason.to_owned()))).await;
                        return Outcome::Stop;
                    }
                    return Outcome::Continue {
                        progressed: false,
                        error: Some(format!("connection: {}", crate::outbound::error_chain(&e))),
                    };
                }
                Err(_) => {
                    return Outcome::Continue {
                        progressed: false,
                        error: Some("no response".into()),
                    };
                }
            };
        let Some(next) = crate::http::redirect_target(
            &target.to_string(),
            response.status(),
            response.headers(),
        ) else {
            break response;
        };
        hops += 1;
        if hops > crate::http::MAX_REDIRECTS {
            return Outcome::Continue {
                progressed: false,
                error: Some(format!(
                    "more than {} redirects",
                    crate::http::MAX_REDIRECTS
                )),
            };
        }
        match next.parse::<Uri>() {
            Ok(u) => {
                debug!(from = %target, to = %u, "redirected");
                target = u;
            }
            Err(e) => {
                return Outcome::Continue {
                    progressed: false,
                    error: Some(format!("redirect url: {e}")),
                };
            }
        }
    };
    let status = response.status();
    // A 429 is retried below; the planner moves the next connection to another address. A
    // speculative fetch reports it too: the 429 is about the address, and the stream opening the
    // same track later would otherwise run into it.
    crate::outbound::note(status, response.extensions());
    if status.is_success() {
        if let Ok(mut h) = shared.headers.lock() {
            h.get_or_insert_with(|| response.headers().clone());
        }
    }
    let whole_file = match status {
        // A live stream: everything from now on, whatever was sent before.
        StatusCode::OK if config.live => true,
        StatusCode::PARTIAL_CONTENT => {
            if let Some(t) = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(content_range_total)
            {
                total.store(t, Ordering::Relaxed);
            }
            false
        }
        // The server ignored the range: the whole file is accepted if asked from the start,
        // otherwise not.
        StatusCode::OK if *pos == 0 => {
            if let Some(t) = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
            {
                total.store(t, Ordering::Relaxed);
            }
            true
        }
        StatusCode::RANGE_NOT_SATISFIABLE => {
            let t = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(content_range_total);
            if t.is_some_and(|t| *pos >= t) {
                return Outcome::Finished;
            }
            let _ = sender
                .send(Err(DownloadError(format!("HTTP {status}"))))
                .await;
            return Outcome::Stop;
        }
        // Overloaded: retried, but not at once ([`Config::busy_backoff`]).
        s @ (StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) => {
            let asked = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| retry_after(v, SystemTime::now()));
            return Outcome::Busy {
                error: format!("HTTP {s}"),
                retry_after: asked,
            };
        }
        s if s.is_server_error() => {
            return Outcome::Continue {
                progressed: false,
                error: Some(format!("HTTP {s}")),
            };
        }
        s => {
            // 403 / 404 etc.: retrying does not fix it (the url is refreshed in M6).
            let _ = sender.send(Err(DownloadError(format!("HTTP {s}")))).await;
            return Outcome::Stop;
        }
    };

    let mut body = response.into_body();
    let mut progressed = false;
    loop {
        match tokio::time::timeout(config.idle_timeout, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                if data.is_empty() {
                    continue;
                }
                // Cut if the server sends more than asked for.
                let wanted = if whole_file {
                    data.len() as u64
                } else {
                    (end + 1).saturating_sub(*pos)
                };
                let data = if (data.len() as u64) > wanted {
                    data.slice(..wanted as usize)
                } else {
                    data
                };
                *pos += data.len() as u64;
                progressed = true;
                if sender.send(Ok(data)).await.is_err() {
                    return Outcome::Stop;
                }
            }
            Ok(Some(Err(e))) => {
                return Outcome::Continue {
                    progressed,
                    error: Some(format!("body: {e}")),
                };
            }
            Ok(None) => break,
            Err(_) => {
                return Outcome::Continue {
                    progressed,
                    error: Some("no data".into()),
                };
            }
        }
    }
    if config.live {
        // The server ended the body cleanly: the stream (or a file without a length) is over.
        // Errors and silence above went back to `run`, which asks for the stream again.
        return Outcome::Finished;
    }
    let known = Some(total.load(Ordering::Relaxed)).filter(|&t| t > 0);
    if whole_file || known.is_some_and(|t| *pos >= t) {
        return Outcome::Finished;
    }
    if !whole_file && *pos <= end {
        // The body ended early (the connection closed cleanly but the range is incomplete).
        return Outcome::Continue {
            progressed,
            error: Some("range incomplete".into()),
        };
    }
    Outcome::Continue {
        progressed,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range() {
        assert_eq!(content_range_total("bytes 0-99/1234"), Some(1234));
        assert_eq!(content_range_total("bytes */1234"), Some(1234));
        assert_eq!(content_range_total("bytes 0-99/*"), None);
    }

    #[test]
    fn retry_after_values() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777); // 1994-11-06 08:49:37
        assert_eq!(retry_after("120", now), Some(Duration::from_secs(120)));
        assert_eq!(retry_after(" 1 ", now), Some(Duration::from_secs(1)));
        assert_eq!(retry_after("0", now), Some(Duration::ZERO));
        assert_eq!(
            imf_fixdate("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(imf_fixdate("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            imf_fixdate("Tue, 29 Feb 2028 23:59:59 GMT"),
            Some(1_835_481_599)
        );
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:49:40 GMT", now),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_after("Mon, 07 Nov 1994 08:49:37 GMT", now),
            Some(Duration::from_secs(86_400))
        );
        // Now or in the past: nothing to wait for.
        assert_eq!(retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now), None);
        assert_eq!(retry_after("Sat, 05 Nov 1994 08:49:37 GMT", now), None);
        for garbage in [
            "",
            "soon",
            "-5",
            "1.5",
            "99999999999999999999999",
            "Sun, 06 Nov 1994 08:49:40 UTC",
            "Sun, 06 Foo 1994 08:49:40 GMT",
            "Sun, 6 Nov 1994 08:49:40 GMT",
            "Sun, 06 Nov 1994 25:49:40 GMT",
            "Sun, 06 Nov 1994 08:49:40 GMT extra",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(retry_after(garbage, now), None, "{garbage:?}");
        }
    }

    #[test]
    fn busy_waits() {
        let c = Config {
            busy_backoff: Duration::from_secs(2),
            busy_backoff_max: Duration::from_secs(5),
            ..Config::default()
        };
        let ms = Duration::from_millis;
        // Without Retry-After: the normal backoff, at least `busy_backoff` (2+2+2+2+4 s).
        assert_eq!(busy_wait(&c, ms(250), None), ms(2000));
        assert_eq!(busy_wait(&c, ms(4000), None), ms(4000));
        assert_eq!(busy_wait(&c, ms(16000), None), ms(16000));
        // With it: clamped.
        assert_eq!(busy_wait(&c, ms(250), Some(ms(1000))), ms(2000));
        assert_eq!(busy_wait(&c, ms(250), Some(ms(3000))), ms(3000));
        assert_eq!(busy_wait(&c, ms(250), Some(ms(120_000))), ms(5000));
    }

    #[tokio::test]
    async fn heads_failed_ones_are_fetched_again_and_a_full_cache_keeps_its_heads() {
        let uri = |i: usize| format!("http://heads.test/{i}").parse::<Uri>().unwrap();
        // A head that came back empty is fetched again when asked again.
        assert!(heads::start(&uri(0), async { None }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(heads::start(&uri(0), std::future::pending()));
        // One on its way is not.
        assert!(!heads::start(&uri(0), std::future::pending()));
        // Full of heads waiting for their tracks: a new one is refused, none is dropped.
        let mut n = 1;
        while heads::start(&uri(n), std::future::pending()) {
            n += 1;
            assert!(n < 10_000, "never full");
        }
        assert!(!heads::start(&uri(n), async { Some(Bytes::new()) }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        // A panicking fetch is just no head.
        for i in 0..n {
            assert!(heads::take(&uri(i)).is_none());
        }
        assert!(heads::start(&uri(0), async { panic!("bug") }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!heads::ready(&uri(0)));
        assert!(heads::take(&uri(0)).is_some_and(|h| h.peek() == Some(&None)));
    }
}
