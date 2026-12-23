//! `youtube_proxy` end to end, on local fake servers: audio urls are resolved directly first and
//! through the proxy only when YouTube refuses the direct address; the proxy route has its own
//! visitor id and its downloads go through the proxy too. (Its own test binary: the outbound
//! settings are process-wide; every test here has its own servers and YouTube client.)

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use rl_youtube::download::{Config, Downloader};
use rl_youtube::http::Http;
use rl_youtube::innertube::Client;
use rl_youtube::outbound::{self, Proxy, RouteCell, Settings, YtRoute};
use rl_youtube::youtube::{HoldTimes, YouTube};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const VIDEO: &str = "dQw4w9WgXcQ";
const FILE_LEN: usize = 1000;

fn file() -> Vec<u8> {
    (0..FILE_LEN).map(|i| (i % 251) as u8).collect()
}

/// Every host through the proxy route's proxy (the fake servers are on 127.0.0.1), and no
/// global `proxy` / `ip_block`.
fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        outbound::install(Settings {
            proxy: None,
            planner: None,
            all_hosts: true,
        })
        .unwrap();
    });
}

/// How a fake YouTube answers.
const OK: u8 = 0;
/// The stream url answers 403 (YouTube refusing the address).
const REFUSE: u8 = 1;
/// The player says the video is age-restricted (about the video, not the address).
const AGE: u8 = 2;
/// The player's bot check.
const BOT: u8 = 3;
/// The player answers HTTP 429.
const BUSY: u8 = 4;

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    visitor: Option<String>,
}

/// A fake YouTube: InnerTube search (gives the visitor id), player, and the stream url.
struct FakeYouTube {
    addr: SocketAddr,
    mode: Arc<AtomicU8>,
    seen: Arc<Mutex<Vec<Seen>>>,
    knobs: Arc<Knobs>,
}

/// More behaviour of a fake YouTube.
#[derive(Default)]
struct Knobs {
    /// Each visitor request gets a new id: `<visitor>1`, `<visitor>2`, …
    numbered: AtomicBool,
    /// Search and player answers wait this long (ms), so concurrent requests overlap.
    delay_ms: AtomicU64,
    searches: AtomicUsize,
    /// Player requests being answered now, and the most at once.
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl FakeYouTube {
    /// `visitor`: the visitor id it gives; `stream`: where its player sends the audio.
    async fn start(visitor: &'static str, stream: Option<SocketAddr>) -> FakeYouTube {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let stream = stream.unwrap_or(addr);
        let mode = Arc::new(AtomicU8::new(OK));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let knobs = Arc::new(Knobs::default());
        let (m, s, k) = (mode.clone(), seen.clone(), knobs.clone());
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                tokio::spawn(serve(c, visitor, stream, m.clone(), s.clone(), k.clone()));
            }
        });
        FakeYouTube {
            addr,
            mode,
            seen,
            knobs,
        }
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }

    fn count(&self, path: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path.starts_with(path))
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
            .filter(|s| s.method == "POST" && s.path.starts_with("/youtubei/v1/player"))
            .map(|s| s.visitor.clone())
            .collect()
    }
}

