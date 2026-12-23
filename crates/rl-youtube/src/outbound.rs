//! How outgoing source connections are made: straight, through a proxy (`proxy`), or from an
//! address of an IP block (`ip_block`, [`crate::route`]). Every HTTP client of the sources
//! ([`crate::http::Http`], [`crate::download::Downloader`], [`crate::fetch::Fetcher`]) connects
//! through [`Connector`], which reads the settings [`install`]ed once at startup. Discord voice
//! is not affected: it is not a source request.
//!
//! Proxies: `http://[user:pass@]host:port` (a `CONNECT` tunnel, also for plain `http://` urls),
//! `socks5://…` (host names resolved here) and `socks5h://…` (resolved by the proxy). When a
//! client only allows public addresses ([`crate::guard`]), the host name is always resolved and
//! checked here and the proxy is given the address, so the guard holds through the proxy too.
//!
//! `localhost` and non-public addresses (a yt-cipher on 127.0.0.1, the hosted key service, a
//! radio on the LAN) are always reached directly: a remote proxy could not reach them, and an
//! address of a public block cannot send to them.
//!
//! The route planner, as in Lavalink, is for YouTube only ([`is_youtube_host`]): other sources
//! connect the normal way, so a 429 from another site (or from a server a user links to) never
//! marks a block address failing.
//!
//! `youtube_proxy` ([`install_youtube_proxy`]) is a fallback for YouTube audio only: a track is
//! resolved over the direct connection first and only goes through the proxy when YouTube
//! refuses the direct address ([`crate::youtube::YouTube::with_youtube_proxy`]). The route is
//! per track ([`YtRoute`]); the proxy route has its own clients ([`Connector::youtube_proxy`]),
//! so a connection of one route never serves the other.
//!
//! The proxy pool of hosted servers ([`crate::pool`]) is a third route of YouTube audio: each pool
//! proxy has clients of its own ([`Connector::pool_proxy`]), reaches YouTube's hosts by name like
//! `youtube_proxy`, and is named only by its id in errors ("pool proxy #12").

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::Uri;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tower_service::Service;

use crate::guard::GuardedResolver;
use crate::route::RoutePlanner;

/// Time for one connection (DNS, TCP and the proxy handshake together).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Http,
    /// SOCKS5, host names resolved here.
    Socks5,
    /// SOCKS5, host names resolved by the proxy.
    Socks5h,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    /// User name and password, if the proxy asks for them.
    pub credentials: Option<(String, String)>,
}

impl std::fmt::Debug for Proxy {
    // Never the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl std::fmt::Display for Proxy {
    /// `socks5://host:port` (without the user name and password, for logs).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = match self.kind {
            ProxyKind::Http => "http",
            ProxyKind::Socks5 => "socks5",
            ProxyKind::Socks5h => "socks5h",
        };
        if self.host.contains(':') {
            write!(f, "{scheme}://[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{scheme}://{}:{}", self.host, self.port)
        }
    }
}

impl Proxy {
    /// `http://user:pass@host:port`, `socks5://host:port` or `socks5h://…` (the port is needed;
    /// `%xx` in the user name and password is decoded).
    pub fn parse(s: &str) -> Result<Proxy, String> {
        let s = s.trim();
        let (scheme, rest) = s
            .split_once("://")
            .ok_or("proxy must look like http://host:port or socks5://host:port")?;
        let kind = match scheme.to_ascii_lowercase().as_str() {
            "http" => ProxyKind::Http,
            "socks5" => ProxyKind::Socks5,
            "socks5h" => ProxyKind::Socks5h,
            "https" => {
                return Err("https:// proxies are not supported; use http:// or socks5://".into());
            }
            other => {
                return Err(format!(
                    "unknown proxy type {other:?} (http, socks5 or socks5h)"
                ));
            }
        };
        let rest = rest.trim_end_matches('/');
        if rest.contains('/') {
            return Err("proxy must not have a path".into());
        }
        let (credentials, hostport) = match rest.rsplit_once('@') {
            Some((auth, hp)) => {
                let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
                (
                    Some((
                        crate::innertube::percent_decode(user),
                        crate::innertube::percent_decode(pass),
                    )),
                    hp,
                )
            }
            None => (None, rest),
        };
        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let (h, p) = v6.split_once(']').ok_or("proxy: missing ']'")?;
            (h, p.strip_prefix(':').unwrap_or(""))
        } else {
            hostport.rsplit_once(':').unwrap_or((hostport, ""))
        };
        if host.is_empty() {
            return Err("proxy has no host".into());
        }
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("proxy needs a port, like socks5://127.0.0.1:1080")?;
        if credentials
            .as_ref()
            .is_some_and(|(u, p)| kind != ProxyKind::Http && (u.len() > 255 || p.len() > 255))
        {
            return Err("SOCKS5 user name and password must be at most 255 bytes".into());
        }
        Ok(Proxy {
            kind,
            host: host.to_owned(),
            port,
            credentials,
        })
    }
}

