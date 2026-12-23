//! The proxy pool end to end, on local fake servers: a pool proxy is tried only after the earlier
//! routes were refused, at most two per resolve, round-robin; refused and unreachable proxies
//! rest; a track resolved on pool proxy N downloads through N; nothing names a proxy's address or
//! credentials. (Its own test binary: the outbound settings are process-wide; every test here
//! has its own servers, YouTube client and pool.)

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use rl_youtube::download::{Config, Downloader};
use rl_youtube::health::Health;
use rl_youtube::http::Http;
use rl_youtube::innertube::Client;
use rl_youtube::outbound::{self, Proxy, RouteCell, Settings, YtRoute};
use rl_youtube::pool::ProxyPool;
use rl_youtube::youtube::{HoldTimes, NO_AUDIO_URL, YouTube};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const VIDEO: &str = "dQw4w9WgXcQ";
const FILE_LEN: usize = 1000;
/// The credentials every fake pool proxy asks for: they must never show up anywhere.
const USER: &str = "us@er";
const PASS: &str = "s3cret:pw";

fn file() -> Vec<u8> {
    (0..FILE_LEN).map(|i| (i % 251) as u8).collect()
}

/// Every host through a route's proxy (the fake servers are on 127.0.0.1), and no global
/// `proxy` / `ip_block`. Every log line of every test here is kept ([`LOGS`]).
fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(Captured).unwrap();
        outbound::install(Settings {
            proxy: None,
            planner: None,
            all_hosts: true,
        })
        .unwrap();
    });
}

const OK: u8 = 0;
/// The stream url answers 403 (YouTube refusing the address).
const REFUSE: u8 = 1;
/// The player says the video is age-restricted (about the video).
const AGE: u8 = 2;

/// The requests a fake YouTube answered: path and visitor id.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// A fake YouTube: InnerTube search (the visitor id), player, and the stream url.
struct FakeYouTube {
    addr: SocketAddr,
    mode: Arc<AtomicU8>,
    seen: Seen,
    delay_ms: Arc<AtomicU64>,
    in_flight: Arc<AtomicUsize>,
}

impl FakeYouTube {
    /// `visitor`: the visitor id it gives; `stream`: where its player sends the audio.
    async fn start(visitor: &'static str, stream: Option<SocketAddr>) -> FakeYouTube {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let stream = stream.unwrap_or(addr);
        let f = FakeYouTube {
            addr,
            mode: Arc::new(AtomicU8::new(OK)),
            seen: Default::default(),
            delay_ms: Default::default(),
            in_flight: Default::default(),
        };
        let (m, s, d, i) = (
            f.mode.clone(),
            f.seen.clone(),
            f.delay_ms.clone(),
            f.in_flight.clone(),
        );
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                tokio::spawn(serve(
                    c,
                    visitor,
                    stream,
                    m.clone(),
                    s.clone(),
                    d.clone(),
                    i.clone(),
                ));
            }
        });
        f
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }

    fn count(&self, path: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.starts_with(path))
            .count()
    }

    fn total(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn player_visitors(&self) -> Vec<Option<String>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.starts_with("/youtubei/v1/player"))
            .map(|(_, v)| v.clone())
            .collect()
    }
}