async fn serve(
    mut c: TcpStream,
    visitor: &'static str,
    stream: SocketAddr,
    mode: Arc<AtomicU8>,
    seen: Arc<Mutex<Vec<Seen>>>,
    knobs: Arc<Knobs>,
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
        let mut lines = head.lines();
        let first: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
        let (method, path) = (first[0].to_owned(), first[1].to_owned());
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
        seen.lock().unwrap().push(Seen {
            method: method.clone(),
            path: path.clone(),
            visitor: header("x-goog-visitor-id"),
        });
        let mode = mode.load(Ordering::SeqCst);
        let delay = Duration::from_millis(knobs.delay_ms.load(Ordering::SeqCst));
        let is_player = path.starts_with("/youtubei/v1/player");
        if is_player {
            let now = knobs.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            knobs.max_in_flight.fetch_max(now, Ordering::SeqCst);
        }
        if is_player || path.starts_with("/youtubei/v1/search") {
            tokio::time::sleep(delay).await;
        }
        if is_player {
            knobs.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        // A player answer carries the session it was asked in.
        let sent_visitor = header("x-goog-visitor-id");
        let (status, extra, body): (u16, String, Vec<u8>) = if path
            .starts_with("/youtubei/v1/search")
        {
            let n = knobs.searches.fetch_add(1, Ordering::SeqCst) + 1;
            let id = if knobs.numbered.load(Ordering::SeqCst) {
                format!("{visitor}{n}")
            } else {
                visitor.to_owned()
            };
            let b = format!(r#"{{"responseContext":{{"visitorData":"{id}"}}}}"#);
            (200, String::new(), b.into_bytes())
        } else if path.starts_with("/youtubei/v1/player") {
            let playability = match mode {
                AGE => r#"{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}"#,
                BOT => {
                    r#"{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you're not a bot"}"#
                }
                _ => r#"{"status":"OK"}"#,
            };
            let session = sent_visitor.unwrap_or_else(|| visitor.to_owned());
            let b = format!(
                r#"{{"responseContext":{{"visitorData":"{session}"}},"playabilityStatus":{playability},"videoDetails":{{"videoId":"{VIDEO}","title":"T","author":"A","lengthSeconds":"10","isLive":false}},"streamingData":{{"adaptiveFormats":[{{"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","bitrate":800,"contentLength":"{FILE_LEN}","url":"http://{stream}/videoplayback?id=1"}}]}}}}"#
            );
            if mode == BUSY {
                (429, String::new(), Vec::new())
            } else {
                (200, String::new(), b.into_bytes())
            }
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
                let b = b.min(FILE_LEN - 1);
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
            "HTTP/1.1 {status} X\r\n{extra}content-length: {}\r\n\r\n",
            body.len()
        );
        if c.write_all(reply.as_bytes()).await.is_err() || c.write_all(&body).await.is_err() {
            return;
        }
    }
}

/// A SOCKS5 proxy (no authentication) that sends every tunnel to `upstream`, whatever was
/// asked: the other end of the proxy, another address. Records the targets asked for.
struct FakeProxy {
    addr: SocketAddr,
    tunnels: Arc<AtomicUsize>,
    targets: Arc<Mutex<Vec<String>>>,
}

async fn socks5(upstream: SocketAddr) -> FakeProxy {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let tunnels = Arc::new(AtomicUsize::new(0));
    let targets = Arc::new(Mutex::new(Vec::new()));
    let (t, g) = (tunnels.clone(), targets.clone());
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let (t, g) = (t.clone(), g.clone());
            tokio::spawn(async move {
                let mut greeting = [0u8; 2];
                c.read_exact(&mut greeting).await.unwrap();
                let mut methods = vec![0u8; greeting[1] as usize];
                c.read_exact(&mut methods).await.unwrap();
                c.write_all(&[5, 0]).await.unwrap();
                let mut req = [0u8; 4];
                c.read_exact(&mut req).await.unwrap();
                let target = match req[3] {
                    1 => {
                        let mut a = [0u8; 6];
                        c.read_exact(&mut a).await.unwrap();
                        format!(
                            "ip {}.{}.{}.{}:{}",
                            a[0],
                            a[1],
                            a[2],
                            a[3],
                            u16::from_be_bytes([a[4], a[5]])
                        )
                    }
                    3 => {
                        let n = c.read_u8().await.unwrap() as usize;
                        let mut a = vec![0u8; n + 2];
                        c.read_exact(&mut a).await.unwrap();
                        format!(
                            "name {}:{}",
                            String::from_utf8_lossy(&a[..n]),
                            u16::from_be_bytes([a[n], a[n + 1]])
                        )
                    }
                    other => panic!("address type {other}"),
                };
                g.lock().unwrap().push(target);
                let mut up = TcpStream::connect(upstream).await.unwrap();
                c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                t.fetch_add(1, Ordering::SeqCst);
                tokio::io::copy_bidirectional(&mut c, &mut up).await.ok();
            });
        }
    });
    FakeProxy {
        addr,
        tunnels,
        targets,
    }
}

/// A proxy that is broken: it takes connections and hangs up at once (the handshake fails).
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

/// The direct fake YouTube, the one behind the proxy (whose stream urls name the direct one, so
/// a download over the wrong route would land on the direct server), and the proxy.
async fn servers() -> (FakeYouTube, FakeYouTube, FakeProxy) {
    let direct = FakeYouTube::start("VD", None).await;
    let behind = FakeYouTube::start("VP", Some(direct.addr)).await;
    let proxy = socks5(behind.addr).await;
    (direct, behind, proxy)
}