/// The outgoing-connection settings: at most one of the two.
#[derive(Debug, Default)]
pub struct Settings {
    pub proxy: Option<Proxy>,
    pub planner: Option<RoutePlanner>,
    /// Use the proxy / the block for every host, `localhost`, non-public addresses and (for the
    /// block) non-YouTube hosts too: for tests, whose servers are all on 127.0.0.1.
    pub all_hosts: bool,
}

/// YouTube's own hosts: the ones the route planner sends from block addresses.
pub fn is_youtube_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    [
        "youtube.com",
        "googlevideo.com",
        "youtube-nocookie.com",
        "youtubei.googleapis.com",
        "ytimg.com",
    ]
    .iter()
    .any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

/// `localhost`, or a literal address that is not public.
fn is_local_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.parse::<IpAddr>()
            .is_ok_and(|ip| !crate::guard::is_public(ip))
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Sets the outgoing-connection settings, once (a second call is an error). Until then every
/// connection goes straight; clients already made follow the settings from then on.
pub fn install(settings: Settings) -> Result<(), String> {
    if settings.proxy.is_some() && settings.planner.is_some() {
        return Err("proxy and ip_block cannot be used together".into());
    }
    if YOUTUBE_PROXY.get().is_some() && (settings.proxy.is_some() || settings.planner.is_some()) {
        return Err(YOUTUBE_PROXY_ALONE.into());
    }
    SETTINGS
        .set(settings)
        .map_err(|_| "outgoing connection settings were already set".to_string())
}

pub fn proxy() -> Option<&'static Proxy> {
    SETTINGS.get()?.proxy.as_ref()
}

const YOUTUBE_PROXY_ALONE: &str =
    "youtube_proxy cannot be used together with proxy or ip_block (pick one)";

static YOUTUBE_PROXY: OnceLock<Proxy> = OnceLock::new();

/// Sets `youtube_proxy`, once: the proxy YouTube audio falls back to when YouTube refuses the
/// direct address. Not together with `proxy` or `ip_block`. Clients made after this
/// ([`crate::download::shared`], the YouTube client) use it.
pub fn install_youtube_proxy(proxy: Proxy) -> Result<(), String> {
    if self::proxy().is_some() || planner().is_some() {
        return Err(YOUTUBE_PROXY_ALONE.into());
    }
    YOUTUBE_PROXY
        .set(proxy)
        .map_err(|_| "youtube_proxy was already set".to_string())
}

/// `youtube_proxy`, if set ([`install_youtube_proxy`]).
pub fn youtube_proxy() -> Option<&'static Proxy> {
    YOUTUBE_PROXY.get()
}

/// The way one YouTube track's requests go: the player request, the probe and every download of
/// its audio url use the route that resolved it (YouTube binds a stream url to the address that
/// asked for it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YtRoute {
    /// The normal connection.
    #[default]
    Direct,
    /// Through `youtube_proxy`.
    Proxy,
    /// Through the pool proxy with this id ([`crate::pool`]).
    Pool(u32),
}

impl YtRoute {
    /// `direct`, `proxy` or `pool` (logs).
    pub fn name(self) -> &'static str {
        match self {
            YtRoute::Direct => "direct",
            YtRoute::Proxy => "proxy",
            YtRoute::Pool(_) => "pool",
        }
    }

    /// The pool proxy's id, for a pool route.
    pub fn pool_id(self) -> Option<u32> {
        match self {
            YtRoute::Pool(id) => Some(id),
            _ => None,
        }
    }
}