async fn serve(
    mut c: TcpStream,
    visitor: &'static str,
    stream: SocketAddr,
    mode: Arc<AtomicU8>,
    seen: Seen,
    delay_ms: Arc<AtomicU64>,
    in_flight: Arc<AtomicUsize>,
) {
    loop {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match c.read_u8().await {
                Ok(b) => head.push(b),
                Err(_) => return,
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let path = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("")
            .to_owned();
        let header = |name: &str| {
            head.lines().skip(1).find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_owned())
            })
        };
        let length: usize = header("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        if c.read_exact(&mut body).await.is_err() {
            return;
        }
        let sent_visitor = header("x-goog-visitor-id");
        seen.lock()
            .unwrap()
            .push((path.clone(), sent_visitor.clone()));
        let mode = mode.load(Ordering::SeqCst);
        let (status, extra, body): (u16, String, Vec<u8>) = if path
            .starts_with("/youtubei/v1/search")
        {
            let b = format!(r#"{{"responseContext":{{"visitorData":"{visitor}"}}}}"#);
            (200, String::new(), b.into_bytes())
        } else if path.starts_with("/youtubei/v1/player") {
            in_flight.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(delay_ms.load(Ordering::SeqCst))).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            let playability = match mode {
                AGE => r#"{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}"#,
                _ => r#"{"status":"OK"}"#,
            };
            let session = sent_visitor.unwrap_or_else(|| visitor.to_owned());
            let b = format!(
                r#"{{"responseContext":{{"visitorData":"{session}"}},"playabilityStatus":{playability},"videoDetails":{{"videoId":"{VIDEO}","title":"T","author":"A","lengthSeconds":"10","isLive":false}},"streamingData":{{"adaptiveFormats":[{{"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","bitrate":800,"contentLength":"{FILE_LEN}","url":"http://{stream}/videoplayback?id=1"}}]}}}}"#
            );
            (200, String::new(), b.into_bytes())
        } else if path.starts_with("/videoplayback") {
            if mode == REFUSE {
                (403, String::new(), Vec::new())
            } else {
                let range = header("range").unwrap_or_default();
                let (a, b) = range
                    .trim_start_matches("bytes=")
                    .split_once('-')
                    .map(|(a, b)| (a.parse().unwrap_or(0), b.parse().unwrap_or(FILE_LEN - 1)))
                    .unwrap_or((0, FILE_LEN - 1));
                let b: usize = b.min(FILE_LEN - 1);
                if a > b {
                    (
                        416,
                        format!("content-range: bytes */{FILE_LEN}\r\n"),
                        Vec::new(),
                    )
                } else {
                    (
                        206,
                        format!("content-range: bytes {a}-{b}/{FILE_LEN}\r\n"),
                        file()[a..=b].to_vec(),
                    )
                }
            }
        } else {
            (404, String::new(), Vec::new())
        };
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n{extra}\r\n",
            body.len()
        );
        if c.write_all(reply.as_bytes()).await.is_err() || c.write_all(&body).await.is_err() {
            return;
        }
    }
}

/// A SOCKS5 proxy asking for [`USER`] / [`PASS`] that sends every tunnel to `upstream`, whatever
/// was asked. Records the targets asked for.
struct FakeProxy {
    addr: SocketAddr,
    tunnels: Arc<AtomicUsize>,
    targets: Arc<Mutex<Vec<String>>>,
}

impl FakeProxy {
    async fn start(upstream: SocketAddr) -> FakeProxy {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let tunnels = Arc::new(AtomicUsize::new(0));
        let targets = Arc::new(Mutex::new(Vec::new()));
        let (t, g) = (tunnels.clone(), targets.clone());
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                tokio::spawn(socks5(c, upstream, t.clone(), g.clone()));
            }
        });
        FakeProxy {
            addr,
            tunnels,
            targets,
        }
    }

    /// Its url, as the hosted service sends it (credentials percent-encoded).
    fn url(&self) -> String {
        format!("socks5h://us%40er:s3cret%3Apw@{}", self.addr)
    }

    fn tunnels(&self) -> usize {
        self.tunnels.load(Ordering::SeqCst)
    }
}

async fn socks5(
    mut c: TcpStream,
    upstream: SocketAddr,
    tunnels: Arc<AtomicUsize>,
    targets: Arc<Mutex<Vec<String>>>,
) -> Option<()> {
    let mut greeting = [0u8; 2];
    c.read_exact(&mut greeting).await.ok()?;
    let mut methods = vec![0u8; greeting[1] as usize];
    c.read_exact(&mut methods).await.ok()?;
    assert!(methods.contains(&2), "no user/password offered");
    c.write_all(&[5, 2]).await.ok()?;
    let mut v = [0u8; 2];
    c.read_exact(&mut v).await.ok()?;
    let mut user = vec![0u8; v[1] as usize];
    c.read_exact(&mut user).await.ok()?;
    let n = c.read_u8().await.ok()? as usize;
    let mut pass = vec![0u8; n];
    c.read_exact(&mut pass).await.ok()?;
    let ok = user == USER.as_bytes() && pass == PASS.as_bytes();
    c.write_all(&[1, if ok { 0 } else { 1 }]).await.ok()?;
    if !ok {
        return None;
    }
    let mut req = [0u8; 4];
    c.read_exact(&mut req).await.ok()?;
    let target = match req[3] {
        3 => {
            let n = c.read_u8().await.ok()? as usize;
            let mut a = vec![0u8; n + 2];
            c.read_exact(&mut a).await.ok()?;
            format!(
                "name {}:{}",
                String::from_utf8_lossy(&a[..n]),
                u16::from_be_bytes([a[n], a[n + 1]])
            )
        }
        1 => {
            let mut a = [0u8; 6];
            c.read_exact(&mut a).await.ok()?;
            format!("ip {}.{}.{}.{}", a[0], a[1], a[2], a[3])
        }
        other => panic!("address type {other}"),
    };
    targets.lock().unwrap().push(target);
    let mut up = TcpStream::connect(upstream).await.ok()?;
    c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
    tunnels.fetch_add(1, Ordering::SeqCst);
    tokio::io::copy_bidirectional(&mut c, &mut up).await.ok();
    Some(())
}