/// A YouTube client on the fake servers: `origin` for InnerTube, two clients that need no player
/// script, `youtube_proxy` = `proxy` (plain `socks5://`: names must still reach it).
fn youtube(origin: &str, proxy: SocketAddr, hold: HoldTimes) -> YouTube {
    YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::VisionOs, Client::AndroidVr])
        .with_youtube_proxy(Proxy::parse(&format!("socks5://{proxy}")).unwrap())
        .unwrap()
        .with_hold_times(hold)
        .with_innertube_origin(origin)
}

fn long_hold() -> HoldTimes {
    HoldTimes {
        first: Duration::from_secs(60),
        max: Duration::from_secs(120),
    }
}

/// (a) and (g): direct refused on the probe → the proxy route resolves it, with its own visitor
/// id; the audio is downloaded through the proxy too.
#[tokio::test]
async fn a_refused_direct_address_falls_back_to_the_proxy() {
    setup();
    let (direct, behind, proxy) = servers().await;
    direct.set(REFUSE);
    let origin = format!("http://localhost:{}", direct.addr.port());
    let yt = youtube(&origin, proxy.addr, long_hold());

    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Proxy);
    assert_eq!(yt.route_label(u.route), Some("proxy"));
    assert_eq!(yt.direct_hold(), Some(Duration::from_secs(60)));
    // Direct: both clients asked and probed (403).
    assert_eq!(direct.count("/youtubei/v1/player"), 2);
    assert_eq!(direct.count("/videoplayback"), 2);
    // The proxy's side saw the player request and the probe.
    assert_eq!(behind.count("/youtubei/v1/player"), 1);
    assert_eq!(behind.count("/videoplayback"), 1);
    // The proxy got host names, not addresses resolved here (InnerTube's `localhost`), even
    // though it is a plain socks5:// proxy.
    let name = format!("name localhost:{}", direct.addr.port());
    assert!(
        proxy.targets.lock().unwrap().contains(&name),
        "{:?}",
        proxy.targets.lock().unwrap()
    );

    // (g) A visitor id per route, each used on its own route only. The direct one was refused,
    // so it is forgotten (the next direct pass takes a new one).
    assert_eq!(yt.innertube().visitor(), None);
    assert_eq!(
        yt.proxy_innertube().unwrap().visitor().as_deref(),
        Some("VP")
    );
    assert!(
        direct
            .player_visitors()
            .iter()
            .all(|v| v.as_deref() == Some("VD"))
    );
    assert_eq!(behind.player_visitors(), vec![Some("VP".to_owned())]);

    // The download of that url goes through the proxy as well.
    let downloads_direct = direct.count("/videoplayback");
    let tunnels = proxy.tunnels.load(Ordering::SeqCst);
    let d = Downloader::new(Config::default())
        .unwrap()
        .with_youtube_proxy(Proxy::parse(&format!("socks5://{}", proxy.addr)).unwrap())
        .unwrap()
        .on_route(RouteCell::new(u.route));
    let mut s = d.stream_sized(u.url.parse().unwrap(), 0, u.format.content_length);
    let mut got = Vec::new();
    while let Some(c) = s.next_chunk().await {
        got.extend_from_slice(&c.unwrap());
    }
    assert_eq!(got, file());
    assert_eq!(direct.count("/videoplayback"), downloads_direct);
    assert_eq!(behind.count("/videoplayback"), 2);
    assert!(proxy.tunnels.load(Ordering::SeqCst) > tunnels);
    // A range request (seek, Cues) too.
    let r = d.range(u.url.parse().unwrap(), 10, 19).await.unwrap();
    assert_eq!(r, file()[10..20]);
    assert_eq!(direct.count("/videoplayback"), downloads_direct);

    // The same downloader on the direct route does not use the proxy's connections.
    let direct_route = d.on_route(RouteCell::new(YtRoute::Direct));
    let mut s = direct_route.stream_sized(u.url.parse().unwrap(), 0, Some(FILE_LEN as u64));
    let e = s.next_chunk().await.unwrap().unwrap_err();
    assert!(e.to_string().contains("403"), "{e}");
    assert_eq!(direct.count("/videoplayback"), downloads_direct + 1);
}