/// The route of one track, shared by its downloader ([`crate::download::Downloader::on_route`])
/// and the refresher of its url: when the url is resolved again over another route, the
/// downloads that follow switch with it. On a pool route it also holds that proxy's clients
/// once the track downloads through them, so they are not evicted while it plays.
#[derive(Clone, Default)]
pub struct RouteCell(Arc<std::sync::Mutex<CellState>>);

#[derive(Default)]
struct CellState {
    route: YtRoute,
    client: Option<Arc<crate::pool::PoolClient>>,
}

impl std::fmt::Debug for RouteCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RouteCell").field(&self.get()).finish()
    }
}

impl RouteCell {
    pub fn new(route: YtRoute) -> Self {
        RouteCell(Arc::new(std::sync::Mutex::new(CellState {
            route,
            client: None,
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CellState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self) -> YtRoute {
        self.lock().route
    }

    pub fn set(&self, route: YtRoute) {
        let mut s = self.lock();
        if s.route != route {
            s.client = None;
        }
        s.route = route;
    }

    /// The clients of pool proxy `id` this track holds, unless the proxy left the pool.
    pub(crate) fn pool_client(&self, id: u32) -> Option<Arc<crate::pool::PoolClient>> {
        let mut s = self.lock();
        if s.client.as_ref().is_some_and(|c| c.is_gone()) {
            s.client = None;
        }
        s.client.clone().filter(|c| c.id() == id)
    }

    /// The track holds `client` while its route is that proxy.
    pub(crate) fn hold(&self, client: Arc<crate::pool::PoolClient>) {
        let mut s = self.lock();
        if s.route == YtRoute::Pool(client.id()) {
            s.client = Some(client);
        }
    }
}

/// Where `youtube_proxy` connects for `host`: always the name (the proxy resolves it), whatever
/// the proxy's scheme. This server may have no IPv6; a name resolved here would hand the proxy an
/// IPv4 address and defeat its purpose. Only a literal address is handed on as an address.
fn youtube_proxy_target(host: &str, port: u16) -> Target {
    match host.parse::<IpAddr>() {
        Ok(ip) => Target::Addr(SocketAddr::new(ip, port)),
        Err(_) => Target::Name(host.to_owned(), port),
    }
}

pub fn planner() -> Option<&'static RoutePlanner> {
    SETTINGS.get()?.planner.as_ref()
}

/// The local address a response came over, when it was picked by the route planner (found in
/// the response's extensions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route(pub IpAddr);

/// Called with every source response: a 429 over a planner-picked address marks that address
/// failing. `true` when it did (worth retrying: the next connection leaves from another one).
pub fn note(status: hyper::StatusCode, extensions: &hyper::http::Extensions) -> bool {
    if status != hyper::StatusCode::TOO_MANY_REQUESTS {
        return false;
    }
    match (planner(), extensions.get::<Route>()) {
        (Some(p), Some(Route(ip))) => {
            p.mark_failing(*ip);
            true
        }
        _ => false,
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// An error with its causes (`client error (Connect): proxy …: connection refused`): hyper's
/// own text stops at "client error (Connect)", which says nothing about a proxy or a block.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let part = s.to_string();
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        source = s.source();
    }
    text
}

/// hyper connector for the source clients. `public_only`: see [`crate::guard`].
#[derive(Clone)]
pub struct Connector {
    resolver: GuardedResolver,
    /// The normal way (hyper's connector: IPv6 and IPv4 raced, like before the proxy existed).
    direct: HttpConnector<GuardedResolver>,
    public_only: bool,
    /// The proxy route of `youtube_proxy` ([`Connector::youtube_proxy`]).
    via: Option<YoutubeProxy>,
}

/// The proxy of a proxy-route connector, and a count of the connections it could not open.
#[derive(Clone)]
struct YoutubeProxy {
    proxy: Arc<Proxy>,
    failures: Arc<AtomicU64>,
    /// How errors name it: `None` is `proxy <scheme://host:port>` (`youtube_proxy`); a pool
    /// proxy is named by its id only ("pool proxy #12").
    label: Option<Arc<str>>,
}

impl YoutubeProxy {
    fn name(&self) -> String {
        match &self.label {
            Some(l) => l.to_string(),
            None => format!("proxy {}", self.proxy),
        }
    }
}

impl Connector {
    pub fn new(public_only: bool) -> Self {
        let mut direct = HttpConnector::new_with_resolver(GuardedResolver::new(public_only));
        direct.enforce_http(false);
        direct.set_connect_timeout(Some(CONNECT_TIMEOUT));
        Connector {
            resolver: GuardedResolver::new(public_only),
            direct,
            public_only,
            via: None,
        }
    }

    /// A connector of the `youtube_proxy` route: YouTube's hosts are reached through `proxy`,
    /// always by name ([`youtube_proxy_target`]); other hosts the normal way. Every connection
    /// the proxy could not open (TCP, handshake, timeout) adds one to `failures`.
    pub fn youtube_proxy(public_only: bool, proxy: Proxy, failures: Arc<AtomicU64>) -> Self {
        Connector {
            via: Some(YoutubeProxy {
                proxy: Arc::new(proxy),
                failures,
                label: None,
            }),
            ..Connector::new(public_only)
        }
    }

    /// A connector of a pool proxy ([`crate::pool`]): like [`Connector::youtube_proxy`], but its
    /// errors say "pool proxy", never its address, nor its id (download errors are classified by
    /// their text: an id like 1403 must not read as a 403).
    pub fn pool_proxy(public_only: bool, proxy: Proxy, failures: Arc<AtomicU64>) -> Self {
        Connector {
            via: Some(YoutubeProxy {
                proxy: Arc::new(proxy),
                failures,
                label: Some("pool proxy".into()),
            }),
            ..Connector::new(public_only)
        }
    }

    /// The `youtube_proxy` route's proxy, if `host` goes through it.
    fn via_for(&self, host: &str) -> Option<&YoutubeProxy> {
        let all_hosts = SETTINGS.get().is_some_and(|s| s.all_hosts);
        self.via
            .as_ref()
            .filter(|_| all_hosts || (is_youtube_host(host) && !is_local_host(host)))
    }
}

/// The host of a url, without IPv6 brackets.
fn uri_host(uri: &Uri) -> Option<String> {
    Some(
        uri.host()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    )
}

impl Service<Uri> for Connector {
    type Response = Conn;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Conn, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let this = self.clone();
        let via = uri_host(&uri).and_then(|h| this.via_for(&h).cloned());
        Box::pin(async move {
            tokio::time::timeout(CONNECT_TIMEOUT, this.connect(uri))
                .await
                .map_err(|_| match via {
                    Some(v) => {
                        v.failures.fetch_add(1, Ordering::Relaxed);
                        BoxError::from(format!("{}: connect timeout", v.name()))
                    }
                    None => BoxError::from("connect timeout"),
                })?
        })
    }
}

impl Connector {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, BoxError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            // `check_uri` already refused a non-public literal when `public_only`.
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let name: Name = host
            .parse()
            .map_err(|_| format!("bad host name {host:?}"))?;
        let mut resolver = self.resolver.clone();
        let addrs = resolver.call(name).await?;
        Ok(addrs.map(|a| SocketAddr::new(a.ip(), port)).collect())
    }

    async fn connect(mut self, uri: Uri) -> Result<Conn, BoxError> {
        let host = uri_host(&uri).ok_or("url has no host")?;
        let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
            Some("https") => 443,
            _ => 80,
        });
        if let Some(v) = self.via_for(&host) {
            let target = youtube_proxy_target(&host, port);
            return match open_tunnel(&v.proxy, &v.name(), &target).await {
                Ok(stream) => Ok(Conn::new(stream, None)),
                Err((e, proxy_itself)) => {
                    // Only the proxy's own failures: a target it cannot reach is not a dead proxy.
                    if proxy_itself {
                        v.failures.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e.into())
                }
            };
        }
        let all_hosts = SETTINGS.get().is_some_and(|s| s.all_hosts);
        let local = !all_hosts && is_local_host(&host);
        if let Some(proxy) = proxy().filter(|_| !local) {
            let target = if self.public_only || proxy.kind == ProxyKind::Socks5 {
                let addr = *self
                    .resolve(&host, port)
                    .await?
                    .first()
                    .ok_or_else(|| format!("{host} has no address"))?;
                Target::Addr(addr)
            } else {
                Target::Name(host, port)
            };
            let stream = through_proxy(proxy, &target).await?;
            return Ok(Conn::new(stream, None));
        }
        if let Some(planner) = planner().filter(|_| all_hosts || is_youtube_host(&host)) {
            let v6 = planner.block().is_v6();
            let fitting: Vec<SocketAddr> = self
                .resolve(&host, port)
                .await?
                .into_iter()
                .filter(|a| a.is_ipv6() == v6)
                .filter(|a| all_hosts || crate::guard::is_public(a.ip()))
                .collect();
            if let Some(&addr) = fitting.first() {
                let local = planner.pick();
                let socket = if v6 {
                    TcpSocket::new_v6()?
                } else {
                    TcpSocket::new_v4()?
                };
                socket.bind(SocketAddr::new(local, 0)).map_err(|e| {
                    format!("cannot send from {local} (ip_block): {e}; is the block routed to this server?")
                })?;
                let stream = socket.connect(addr).await?;
                return Ok(Conn::new(stream, Some((local, planner))));
            }
        }
        let io = self.direct.call(uri).await?;
        Ok(Conn::new(io.into_inner(), None))
    }
}