/// A proxy that is broken: it takes connections and hangs up at once.
async fn dead_proxy() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            drop(c);
        }
    });
    addr
}

/// A pool proxy: the fake YouTube behind it (its stream urls name `direct`, so a download over
/// the wrong route would land there) and the proxy itself.
struct PoolProxy {
    behind: FakeYouTube,
    proxy: FakeProxy,
}

async fn pool_proxy(visitor: &'static str, direct: &FakeYouTube) -> PoolProxy {
    let behind = FakeYouTube::start(visitor, Some(direct.addr)).await;
    let proxy = FakeProxy::start(behind.addr).await;
    PoolProxy { behind, proxy }
}

fn parse(url: &str) -> Proxy {
    Proxy::parse(url).unwrap()
}

/// A pool with these proxies, ids from 1, switched on.
fn pool_of(proxies: &[&PoolProxy]) -> Arc<ProxyPool> {
    let pool = Arc::new(ProxyPool::new());
    pool.set(
        true,
        proxies
            .iter()
            .enumerate()
            .map(|(i, p)| (i as u32 + 1, parse(&p.proxy.url())))
            .collect(),
    );
    pool
}

/// A YouTube client on `direct` (no `youtube_proxy`), with `pool` and counters of its own.
fn youtube(direct: &FakeYouTube, pool: &Arc<ProxyPool>, health: &Arc<Health>) -> YouTube {
    YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::VisionOs, Client::AndroidVr])
        .with_innertube_origin(&format!("http://127.0.0.1:{}", direct.addr.port()))
        .with_proxy_pool(pool.clone())
        .with_health(health.clone())
}

fn refused_direct() -> String {
    format!(
        "{NO_AUDIO_URL}VISIONOS: url does not stream (HTTP 403 Forbidden near the end); ANDROID_VR: url does not stream (HTTP 403 Forbidden near the end)"
    )
}

/// The whole file through `d`.
async fn download(d: &Downloader, url: &str) -> Result<Vec<u8>, String> {
    let mut s = d.stream_sized(url.parse().unwrap(), 0, Some(FILE_LEN as u64));
    let mut got = Vec::new();
    while let Some(c) = s.next_chunk().await {
        got.extend_from_slice(&c.map_err(|e| e.to_string())?);
    }
    Ok(got)
}