/// (b) While direct is held, a resolve goes straight to the proxy.
#[tokio::test]
async fn b_held_direct_is_not_tried() {
    setup();
    let (direct, behind, proxy) = servers().await;
    direct.set(REFUSE);
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    );
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap().route,
        YtRoute::Proxy
    );
    let before = direct.total();
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Proxy);
    assert_eq!(direct.total(), before, "direct was touched during the hold");
    assert_eq!(behind.count("/youtubei/v1/player"), 2);
}

/// (c) When the hold ends, direct is tried once: a refusal doubles the hold (up to the most), a
/// success clears it and the next hold starts from the first length again.
#[tokio::test]
async fn c_hold_ends_doubles_and_clears() {
    setup();
    let (direct, _behind, proxy) = servers().await;
    direct.set(REFUSE);
    let min = |n: u64| Duration::from_secs(n * 60);
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        HoldTimes {
            first: min(15),
            max: min(50),
        },
    );
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(yt.direct_hold(), Some(min(15)));
    // The hold runs out (no real waiting: ended by hand).
    yt.end_direct_hold();
    assert_eq!(yt.direct_hold(), None);
    assert_eq!(yt.last_direct_hold(), Some(min(15)));

    // Direct is tried once and refused again: twice as long.
    let before = direct.count("/youtubei/v1/player");
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap().route,
        YtRoute::Proxy
    );
    assert!(direct.count("/youtubei/v1/player") > before, "direct tried");
    assert_eq!(yt.direct_hold(), Some(min(30)));
    yt.end_direct_hold();
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(yt.direct_hold(), Some(min(50)), "at most `max`");
    yt.end_direct_hold();

    // Direct works again: the hold is gone.
    direct.set(OK);
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Direct);
    assert_eq!(yt.route_label(u.route), Some("direct"));
    assert_eq!(yt.direct_hold(), None);
    assert_eq!(yt.last_direct_hold(), None);

    // The next refusal starts from the first length.
    direct.set(REFUSE);
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(yt.direct_hold(), Some(min(15)));
}

/// A track's downloader follows its url to the other route when the refresher resolves it
/// there (as `rl-player` does: one `RouteCell` for the downloader and the refresher).
#[tokio::test]
async fn a_track_downloader_follows_a_route_change() {
    setup();
    let (direct, behind, proxy) = servers().await;
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    );
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Direct);
    let cell = RouteCell::new(u.route);
    let d = Downloader::new(Config::default())
        .unwrap()
        .with_youtube_proxy(Proxy::parse(&format!("socks5://{}", proxy.addr)).unwrap())
        .unwrap()
        .on_route(cell.clone());
    let fetch = |url: String| {
        let d = d.clone();
        async move {
            let mut s = d.stream_sized(url.parse().unwrap(), 0, Some(FILE_LEN as u64));
            let mut got = Vec::new();
            while let Some(c) = s.next_chunk().await {
                got.extend_from_slice(&c.unwrap());
            }
            got
        }
    };
    let direct_before = direct.count("/videoplayback");
    assert_eq!(fetch(u.url.clone()).await, file());
    assert_eq!(direct.count("/videoplayback"), direct_before + 1);
    assert_eq!(behind.count("/videoplayback"), 0);

    // The url stops working; resolved again, it comes over the proxy.
    direct.set(REFUSE);
    let u2 = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u2.route, YtRoute::Proxy);
    cell.set(u2.route);
    let (direct_before, behind_before) = (
        direct.count("/videoplayback"),
        behind.count("/videoplayback"),
    );
    assert_eq!(fetch(u2.url).await, file());
    assert_eq!(direct.count("/videoplayback"), direct_before);
    assert_eq!(behind.count("/videoplayback"), behind_before + 1);
}

/// (d) The proxy down while direct is held: direct is tried for that resolve too; when both
/// fail the error lists both.
#[tokio::test]
async fn d_a_dead_proxy_falls_back_to_direct() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        dead_proxy().await,
        long_hold(),
    );
    // Direct refused, the proxy cannot be reached: both listed, direct held.
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.starts_with(rl_youtube::youtube::NO_AUDIO_URL), "{e}");
    assert!(e.contains("direct: ") && e.contains("403"), "{e}");
    assert!(e.contains("through youtube_proxy: "), "{e}");
    assert!(e.contains("youtube_proxy cannot be reached"), "{e}");
    assert_eq!(yt.direct_hold(), Some(Duration::from_secs(60)));

    // Held, the proxy still down: direct is tried anyway.
    let before = direct.count("/youtubei/v1/player");
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(direct.count("/youtubei/v1/player") > before, "direct tried");
    assert!(
        e.contains("direct: ") && e.contains("through youtube_proxy: "),
        "{e}"
    );

    // Direct works again: its url is used and the hold ends.
    direct.set(OK);
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Direct);
    assert_eq!(yt.direct_hold(), None);
}