/// Where the proxy should connect.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Addr(SocketAddr),
    Name(String, u16),
}

impl Target {
    /// `host:port` for `CONNECT` (IPv6 in brackets).
    fn authority(&self) -> String {
        match self {
            Target::Addr(a) => a.to_string(),
            Target::Name(h, p) => format!("{h}:{p}"),
        }
    }
}

async fn through_proxy(proxy: &Proxy, target: &Target) -> Result<TcpStream, BoxError> {
    open_tunnel(proxy, &format!("proxy {proxy}"), target)
        .await
        .map_err(|(e, _)| BoxError::from(e))
}

/// A tunnel through `proxy`, named `name` in errors. The error says whether the proxy itself
/// failed (no connection, a broken or refused handshake) rather than the target it was asked for.
async fn open_tunnel(
    proxy: &Proxy,
    name: &str,
    target: &Target,
) -> Result<TcpStream, (String, bool)> {
    let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|e| (format!("{name}: {e}"), true))?;
    let result = match proxy.kind {
        ProxyKind::Http => http_connect(&mut stream, proxy, target).await,
        ProxyKind::Socks5 | ProxyKind::Socks5h => socks5(&mut stream, proxy, target).await,
    };
    result.map_err(|e| match e {
        Handshake::Proxy(e) => (format!("{name}: {e}"), true),
        Handshake::Target(e) => (format!("{name}: {e}"), false),
    })?;
    Ok(stream)
}