/// Direct refused: pool proxy 1 resolves it with its own visitor id, the track downloads through
/// it, the counters say so.
#[tokio::test]
async fn a_refused_direct_address_falls_back_to_the_pool() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let p1 = pool_proxy("V1", &direct).await;
    let pool = pool_of(&[&p1]);
    let health = Arc::new(Health::default());
    // A host name for InnerTube, to see that the pool proxy gets names.
    let yt = youtube(&direct, &pool, &health)
        .with_innertube_origin(&format!("http://localhost:{}", direct.addr.port()));

    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
    assert_eq!(yt.route_label(u.route), Some("pool"));
    assert_eq!(u.route.pool_id(), Some(1));
    assert_eq!(p1.behind.count("/youtubei/v1/player"), 1);
    assert_eq!(p1.behind.count("/videoplayback"), 1, "the probe");
    assert_eq!(p1.behind.player_visitors(), vec![Some("V1".to_owned())]);
    assert!(
        direct
            .player_visitors()
            .iter()
            .all(|v| v.as_deref() == Some("VD"))
    );
    // Host names, not addresses, are handed to the pool proxy.
    let name = format!("name localhost:{}", direct.addr.port());
    assert!(p1.proxy.targets.lock().unwrap().contains(&name));
    let h = health.snapshot();
    assert_eq!((h.resolved_direct, h.resolved_pool, h.failed), (0, 1, 0));
    assert_eq!(h.json()["resolved"]["pool"], 1);
    let s = pool.stats(1).unwrap();
    assert_eq!((s.ok, s.refused, s.unreachable, s.resting), (1, 0, 0, None));
    assert_eq!(
        pool.report().unwrap(),
        serde_json::json!([{"id": 1, "ok": 1, "refused": 0, "unreachable": 0, "resting": false}])
    );

    // The track downloads through pool proxy 1, a range too; never on direct.
    let direct_before = direct.count("/videoplayback");
    let cell = RouteCell::new(u.route);
    let d = Downloader::new(Config::default())
        .unwrap()
        .with_proxy_pool(pool.clone())
        .on_route(cell.clone());
    assert_eq!(download(&d, &u.url).await.unwrap(), file());
    assert_eq!(
        d.range(u.url.parse().unwrap(), 10, 19).await.unwrap(),
        file()[10..20]
    );
    assert_eq!(direct.count("/videoplayback"), direct_before);
    assert_eq!(p1.behind.count("/videoplayback"), 3);
    // The track holds proxy 1's clients while it plays: they are not evicted.
    assert_eq!(pool.live_clients(), 1);
}

/// The pool is not asked when the answer is about the video, or when a route was busy.
#[tokio::test]
async fn video_answers_and_busy_queues_do_not_use_the_pool() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    let p1 = pool_proxy("V1", &direct).await;
    let pool = pool_of(&[&p1]);
    let health = Arc::new(Health::default());
    direct.set(AGE);
    let yt = youtube(&direct, &pool, &health);
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.contains("confirm your age") && !e.contains("pool"), "{e}");
    assert_eq!(p1.proxy.tunnels(), 0);
    assert_eq!(pool.report(), None, "never used");

    // Both permits of direct taken by slow resolves: the third is busy, not sent to the pool.
    direct.set(OK);
    direct.delay_ms.store(400, Ordering::SeqCst);
    let yt = yt.with_resolve_queue_wait(Duration::from_millis(50));
    let mut slow = tokio::task::JoinSet::new();
    for _ in 0..rl_youtube::youtube::RESOLVES_PER_ROUTE {
        let yt = yt.clone();
        slow.spawn(async move { yt.resolve_audio_url(VIDEO).await });
    }
    while direct.in_flight.load(Ordering::SeqCst) < rl_youtube::youtube::RESOLVES_PER_ROUTE {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.starts_with(rl_youtube::youtube::QUEUE_BUSY), "{e}");
    while let Some(r) = slow.join_next().await {
        assert_eq!(r.unwrap().unwrap().route, YtRoute::Direct);
    }
    assert_eq!(p1.proxy.tunnels(), 0);
    assert_eq!(health.snapshot().resolved_pool, 0);
}

/// At most two pool proxies per resolve, round-robin over the ones not resting; refused ones
/// rest, and when all rest the pool is skipped (the error is the one without the pool). A
/// success clears the rest.
#[tokio::test]
async fn two_at_most_round_robin_and_refused_proxies_rest() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let ps = [
        pool_proxy("V1", &direct).await,
        pool_proxy("V2", &direct).await,
        pool_proxy("V3", &direct).await,
    ];
    for p in &ps {
        p.behind.set(REFUSE);
    }
    let pool = pool_of(&[&ps[0], &ps[1], &ps[2]]);
    let health = Arc::new(Health::default());
    let yt = youtube(&direct, &pool, &health);

    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(
        e.starts_with(&format!("{NO_AUDIO_URL}direct: VISIONOS: ")),
        "{e}"
    );
    assert!(
        e.contains("; through pool proxy #1: VISIONOS: url does not stream (HTTP 403"),
        "{e}"
    );
    assert!(e.contains("; through pool proxy #2: "), "{e}");
    assert!(!e.contains("#3"), "{e}");
    assert_eq!(ps[2].proxy.tunnels(), 0, "a third proxy was tried");
    for id in [1, 2] {
        let s = pool.stats(id).unwrap();
        assert_eq!(s.refused, 1);
        assert_eq!(s.resting, Some(Duration::from_secs(30 * 60)));
    }
    assert!(pool.stats(3).is_none());

    // 1 and 2 rest: only 3 is left.
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(
        e.contains("through pool proxy #3: ") && !e.contains("#1"),
        "{e}"
    );
    // All rest: the pool is skipped and the error is direct's alone, as without a pool.
    let tunnels: usize = ps.iter().map(|p| p.proxy.tunnels()).sum();
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap_err(),
        refused_direct()
    );
    assert_eq!(ps.iter().map(|p| p.proxy.tunnels()).sum::<usize>(), tunnels);

    // 1's rest is over and it works now: it resolves, and its rest is cleared.
    pool.end_rest(1);
    ps[0].behind.set(OK);
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
    let s = pool.stats(1).unwrap();
    assert_eq!((s.ok, s.refused, s.resting), (1, 1, None));
    // Refused again later: the rest starts from the first length.
    ps[0].behind.set(REFUSE);
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(
        pool.stats(1).unwrap().resting,
        Some(Duration::from_secs(30 * 60))
    );
    let h = health.snapshot();
    assert_eq!((h.resolved_pool, h.failed), (1, 4));
}