/// (e) An answer about the video (age-restricted) fails on direct alone: the proxy is not
/// contacted and nothing is held. A bot check and a 429 do switch.
#[tokio::test]
async fn e_video_problems_do_not_use_the_proxy() {
    setup();
    let (direct, behind, proxy) = servers().await;
    direct.set(AGE);
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    );
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.contains("confirm your age"), "{e}");
    assert!(!e.contains("youtube_proxy"), "{e}");
    assert_eq!(proxy.tunnels.load(Ordering::SeqCst), 0);
    assert_eq!(behind.total(), 0);
    assert_eq!(yt.direct_hold(), None);

    for mode in [BOT, BUSY] {
        let (direct, _behind, proxy) = servers().await;
        direct.set(mode);
        let yt = youtube(
            &format!("http://127.0.0.1:{}", direct.addr.port()),
            proxy.addr,
            long_hold(),
        );
        let u = yt.resolve_audio_url(VIDEO).await.unwrap();
        assert_eq!(u.route, YtRoute::Proxy, "mode {mode}");
        assert!(yt.direct_hold().is_some());
    }
}

/// Without `youtube_proxy` nothing changes: one route, no `route` in the logs, the old error.
#[tokio::test]
async fn without_youtube_proxy_there_is_one_route() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.set(REFUSE);
    let yt = YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::VisionOs])
        .with_innertube_origin(&format!("http://127.0.0.1:{}", direct.addr.port()));
    assert!(yt.proxy_innertube().is_none());
    assert_eq!(yt.route_label(YtRoute::Direct), None);
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(
        e,
        format!(
            "{}VISIONOS: url does not stream (HTTP 403 Forbidden near the end)",
            rl_youtube::youtube::NO_AUDIO_URL
        )
    );
    direct.set(OK);
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Direct);
}

/// A YouTube client without `youtube_proxy`, on one fake server, with one client.
fn plain_youtube(server: &FakeYouTube) -> YouTube {
    YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::VisionOs])
        .with_innertube_origin(&format!("http://127.0.0.1:{}", server.addr.port()))
}

/// Many resolves at once on a new client (a restart restoring its players): one visitor request,
/// and at most `RESOLVES_PER_ROUTE` player requests at a time; every resolve finishes.
#[tokio::test]
async fn a_burst_shares_one_visitor_request_and_waits_its_turn() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.knobs.delay_ms.store(50, Ordering::SeqCst);
    let yt = plain_youtube(&direct);
    let mut all = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let yt = yt.clone();
        all.spawn(async move { yt.resolve_audio_url(VIDEO).await });
    }
    let mut done = 0;
    while let Some(r) = all.join_next().await {
        assert_eq!(r.unwrap().unwrap().route, YtRoute::Direct);
        done += 1;
    }
    assert_eq!(done, 10);
    assert_eq!(
        direct.count("/youtubei/v1/search"),
        1,
        "one visitor request"
    );
    assert_eq!(direct.count("/youtubei/v1/player"), 10);
    assert_eq!(
        direct.knobs.max_in_flight.load(Ordering::SeqCst),
        rl_youtube::youtube::RESOLVES_PER_ROUTE
    );
    assert!(
        direct
            .player_visitors()
            .iter()
            .all(|v| v.as_deref() == Some("VD"))
    );
}