/// A failed proxy handshake.
enum Handshake {
    /// The proxy itself: the connection broke, it is not that kind of proxy, credentials refused.
    Proxy(String),
    /// The proxy answered but would not or could not reach the target.
    Target(String),
}

impl From<String> for Handshake {
    fn from(e: String) -> Self {
        Handshake::Proxy(e)
    }
}

impl From<&str> for Handshake {
    fn from(e: &str) -> Self {
        Handshake::Proxy(e.to_owned())
    }
}

async fn http_connect(s: &mut TcpStream, proxy: &Proxy, target: &Target) -> Result<(), Handshake> {
    let authority = target.authority();
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((user, pass)) = &proxy.credentials {
        request.push_str("Proxy-Authorization: Basic ");
        request.push_str(&base64(format!("{user}:{pass}").as_bytes()));
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    s.write_all(request.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    // Read the answer up to the blank line, one byte at a time: nothing after it may be eaten
    // (it is the start of the tunnel).
    let mut head = Vec::with_capacity(256);
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err("CONNECT answer too long".into());
        }
        let b = s.read_u8().await.map_err(|e| format!("CONNECT: {e}"))?;
        head.push(b);
    }
    let line = String::from_utf8_lossy(&head);
    let line = line.lines().next().unwrap_or("");
    let code = line.split_whitespace().nth(1).unwrap_or("");
    match code {
        "200" => Ok(()),
        "407" => Err("the proxy wants a user name and password (407)".into()),
        _ => Err(Handshake::Target(format!("CONNECT refused: {line}"))),
    }
}