/// A pool proxy that cannot be reached rests 10 minutes; the next pick resolves. Nothing names
/// the dead proxy's address or credentials.
#[tokio::test]
async fn an_unreachable_pool_proxy_rests() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let dead = dead_proxy().await;
    let p2 = pool_proxy("V2", &direct).await;
    let pool = Arc::new(ProxyPool::new());
    pool.set(
        true,
        vec![
            (1, parse(&format!("socks5h://us%40er:s3cret%3Apw@{dead}"))),
            (2, parse(&p2.proxy.url())),
        ],
    );
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(2));
    let s = pool.stats(1).unwrap();
    assert_eq!((s.unreachable, s.refused, s.ok), (1, 0, 0));
    assert_eq!(s.resting, Some(Duration::from_secs(10 * 60)));
    assert_eq!(pool.stats(2).unwrap().ok, 1);

    // Both dead: the error names them by id only.
    let pool = Arc::new(ProxyPool::new());
    pool.set(
        true,
        vec![
            (7, parse(&format!("socks5h://us%40er:s3cret%3Apw@{dead}"))),
            (8, parse(&format!("http://us%40er:s3cret%3Apw@{dead}"))),
        ],
    );
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.contains("through pool proxy #7: "), "{e}");
    assert!(
        e.contains("through pool proxy #8: pool proxy cannot be reached"),
        "{e}"
    );
    assert_no_secret(&e, dead);
}

/// `e` names no proxy address, port, user name or password.
fn assert_no_secret(e: &str, proxy: SocketAddr) {
    for secret in [
        "s3cret",
        "us@er",
        "us%40er",
        &format!(":{}", proxy.port()),
        &proxy.to_string(),
    ] {
        assert!(!e.contains(secret), "{secret:?} in {e}");
    }
}

/// With the pool switched off, empty, or never set, a refused resolve fails exactly as before.
#[tokio::test]
async fn without_a_pool_nothing_changes() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let p1 = pool_proxy("V1", &direct).await;
    let off = Arc::new(ProxyPool::new());
    off.set(false, vec![(1, parse(&p1.proxy.url()))]);
    let empty = Arc::new(ProxyPool::new());
    empty.set(true, vec![]);
    for pool in [off, empty, Arc::new(ProxyPool::new())] {
        let health = Arc::new(Health::default());
        let yt = youtube(&direct, &pool, &health);
        assert_eq!(
            yt.resolve_audio_url(VIDEO).await.unwrap_err(),
            refused_direct()
        );
        assert_eq!(yt.route_label(YtRoute::Direct), None);
        assert_eq!(pool.report(), None);
        assert_eq!(health.snapshot().failed, 1);
    }
    // The process-wide pool is empty unless the hosted service fills it.
    assert!(!rl_youtube::pool::shared().is_active());
    let yt = YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::VisionOs, Client::AndroidVr])
        .with_innertube_origin(&format!("http://127.0.0.1:{}", direct.addr.port()));
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap_err(),
        refused_direct()
    );
    assert_eq!(p1.proxy.tunnels(), 0);
    assert_eq!(p1.behind.total(), 0);
}