/// Starts two resolves that hold both permits of the direct route (the fake answers slowly) and
/// waits until both are asking YouTube.
async fn hold_both_permits(
    yt: &YouTube,
    server: &FakeYouTube,
) -> tokio::task::JoinSet<Result<rl_youtube::youtube::AudioUrl, String>> {
    let mut slow = tokio::task::JoinSet::new();
    for _ in 0..rl_youtube::youtube::RESOLVES_PER_ROUTE {
        let yt = yt.clone();
        slow.spawn(async move { yt.resolve_audio_url(VIDEO).await });
    }
    while server.knobs.in_flight.load(Ordering::SeqCst) < rl_youtube::youtube::RESOLVES_PER_ROUTE {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    slow
}

/// With both permits taken, a third resolve that waits longer than the queue limit goes to
/// `youtube_proxy` when there is one and fails as busy when there is none:
/// YouTube is not asked, the proxy is not tried, nothing is held or renewed, and the error is not
/// a YouTube answer. With a free permit, the limit changes nothing.
#[tokio::test]
async fn a_resolve_that_waits_too_long_for_its_turn_fails_as_busy() {
    setup();
    let (direct, behind, proxy) = servers().await;
    direct.knobs.numbered.store(true, Ordering::SeqCst);
    direct.knobs.delay_ms.store(400, Ordering::SeqCst);
    let health = Arc::new(rl_youtube::health::Health::default());
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    )
    .with_session_renewal(Duration::ZERO)
    .with_resolve_queue_wait(Duration::from_millis(50))
    .with_health(health.clone());

    let mut slow = hold_both_permits(&yt, &direct).await;
    let players = direct.count("/youtubei/v1/player");
    // The direct queue stays full: the second route is asked instead of failing, without a hold.
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Proxy);
    assert_eq!(
        direct.count("/youtubei/v1/player"),
        players,
        "YouTube asked"
    );
    assert_eq!(yt.direct_hold(), None);
    assert_eq!(yt.innertube().visitor().as_deref(), Some("VD1"), "renewed");
    while let Some(r) = slow.join_next().await {
        assert_eq!(r.unwrap().unwrap().route, YtRoute::Direct);
    }
    let h = yt.health();
    assert_eq!(h.queue_timeouts, 1);
    assert_eq!(h.failed, 0);
    assert_eq!(h.resolved_direct, 2);
    assert_eq!(h.resolved_proxy, 1);
    assert_eq!((h.holds, h.renewals), (0, 0));

    // A free permit: the short limit does not matter.
    let u = yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(u.route, YtRoute::Direct);
    assert_eq!(yt.health().queue_timeouts, 1);

    // Direct held, the proxy route's queue full: busy too, and direct is not tried.
    direct.knobs.delay_ms.store(0, Ordering::SeqCst);
    direct.set(REFUSE);
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap().route,
        YtRoute::Proxy
    );
    assert!(yt.direct_hold().is_some());
    behind.knobs.delay_ms.store(400, Ordering::SeqCst);
    let mut slow = hold_both_permits(&yt, &behind).await;
    let direct_before = direct.total();
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.starts_with(rl_youtube::youtube::QUEUE_BUSY), "{e}");
    assert_eq!(
        direct.total(),
        direct_before,
        "direct tried during the hold"
    );
    while let Some(r) = slow.join_next().await {
        assert_eq!(r.unwrap().unwrap().route, YtRoute::Proxy);
    }
    let h = yt.health();
    assert_eq!((h.queue_timeouts, h.failed, h.holds), (2, 1, 1));

    // Without `youtube_proxy` the same.
    let plain = FakeYouTube::start("VO", None).await;
    plain.knobs.delay_ms.store(400, Ordering::SeqCst);
    let yt = plain_youtube(&plain)
        .with_resolve_queue_wait(Duration::from_millis(50))
        .with_health(Arc::new(rl_youtube::health::Health::default()));
    let mut slow = hold_both_permits(&yt, &plain).await;
    let e = yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert!(e.starts_with(rl_youtube::youtube::QUEUE_BUSY), "{e}");
    assert!(
        e.ends_with("2 songs were already waiting; try again"),
        "{e}"
    );
    assert!(!e.starts_with(rl_youtube::youtube::NO_AUDIO_URL), "{e}");
    assert_eq!(rl_youtube::youtube::explain(&e), None);
    while let Some(r) = slow.join_next().await {
        r.unwrap().unwrap();
    }
    assert_eq!(yt.health().queue_timeouts, 1);
}