async fn socks5(s: &mut TcpStream, proxy: &Proxy, target: &Target) -> Result<(), Handshake> {
    let io = |e: io::Error| e.to_string();
    let greeting: &[u8] = if proxy.credentials.is_some() {
        &[5, 2, 0, 2]
    } else {
        &[5, 1, 0]
    };
    s.write_all(greeting).await.map_err(io)?;
    let mut reply = [0u8; 2];
    s.read_exact(&mut reply).await.map_err(io)?;
    if reply[0] != 5 {
        return Err("not a SOCKS5 proxy".into());
    }
    match reply[1] {
        0 => {}
        2 => {
            let (user, pass) = proxy
                .credentials
                .as_ref()
                .ok_or("the proxy wants a user name and password")?;
            let mut auth = vec![1, user.len() as u8];
            auth.extend_from_slice(user.as_bytes());
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass.as_bytes());
            s.write_all(&auth).await.map_err(io)?;
            s.read_exact(&mut reply).await.map_err(io)?;
            if reply[1] != 0 {
                return Err("user name or password refused".into());
            }
        }
        0xff => return Err("no accepted authentication method".into()),
        m => return Err(format!("unsupported authentication method {m}").into()),
    }
    let mut request = vec![5, 1, 0];
    let port = match target {
        Target::Addr(a) => {
            match a.ip() {
                IpAddr::V4(v) => {
                    request.push(1);
                    request.extend_from_slice(&v.octets());
                }
                IpAddr::V6(v) => {
                    request.push(4);
                    request.extend_from_slice(&v.octets());
                }
            }
            a.port()
        }
        Target::Name(h, p) => {
            if h.len() > 255 {
                return Err("host name too long for SOCKS5".into());
            }
            request.push(3);
            request.push(h.len() as u8);
            request.extend_from_slice(h.as_bytes());
            *p
        }
    };
    request.extend_from_slice(&port.to_be_bytes());
    s.write_all(&request).await.map_err(io)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await.map_err(io)?;
    if head[1] != 0 {
        return Err(Handshake::Target(match head[1] {
            1 => "general failure".into(),
            2 => "connection not allowed by the proxy's rules".into(),
            3 => "network unreachable".into(),
            4 => "host unreachable".into(),
            5 => "connection refused".into(),
            6 => "TTL expired".into(),
            7 => "command not supported".into(),
            8 => "address type not supported".into(),
            c => format!("error {c}"),
        }));
    }
    // The bound address, which is not needed: read past it.
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => usize::from(s.read_u8().await.map_err(io)?),
        t => return Err(format!("unknown address type {t}").into()),
    } + 2;
    let mut rest = vec![0u8; skip];
    s.read_exact(&mut rest).await.map_err(io)?;
    Ok(())
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A connection made by [`Connector`]. When it left from a planner address that later got a
/// 429, the next write fails, so a pooled connection is not reused from the failing address.
pub struct Conn {
    io: TokioIo<TcpStream>,
    route: Option<(IpAddr, &'static RoutePlanner)>,
    generation: u64,
}

impl Conn {
    fn new(stream: TcpStream, route: Option<(IpAddr, &'static RoutePlanner)>) -> Self {
        let generation = route.map_or(0, |(_, p)| p.generation());
        Conn {
            io: TokioIo::new(stream),
            route,
            generation,
        }
    }

    fn failing(&mut self) -> bool {
        let Some((ip, planner)) = self.route else {
            return false;
        };
        let g = planner.generation();
        if g == self.generation {
            return false;
        }
        self.generation = g;
        planner.is_failing(ip)
    }
}

impl Connection for Conn {
    fn connected(&self) -> Connected {
        let c = Connected::new();
        match self.route {
            Some((ip, _)) => c.extra(Route(ip)),
            None => c,
        }
    }
}

impl Read for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl Write for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.failing() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "this connection's address got a 429",
            )));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.failing() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "this connection's address got a 429",
            )));
        }
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_proxies() {
        let p = Proxy::parse("socks5h://us%40er:p%3Ass@proxy.example:1080").unwrap();
        assert_eq!(p.kind, ProxyKind::Socks5h);
        assert_eq!(p.host, "proxy.example");
        assert_eq!(p.port, 1080);
        assert_eq!(p.credentials, Some(("us@er".into(), "p:ss".into())));
        assert_eq!(p.to_string(), "socks5h://proxy.example:1080");
        assert!(!format!("{p:?}").contains("p:ss"));
        let v6 = Proxy::parse("http://[2001:db8::1]:3128/").unwrap();
        assert_eq!(v6.host, "2001:db8::1");
        assert_eq!(v6.to_string(), "http://[2001:db8::1]:3128");
        assert!(Proxy::parse("http://host").is_err());
        assert!(Proxy::parse("ftp://host:21").is_err());
        assert!(Proxy::parse("https://host:443").is_err());
        assert!(Proxy::parse("host:8080").is_err());
        assert!(Proxy::parse("http://host:8080/path").is_err());
    }

    #[test]
    fn youtube_hosts() {
        for h in [
            "youtube.com",
            "www.youtube.com",
            "music.youtube.com",
            "rr3---sn-abc.googlevideo.com",
            "youtubei.googleapis.com",
            "i.ytimg.com",
        ] {
            assert!(is_youtube_host(h), "{h}");
        }
        for h in [
            "api.spotify.com",
            "itunes.apple.com",
            "notyoutube.com",
            "youtube.com.evil.example",
            "googleapis.com",
        ] {
            assert!(!is_youtube_host(h), "{h}");
        }
    }

    #[test]
    fn youtube_proxy_gets_the_name() {
        // Never resolved here, whatever the proxy's scheme.
        assert_eq!(
            youtube_proxy_target("rr3---sn-abc.googlevideo.com", 443),
            Target::Name("rr3---sn-abc.googlevideo.com".into(), 443)
        );
        assert_eq!(
            youtube_proxy_target("2001:db8::1", 443),
            Target::Addr("[2001:db8::1]:443".parse().unwrap())
        );
        // Only YouTube's hosts take the proxy route (this test binary never installs settings,
        // so `all_hosts` is off as in production).
        let c = Connector::youtube_proxy(
            false,
            Proxy::parse("socks5h://192.168.0.10:1080").unwrap(),
            Default::default(),
        );
        for h in [
            "rr1---sn-x.googlevideo.com",
            "www.youtube.com",
            "youtubei.googleapis.com",
        ] {
            assert!(c.via_for(h).is_some(), "{h}");
        }
        for h in ["api.spotify.com", "127.0.0.1", "localhost", "example.com"] {
            assert!(c.via_for(h).is_none(), "{h}");
        }
        assert!(Connector::new(false).via_for("www.youtube.com").is_none());
        let cell = RouteCell::new(YtRoute::Proxy);
        let shared = cell.clone();
        assert_eq!(shared.get(), YtRoute::Proxy);
        cell.set(YtRoute::Direct);
        assert_eq!(shared.get(), YtRoute::Direct);
        assert_eq!(RouteCell::default().get(), YtRoute::Direct);
        // A pool route carries its proxy's id.
        cell.set(YtRoute::Pool(12));
        assert_eq!(shared.get(), YtRoute::Pool(12));
        assert_eq!(shared.get().pool_id(), Some(12));
        assert_eq!(YtRoute::Pool(12).name(), "pool");
        assert_eq!(format!("{shared:?}"), "RouteCell(Pool(12))");
    }

    /// A pool proxy's errors say "pool proxy": never its address, user name or password.
    #[tokio::test]
    async fn pool_proxy_errors_name_no_address() {
        // A port nothing listens on, and a proxy that hangs up at once.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((c, _)) = dead.accept().await {
                drop(c);
            }
        });
        for addr in [closed_addr, dead_addr] {
            let failures: Arc<AtomicU64> = Default::default();
            let mut c = Connector::pool_proxy(
                false,
                Proxy::parse(&format!("socks5h://us%40er:s3cret@{addr}")).unwrap(),
                failures.clone(),
            );
            let e = match c.call("https://www.youtube.com/".parse().unwrap()).await {
                Ok(_) => panic!("connected through a dead proxy"),
                Err(e) => error_chain(&*e),
            };
            assert!(e.starts_with("pool proxy: "), "{e}");
            assert!(
                !e.contains("127.0.0.1") && !e.contains(&addr.port().to_string()),
                "{e}"
            );
            assert!(!e.contains("s3cret") && !e.contains("us@er"), "{e}");
            assert_eq!(failures.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn local_hosts() {
        for h in [
            "localhost",
            "LOCALHOST.",
            "x.localhost",
            "127.0.0.1",
            "192.168.0.20",
            "::1",
            "fd00::5",
        ] {
            assert!(is_local_host(h), "{h}");
        }
        for h in [
            "youtube.com",
            "8.8.8.8",
            "2606:4700::1111",
            "localhost.example",
        ] {
            assert!(!is_local_host(h), "{h}");
        }
    }

    #[test]
    fn base64_matches() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b""), "");
    }

    /// A tiny SOCKS5 server (with user/password) that tunnels to `target`.
    async fn socks_server(target: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut g = [0u8; 4];
            c.read_exact(&mut g).await.unwrap();
            assert_eq!(g, [5, 2, 0, 2]);
            c.write_all(&[5, 2]).await.unwrap();
            let mut auth = vec![0u8; 2];
            c.read_exact(&mut auth).await.unwrap();
            let mut user = vec![0u8; auth[1] as usize];
            c.read_exact(&mut user).await.unwrap();
            let pl = c.read_u8().await.unwrap();
            let mut pass = vec![0u8; pl as usize];
            c.read_exact(&mut pass).await.unwrap();
            assert_eq!((user.as_slice(), pass.as_slice()), (&b"u"[..], &b"p"[..]));
            c.write_all(&[1, 0]).await.unwrap();
            let mut req = [0u8; 4];
            c.read_exact(&mut req).await.unwrap();
            let len = c.read_u8().await.unwrap();
            let mut name = vec![0u8; len as usize + 2];
            c.read_exact(&mut name).await.unwrap();
            c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            let mut up = TcpStream::connect(target).await.unwrap();
            tokio::io::copy_bidirectional(&mut c, &mut up).await.ok();
            name
        });
        (addr, task)
    }

    #[tokio::test]
    async fn socks5h_tunnel_sends_the_name() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = echo.accept().await.unwrap();
            let mut b = [0u8; 5];
            s.read_exact(&mut b).await.unwrap();
            s.write_all(&b).await.unwrap();
        });
        let (addr, task) = socks_server(echo_addr).await;
        let proxy = Proxy::parse(&format!("socks5h://u:p@{addr}")).unwrap();
        let mut s = through_proxy(&proxy, &Target::Name("music.example".into(), 443))
            .await
            .unwrap();
        s.write_all(b"hello").await.unwrap();
        let mut back = [0u8; 5];
        s.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"hello");
        drop(s);
        let name = task.await.unwrap();
        assert_eq!(&name[..13], b"music.example");
        assert_eq!(u16::from_be_bytes([name[13], name[14]]), 443);
    }

    #[tokio::test]
    async fn http_connect_with_credentials() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(c.read_u8().await.unwrap());
            }
            // The tunnel starts right after the answer.
            c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\nTUNNEL")
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        });
        let proxy = Proxy::parse(&format!("http://user:pass@{addr}")).unwrap();
        let target = Target::Addr("[2001:db8::1]:443".parse().unwrap());
        let mut s = through_proxy(&proxy, &target).await.unwrap();
        let mut first = [0u8; 6];
        s.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"TUNNEL");
        let head = server.await.unwrap();
        assert!(
            head.starts_with("CONNECT [2001:db8::1]:443 HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
    }

    /// A proxy that answers "host unreachable" worked: only its own failures count.
    #[tokio::test]
    async fn a_refused_target_is_not_a_dead_proxy() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let mut g = [0u8; 3];
                if c.read_exact(&mut g).await.is_err() {
                    continue;
                }
                c.write_all(&[5, 0]).await.unwrap();
                let mut req = [0u8; 4];
                c.read_exact(&mut req).await.unwrap();
                let n = c.read_u8().await.unwrap() as usize;
                let mut rest = vec![0u8; n + 2];
                c.read_exact(&mut rest).await.unwrap();
                c.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            }
        });
        let proxy = Proxy::parse(&format!("socks5h://{addr}")).unwrap();
        let (e, itself) = open_tunnel(&proxy, "proxy", &Target::Name("a.example".into(), 443))
            .await
            .unwrap_err();
        assert!(e.contains("host unreachable") && !itself, "{e}");
        // A proxy that hangs up at once: the proxy itself.
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((c, _)) = dead.accept().await {
                drop(c);
            }
        });
        let proxy = Proxy::parse(&format!("socks5h://{dead_addr}")).unwrap();
        let (_, itself) = open_tunnel(&proxy, "proxy", &Target::Name("a.example".into(), 443))
            .await
            .unwrap_err();
        assert!(itself);
    }

    #[tokio::test]
    async fn http_connect_refused() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut b = [0u8; 64];
            let _ = c.read(&mut b).await;
            c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = Proxy::parse(&format!("http://{addr}")).unwrap();
        let e = through_proxy(&proxy, &Target::Name("a.example".into(), 443))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("407"), "{e}");
    }
}