/// With `youtube_proxy` too: the pool comes after it, only when it was refused or could not be
/// reached after a direct refusal; not when it answered about the video. A pool success leaves
/// the direct hold alone.
#[tokio::test]
async fn the_pool_comes_after_youtube_proxy() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let yp_behind = FakeYouTube::start("VP", Some(direct.addr)).await;
    let yp = FakeProxy::start(yp_behind.addr).await;
    let p1 = pool_proxy("V1", &direct).await;
    let pool = pool_of(&[&p1]);
    let with_proxy = |proxy: &str| {
        youtube(&direct, &pool, &Arc::new(Health::default()))
            .with_youtube_proxy(parse(proxy))
            .unwrap()
            .with_hold_times(HoldTimes {
                first: Duration::from_secs(60),
                max: Duration::from_secs(120),
            })
            .with_innertube_origin(&format!("http://127.0.0.1:{}", direct.addr.port()))
    };

    // youtube_proxy works: the pool is not touched.
    let yt = with_proxy(&yp.url());
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap().route,
        YtRoute::Proxy
    );
    assert_eq!(p1.proxy.tunnels(), 0);

    // youtube_proxy refused too (held: direct is not tried): the pool resolves it.
    yp_behind.set(REFUSE);
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
    assert_eq!(yt.direct_hold(), Some(Duration::from_secs(60)), "hold kept");

    // Not held, both refused: the error lists every route.
    p1.behind.set(REFUSE);
    yt.end_direct_hold();
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(
        e.starts_with(&format!("{NO_AUDIO_URL}direct: "))
            && e.contains("; through youtube_proxy: ")
            && e.contains("; through pool proxy #1: "),
        "{e}"
    );
    assert_no_secret(&e, p1.proxy.addr);

    // youtube_proxy answers about the video after a direct refusal: no pool.
    pool.end_rest(1);
    p1.behind.set(OK);
    yp_behind.set(AGE);
    yt.end_direct_hold();
    let tunnels = p1.proxy.tunnels();
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.contains("confirm your age") && !e.contains("pool"), "{e}");
    assert_eq!(p1.proxy.tunnels(), tunnels);

    // youtube_proxy cannot be reached after a direct refusal: the pool resolves it.
    let yt = with_proxy(&format!("socks5://{}", dead_proxy().await));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
}

/// A track on pool proxy 1 whose proxy leaves the list: its next download fails with an error the
/// streams handle like an expired url (403), and the url resolved again comes from the first
/// route; the track's downloads follow it there.
#[tokio::test]
async fn a_track_whose_pool_proxy_leaves_resolves_again() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let p1 = pool_proxy("V1", &direct).await;
    let p2 = pool_proxy("V2", &direct).await;
    let pool = pool_of(&[&p1, &p2]);
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
    let cell = RouteCell::new(u.route);
    let d = Downloader::new(Config::default())
        .unwrap()
        .with_proxy_pool(pool.clone())
        .on_route(cell.clone());
    assert_eq!(download(&d, &u.url).await.unwrap(), file());

    // Proxy 1 leaves the list.
    pool.set(true, vec![(2, parse(&p2.proxy.url()))]);
    let before = p1.behind.count("/videoplayback");
    let e = download(&d, &u.url).await.unwrap_err();
    assert!(e.contains("a pool proxy left the pool"), "{e}");
    assert_eq!(
        rl_youtube::source::Recovery::of(&e),
        rl_youtube::source::Recovery::Expired
    );
    let r = d
        .range(u.url.parse().unwrap(), 0, 9)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        rl_youtube::source::Recovery::of(&r),
        rl_youtube::source::Recovery::Expired
    );
    assert_eq!(
        p1.behind.count("/videoplayback"),
        before,
        "proxy 1 used after it left"
    );

    // What the track's refresher does: resolve again (direct works now) and switch the route.
    direct.set(OK);
    let u2 = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u2.route, YtRoute::Direct);
    cell.set(u2.route);
    assert_eq!(download(&d, &u2.url).await.unwrap(), file());

    // The pool switched off: the same for a track on proxy 2.
    direct.set(REFUSE);
    let u3 = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u3.route, YtRoute::Pool(2));
    cell.set(u3.route);
    assert_eq!(download(&d, &u3.url).await.unwrap(), file());
    pool.set(false, vec![]);
    let e = download(&d, &u3.url).await.unwrap_err();
    assert!(
        e.contains("a pool proxy left the pool") && e.contains("403"),
        "{e}"
    );
    // And a resolve now fails as it did before the pool.
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap_err(),
        refused_direct()
    );
}