/// The health counters: resolves by route and client, failures, holds and session renewals.
#[tokio::test]
async fn health_counts_resolves_holds_and_renewals() {
    setup();
    let (direct, _behind, proxy) = servers().await;
    let health = Arc::new(rl_youtube::health::Health::default());
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    )
    .with_health(health.clone());

    yt.resolve_audio_url(VIDEO).await.unwrap();
    let h = health.snapshot();
    assert_eq!((h.resolved_direct, h.resolved_proxy, h.failed), (1, 0, 0));
    assert_eq!(h.by_client, vec![("VISIONOS", 1)]);

    // Direct refused: a renewal on direct, a hold, the proxy resolves it.
    direct.set(REFUSE);
    assert_eq!(
        yt.resolve_audio_url(VIDEO).await.unwrap().route,
        YtRoute::Proxy
    );
    let h = health.snapshot();
    assert_eq!((h.resolved_direct, h.resolved_proxy), (1, 1));
    assert_eq!((h.holds, h.renewals), (1, 1));
    assert_eq!(h.by_client, vec![("VISIONOS", 2)]);

    // Held: straight to the proxy, no new hold.
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(health.snapshot().holds, 1);
    assert_eq!(health.snapshot().resolved_proxy, 2);

    // About the video: a failure, nothing else.
    let (direct, _behind, proxy) = servers().await;
    direct.set(AGE);
    let health = Arc::new(rl_youtube::health::Health::default());
    let yt = youtube(
        &format!("http://127.0.0.1:{}", direct.addr.port()),
        proxy.addr,
        long_hold(),
    )
    .with_health(health.clone());
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(
        health.snapshot(),
        rl_youtube::health::HealthSnapshot {
            failed: 1,
            ..Default::default()
        }
    );
    // Another client than the first: counted by its own name.
    let other = FakeYouTube::start("VA", None).await;
    let health = Arc::new(rl_youtube::health::Health::default());
    let yt = YouTube::new(Http::youtube().unwrap(), None)
        .with_client_order(vec![Client::AndroidVr])
        .with_innertube_origin(&format!("http://127.0.0.1:{}", other.addr.port()))
        .with_health(health.clone());
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(health.snapshot().by_client, vec![("ANDROID_VR", 1)]);
    assert_eq!(
        health.snapshot().json()["byClient"],
        serde_json::json!({"ANDROID_VR": 1})
    );
}

/// A refused pass forgets the visitor id: the next pass takes a new one. Not again within the
/// interval (the flagged id is kept); after it, again. The error text stays as it was.
#[tokio::test]
async fn a_refused_session_is_renewed_at_most_once_per_interval() {
    setup();
    let direct = FakeYouTube::start("VD", None).await;
    direct.knobs.numbered.store(true, Ordering::SeqCst);
    direct.set(REFUSE);
    let yt = plain_youtube(&direct);
    let last_visitor = || direct.player_visitors().last().cloned().flatten();
    let refused = format!(
        "{}VISIONOS: url does not stream (HTTP 403 Forbidden near the end)",
        rl_youtube::youtube::NO_AUDIO_URL
    );

    assert_eq!(yt.resolve_audio_url(VIDEO).await.unwrap_err(), refused);
    assert_eq!(last_visitor().as_deref(), Some("VD1"));
    assert_eq!(yt.innertube().visitor(), None, "renewed");

    // A new session; refused again within the interval: kept.
    assert_eq!(yt.resolve_audio_url(VIDEO).await.unwrap_err(), refused);
    assert_eq!(last_visitor().as_deref(), Some("VD2"));
    assert_eq!(yt.innertube().visitor().as_deref(), Some("VD2"));
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(last_visitor().as_deref(), Some("VD2"));
    assert_eq!(direct.count("/youtubei/v1/search"), 2);

    // The interval is over: the next refusal renews again.
    yt.end_session_renewal_wait();
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(yt.innertube().visitor(), None);
    direct.set(OK);
    yt.resolve_audio_url(VIDEO).await.unwrap();
    assert_eq!(last_visitor().as_deref(), Some("VD3"));
    assert_eq!(direct.count("/youtubei/v1/search"), 3);

    // The interval is injectable; a video problem (not a refusal) renews nothing.
    let other = FakeYouTube::start("VO", None).await;
    other.knobs.numbered.store(true, Ordering::SeqCst);
    other.set(REFUSE);
    let yt = plain_youtube(&other).with_session_renewal(Duration::ZERO);
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(yt.innertube().visitor(), None);
    other.set(AGE);
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(yt.innertube().visitor().as_deref(), Some("VO3"));
    yt.resolve_audio_url(VIDEO).await.unwrap_err();
    assert_eq!(other.count("/youtubei/v1/search"), 3);
}