/// A stream already open on pool proxy 1 stops before its next request once the proxy leaves
/// the pool (with the error that makes the track resolve its url again), instead of playing on
/// through it.
#[tokio::test]
async fn an_open_stream_stops_when_its_pool_proxy_leaves() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let p1 = pool_proxy("V1", &direct).await;
    let pool = pool_of(&[&p1]);
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(1));
    let d = Downloader::new(Config {
        chunk: 100,
        ..Config::default()
    })
    .unwrap()
    .with_proxy_pool(pool.clone())
    .on_route(RouteCell::new(u.route));
    let mut s = d.stream_sized(u.url.parse().unwrap(), 0, Some(FILE_LEN as u64));
    let mut got = s.next_chunk().await.unwrap().unwrap().to_vec();
    pool.set(true, vec![]);
    let e = loop {
        match s.next_chunk().await {
            Some(Ok(b)) => got.extend_from_slice(&b),
            Some(Err(e)) => break e.to_string(),
            None => panic!("the stream played on to the end"),
        }
    };
    assert!(e.contains("a pool proxy left the pool"), "{e}");
    // At most the requests already under way finished.
    assert!(got.len() <= 300, "{}", got.len());
    assert_eq!(got, file()[..got.len()]);
}

/// A SOCKS5 proxy (no authentication) that opens every tunnel and closes it at once: the proxy
/// works, but YouTube is never reached through it.
async fn tunnel_then_close() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut g = [0u8; 2];
                c.read_exact(&mut g).await.ok()?;
                let mut m = vec![0u8; g[1] as usize];
                c.read_exact(&mut m).await.ok()?;
                c.write_all(&[5, 0]).await.ok()?;
                let mut req = [0u8; 4];
                c.read_exact(&mut req).await.ok()?;
                let n = match req[3] {
                    3 => c.read_u8().await.ok()? as usize + 2,
                    _ => 6,
                };
                let mut rest = vec![0u8; n];
                c.read_exact(&mut rest).await.ok()?;
                c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                drop(c);
                Some(())
            });
        }
    });
    addr
}

/// A pool proxy that opens the tunnel but never gets an answer from YouTube is unreachable (not a
/// video answer): counted, it rests 10 min, and the second pick resolves.
#[tokio::test]
async fn a_pool_proxy_that_cannot_reach_youtube_is_unreachable() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let closing = tunnel_then_close().await;
    let p2 = pool_proxy("V2", &direct).await;
    let pool = Arc::new(ProxyPool::new());
    pool.set(
        true,
        vec![
            (1, parse(&format!("socks5h://{closing}"))),
            (2, parse(&p2.proxy.url())),
        ],
    );
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(2));
    let s = pool.stats(1).unwrap();
    assert_eq!((s.unreachable, s.refused, s.ok), (1, 0, 0));
    assert_eq!(s.resting, Some(Duration::from_secs(10 * 60)));
    assert_eq!(pool.stats(2).unwrap().ok, 1);
}

/// A proxy's id never changes how an error is read: with ids 12, 1403 and 2404 the same failures
/// give the same error text and the same [`rl_youtube::source::Recovery`], in downloads and in
/// the pool's counters.
#[tokio::test]
async fn proxy_ids_do_not_change_how_errors_are_read() {
    use rl_youtube::source::Recovery;
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    let dead = dead_proxy().await;
    let refusing = pool_proxy("VR", &direct).await;
    refusing.behind.set(REFUSE);
    let url = format!("http://127.0.0.1:{}/videoplayback?id=1", direct.addr.port());
    let mut seen: Vec<(String, String, String)> = Vec::new();
    for id in [12u32, 1403, 2404] {
        let pool = Arc::new(ProxyPool::new());
        pool.set(true, vec![(id, parse(&format!("socks5h://{dead}")))]);
        let d = Downloader::new(Config {
            retries: 0,
            ..Config::default()
        })
        .unwrap()
        .with_proxy_pool(pool.clone())
        .on_route(RouteCell::new(YtRoute::Pool(id)));
        // The proxy cannot be reached.
        let unreachable = download(&d, &url).await.unwrap_err();
        assert_eq!(
            Recovery::of(&unreachable),
            Recovery::Failed,
            "{unreachable}"
        );
        // YouTube refuses the proxy's address.
        pool.set(true, vec![(id, parse(&refusing.proxy.url()))]);
        let refused = download(&d, &url).await.unwrap_err();
        assert_eq!(Recovery::of(&refused), Recovery::Expired, "{refused}");
        // The proxy left the pool.
        pool.set(true, vec![]);
        let gone = download(&d, &url).await.unwrap_err();
        assert_eq!(Recovery::of(&gone), Recovery::Expired, "{gone}");
        for e in [&unreachable, &refused, &gone] {
            assert!(!e.contains(&id.to_string()), "{e}");
        }
        seen.push((unreachable, refused, gone));

        // In a resolve: unreachable and refused are counted as such.
        direct.set(REFUSE);
        let pool = Arc::new(ProxyPool::new());
        pool.set(
            true,
            vec![
                (id, parse(&format!("socks5h://{dead}"))),
                (id + 1, parse(&refusing.proxy.url())),
            ],
        );
        let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
        yt.resolve_audio_url(VIDEO).await.unwrap_err();
        let s = pool.stats(id).unwrap();
        assert_eq!((s.unreachable, s.refused), (1, 0), "id {id}");
        let s = pool.stats(id + 1).unwrap();
        assert_eq!((s.unreachable, s.refused), (0, 1), "id {}", id + 1);
        direct.set(OK);
    }
    // The dead proxy's own error (an OS message, "early eof", …) differs between tries; the text
    // up to it is the same.
    let strip = |e: &str| e.split("pool proxy: ").next().unwrap_or(e).to_owned();
    for (u, r, g) in &seen[1..] {
        assert_eq!(strip(u), strip(&seen[0].0));
        assert_eq!(r, &seen[0].1);
        assert_eq!(g, &seen[0].2);
    }
}

/// Every log line of this test binary, at every level (all tests: they run at once).
static LOGS: Mutex<String> = Mutex::new(String::new());

/// The subscriber writing into [`LOGS`] (process-wide: a scoped one misses callsites another
/// test's thread met first).
struct Captured;

struct Visitor<'a>(&'a mut String);

impl tracing::field::Visit for Visitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl tracing::Subscriber for Captured {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, a: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        a.record(&mut Visitor(&mut LOGS.lock().unwrap()));
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, v: &tracing::span::Record<'_>) {
        v.record(&mut Visitor(&mut LOGS.lock().unwrap()));
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let mut line = String::new();
        e.record(&mut Visitor(&mut line));
        let mut s = LOGS.lock().unwrap();
        s.push_str(&line);
        s.push('\n');
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Every log line (at every level, of every test here that ran so far): ids, never an address or
/// credentials of a pool proxy. The expected lines are there.
#[tokio::test]
async fn logs_name_pool_proxies_by_id_only() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let dead = dead_proxy().await;
    let p2 = pool_proxy("V2", &direct).await;
    let pool = Arc::new(ProxyPool::new());
    pool.set(
        true,
        vec![
            (1, parse(&format!("http://us%40er:s3cret%3Apw@{dead}"))),
            (2, parse(&p2.proxy.url())),
        ],
    );
    let yt = youtube(&direct, &pool, &Arc::new(Health::default()));
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Pool(2));
    let d = Downloader::new(Config::default())
        .unwrap()
        .with_proxy_pool(pool.clone())
        .on_route(RouteCell::new(u.route));
    assert_eq!(download(&d, &u.url).await.unwrap(), file());
    p2.behind.set(REFUSE);
    pool.end_rest(1);
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    pool.set(false, vec![]);
    let text = LOGS.lock().unwrap().clone();
    for line in [
        "proxy pool: 2 proxies, on",
        "YouTube audio through pool proxy id=1",
        "YouTube audio through pool proxy id=2",
        "pool proxy id=1 rests for 10 min: it cannot be reached",
        "pool proxy id=2 rests for 30 min: YouTube refuses it",
        "route=\"pool\" pool_id=2",
        "proxy pool: 0 proxies, off",
    ] {
        assert!(text.contains(line), "{line:?} not in:\n{text}");
    }
    assert_no_secret(&text, dead);
    assert_no_secret(&text, p2.proxy.addr);
    assert!(!format!("{pool:?}").contains("127.0.0.1"));
}
