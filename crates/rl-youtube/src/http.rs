//! Small HTTPS helpers (InnerTube JSON requests, yt-cipher). Bodies are small; read in full.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode, Uri};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use tower_service::Service;
use tracing::debug;

use crate::outbound::Connector;

/// Largest response body (the player script is ~3 MB).
const MAX_BODY: usize = 16 * 1024 * 1024;

/// How long an idle connection to YouTube is kept for reuse ([`Http::youtube`]). A new connection
/// to YouTube costs 85-105 ms (TCP and TLS); bots often search minutes apart. YouTube closes an
/// idle connection itself somewhere between 150 and 300 s (measured 08.12.2026: reused after
/// 150 s, gone after 300 s); staying under that keeps a request from landing on a closing
/// connection. Other servers may close sooner, so [`Http::new`] keeps hyper's default.
const YOUTUBE_POOL_IDLE: Duration = Duration::from_secs(140);
/// hyper's default idle time, for every other server.
const POOL_IDLE: Duration = Duration::from_secs(90);

/// Redirects followed for one GET at most.
pub const MAX_REDIRECTS: usize = 5;

/// Where a redirect response points: the `Location` of a 301/302/303/307/308, made absolute
/// against `base`. `None` for any other response (or a redirect without a usable `Location`).
pub fn redirect_target(
    base: &str,
    status: StatusCode,
    headers: &hyper::HeaderMap,
) -> Option<String> {
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = headers.get(hyper::header::LOCATION)?.to_str().ok()?.trim();
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_owned());
    }
    let base: Uri = base.parse().ok()?;
    let origin = format!("{}://{}", base.scheme_str()?, base.authority()?);
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("{}://{rest}", base.scheme_str()?));
    }
    if location.starts_with('/') {
        return Some(format!("{origin}{location}"));
    }
    // Relative to the current path.
    let path = base.path();
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    Some(format!("{origin}{dir}{location}"))
}

/// Log target for connection and request timings (host and path only, never the query).
const TIMING_LOG: &str = "rl_youtube::http";

/// Connector wrapper that logs how long opening a connection took (TCP and TLS together).
#[derive(Clone)]
struct Timed<C>(C);

impl<C> Service<Uri> for Timed<C>
where
    C: Service<Uri>,
    C::Future: Send + 'static,
    C::Response: Send + 'static,
    C::Error: Send + 'static,
{
    type Response = C::Response;
    type Error = C::Error;
    type Future = Pin<Box<dyn Future<Output = Result<C::Response, C::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), C::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let host = uri.host().unwrap_or_default().to_owned();
        let start = Instant::now();
        let connecting = self.0.call(uri);
        Box::pin(async move {
            let r = connecting.await;
            debug!(target: TIMING_LOG, host, ok = r.is_ok(), ms = start.elapsed().as_millis() as u64, "connection opened");
            r
        })
    }
}

#[derive(Clone)]
pub struct Http {
    client: Client<Timed<HttpsConnector<Connector>>, Full<Bytes>>,
    timeout: Duration,
    /// A client of the `youtube_proxy` route ([`Http::youtube_proxy`]): the connections its proxy
    /// could not open.
    proxy_failures: Option<Arc<AtomicU64>>,
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    /// Response headers (e.g. Spotify `Retry-After`).
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
    /// The route planner address the response came over, if one was picked.
    pub route: Option<std::net::IpAddr>,
}

impl Response {
    pub fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body).map_err(|e| format!("not JSON ({}): {e}", self.status))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Http {
    pub fn new() -> Result<Self, String> {
        Self::with_pool_idle(POOL_IDLE)
    }

    /// A client for YouTube's own servers (InnerTube, the player script): idle connections are
    /// kept longer ([`YOUTUBE_POOL_IDLE`]).
    pub fn youtube() -> Result<Self, String> {
        Self::with_pool_idle(YOUTUBE_POOL_IDLE)
    }

    /// Like [`Http::youtube`], for the `youtube_proxy` route: YouTube's hosts are reached through
    /// `proxy` ([`Connector::youtube_proxy`]), on a connection pool of its own.
    pub fn youtube_proxy(proxy: crate::outbound::Proxy) -> Result<Self, String> {
        let failures = Arc::new(AtomicU64::new(0));
        let mut h = Self::with_connector(
            YOUTUBE_POOL_IDLE,
            Connector::youtube_proxy(false, proxy, failures.clone()),
        )?;
        h.proxy_failures = Some(failures);
        Ok(h)
    }

    /// Like [`Http::youtube_proxy`], for a pool proxy ([`crate::pool`]): its errors say "pool
    /// proxy", never its address or id ([`Connector::pool_proxy`]).
    pub fn youtube_pool(proxy: crate::outbound::Proxy) -> Result<Self, String> {
        let failures = Arc::new(AtomicU64::new(0));
        let mut h = Self::with_connector(
            YOUTUBE_POOL_IDLE,
            Connector::pool_proxy(false, proxy, failures.clone()),
        )?;
        h.proxy_failures = Some(failures);
        Ok(h)
    }

    /// How many connections the proxy of a [`Http::youtube_proxy`] client could not open so far
    /// (0 for other clients): a resolve compares it before and after to tell a dead proxy from
    /// YouTube's answers.
    pub fn proxy_failures(&self) -> u64 {
        self.proxy_failures
            .as_ref()
            .map_or(0, |f| f.load(Ordering::Relaxed))
    }

    fn with_pool_idle(idle: Duration) -> Result<Self, String> {
        Self::with_connector(idle, Connector::new(false))
    }

    fn with_connector(idle: Duration, connector: Connector) -> Result<Self, String> {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(Arc::new(rustls::crypto::ring::default_provider()))
            .map_err(|e| format!("TLS config: {e}"))?
            .https_or_http()
            .enable_http1()
            .wrap_connector(connector);
        Ok(Http {
            client: Client::builder(TokioExecutor::new())
                .pool_idle_timeout(idle)
                .build(Timed(https)),
            timeout: Duration::from_secs(15),
            proxy_failures: None,
        })
    }

    pub async fn request(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Result<Response, String> {
        self.request_with(method, url, headers, body, None).await
    }

    /// Like `request`; `ban` also says when a successful response means the address is blocked
    /// (YouTube's bot check comes as 200 with an error in the body, not as 429).
    async fn request_with(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
        ban: Option<fn(&Response) -> bool>,
    ) -> Result<Response, String> {
        let uri: Uri = url.parse().map_err(|e| format!("url: {e}"))?;
        let body = Bytes::from(body.unwrap_or_default());
        // With a route planner, a 429 (or a `ban` response) marks the address failing and the
        // request is sent again from another one, up to the planner's retry limit. The pooled
        // connection from the failing address refuses to write: that error is retried without
        // counting as a resend.
        let limit = crate::outbound::planner().map_or(0, |p| p.retry_limit());
        let mut resends = 0;
        let mut after_mark = false;
        loop {
            let mut result = self.once(&method, &uri, headers, body.clone()).await;
            if let Ok((r, marked)) = &mut result
                && !*marked
                && ban.is_some_and(|f| f(r))
                && let (Some(p), Some(ip)) = (crate::outbound::planner(), r.route)
            {
                p.mark_failing(ip);
                *marked = true;
            }
            match &result {
                Ok((_, true)) if resends < limit => {
                    resends += 1;
                    after_mark = true;
                }
                Err(_) if after_mark => after_mark = false,
                _ => return result.map(|(r, _)| r),
            }
        }
    }

    /// One request; also whether a 429 marked the route planner address failing.
    async fn once(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &[(&str, &str)],
        body: Bytes,
    ) -> Result<(Response, bool), String> {
        let mut b = Request::builder().method(method.clone()).uri(uri.clone());
        for (name, value) in headers {
            b = b.header(*name, *value);
        }
        let request = b
            .body(Full::new(body))
            .map_err(|e| format!("request: {e}"))?;
        let work = async {
            let start = Instant::now();
            let response = self
                .client
                .request(request)
                .await
                .map_err(|e| format!("connection: {}", crate::outbound::error_chain(&e)))?;
            let headers_ms = start.elapsed().as_millis() as u64;
            let status = response.status();
            let marked = crate::outbound::note(status, response.extensions());
            let route = response
                .extensions()
                .get::<crate::outbound::Route>()
                .map(|r| r.0);
            let headers = response.headers().clone();
            let body = http_body_util::Limited::new(response.into_body(), MAX_BODY)
                .collect()
                .await
                .map_err(|e| format!("body: {e}"))?
                .to_bytes();
            let wire = body.len();
            let body = if is_gzip(&headers) && !body.is_empty() {
                match gunzip(&body) {
                    Ok(b) => b,
                    // An error answer keeps its status (a 429 is resent from another address);
                    // its body, which could not be unpacked, is left out (it would show up as
                    // binary noise in error messages).
                    Err(_) if !status.is_success() => Bytes::new(),
                    Err(e) => return Err(e),
                }
            } else {
                body
            };
            debug!(
                target: TIMING_LOG,
                host = uri.host().unwrap_or_default(),
                path = uri.path(),
                status = status.as_u16(),
                headers_ms,
                body_ms = start.elapsed().as_millis() as u64 - headers_ms,
                bytes = body.len(),
                wire,
                "request done"
            );
            Ok::<_, String>((
                Response {
                    status,
                    headers,
                    body,
                    route,
                },
                marked,
            ))
        };
        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| "timeout".to_string())?
    }

    /// GET, following redirects (googlevideo answers 302 to send a client to another server).
    pub async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Response, String> {
        let mut url = url.to_owned();
        for _ in 0..=MAX_REDIRECTS {
            let response = self.request(Method::GET, &url, headers, None).await?;
            match redirect_target(&url, response.status, &response.headers) {
                Some(next) => url = next,
                None => return Ok(response),
            }
        }
        Err(format!("more than {MAX_REDIRECTS} redirects"))
    }

    pub async fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> Result<Response, String> {
        let mut h = headers.to_vec();
        h.push(("content-type", "application/json"));
        self.request(Method::POST, url, &h, Some(body.to_string().into_bytes()))
            .await
    }

    /// POST `application/x-www-form-urlencoded` (OAuth token endpoints).
    pub async fn post_form(&self, url: &str, body: &str) -> Result<Response, String> {
        self.request(
            Method::POST,
            url,
            &[("content-type", "application/x-www-form-urlencoded")],
            Some(body.as_bytes().to_vec()),
        )
        .await
    }

    /// `post_json` for YouTube's player endpoint: with a route planner, a bot check marks the
    /// address failing and the request is sent again from another one, as after a 429.
    pub async fn post_player(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> Result<Response, String> {
        let mut h = headers.to_vec();
        h.push(("content-type", "application/json"));
        let body = Some(body.to_string().into_bytes());
        self.request_with(Method::POST, url, &h, body, Some(is_bot_check))
            .await
    }
}

/// Whether the response body is gzip-compressed (only sent when a request asked for it).
fn is_gzip(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(hyper::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"))
}

/// Decompresses a gzip body, refusing more than `MAX_BODY` bytes of output.
fn gunzip(body: &[u8]) -> Result<Bytes, String> {
    use std::io::Read;
    let mut out = Vec::with_capacity((body.len() * 8).min(MAX_BODY + 1));
    flate2::read::GzDecoder::new(body)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("gzip body: {e}"))?;
    if out.len() > MAX_BODY {
        return Err("gzip body: too large".into());
    }
    // `Bytes` would keep the spare capacity for as long as the body lives.
    out.shrink_to_fit();
    Ok(Bytes::from(out))
}

/// Whether a player response is YouTube's "Sign in to confirm you're not a bot". That check is
/// about the address, not the video: every client gets it from a flagged address.
pub fn is_bot_check(r: &Response) -> bool {
    const NEEDLE: &[u8] = b"not a bot";
    if !r.status.is_success() || !r.body.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
        return false;
    }
    // The text can also be in a title or description: only the playability reason counts.
    r.json().is_ok_and(|v| {
        v["playabilityStatus"]["status"] != "OK"
            && v["playabilityStatus"]["reason"]
                .as_str()
                .is_some_and(|t| t.contains("not a bot"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_checks() {
        let r = |status: u16, body: &str| Response {
            status: StatusCode::from_u16(status).unwrap(),
            headers: hyper::HeaderMap::new(),
            body: Bytes::from(body.to_owned()),
            route: None,
        };
        let bot = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you're not a bot"}}"#;
        assert!(is_bot_check(&r(200, bot)));
        // The same words in a playable video's description, an age gate, an error page.
        let described = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"shortDescription":"I'm not a bot"}}"#;
        assert!(!is_bot_check(&r(200, described)));
        let age = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}}"#;
        assert!(!is_bot_check(&r(200, age)));
        assert!(!is_bot_check(&r(500, bot)));
        assert!(!is_bot_check(&r(200, "not a bot")));
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn gzip_bodies() {
        let json = br#"{"contents":"a search answer"}"#.repeat(1000);
        let packed = gzip(&json);
        assert!(packed.len() < json.len() / 10);
        assert_eq!(gunzip(&packed).unwrap(), Bytes::from(json));
        assert!(gunzip(b"not gzip").is_err());
        // A small body that unpacks past the limit is refused.
        assert!(gunzip(&gzip(&vec![0u8; MAX_BODY + 1])).is_err());

        let mut h = hyper::HeaderMap::new();
        assert!(!is_gzip(&h));
        h.insert(hyper::header::CONTENT_ENCODING, "GZIP".parse().unwrap());
        assert!(is_gzip(&h));
        h.insert(hyper::header::CONTENT_ENCODING, "br".parse().unwrap());
        assert!(!is_gzip(&h));
    }

    fn location(l: &str) -> hyper::HeaderMap {
        let mut h = hyper::HeaderMap::new();
        h.insert(hyper::header::LOCATION, l.parse().unwrap());
        h
    }

    #[test]
    fn redirect_targets() {
        let base = "https://rr1---sn-a.googlevideo.com/videoplayback?id=1";
        let found = StatusCode::FOUND;
        assert_eq!(
            redirect_target(
                base,
                found,
                &location("https://rr5---sn-b.googlevideo.com/videoplayback?id=1")
            )
            .as_deref(),
            Some("https://rr5---sn-b.googlevideo.com/videoplayback?id=1")
        );
        assert_eq!(
            redirect_target(base, found, &location("/videoplayback?id=2")).as_deref(),
            Some("https://rr1---sn-a.googlevideo.com/videoplayback?id=2")
        );
        assert_eq!(
            redirect_target(
                base,
                StatusCode::TEMPORARY_REDIRECT,
                &location("//other.example/x")
            )
            .as_deref(),
            Some("https://other.example/x")
        );
        assert_eq!(
            redirect_target("https://h.example/a/b", found, &location("c")).as_deref(),
            Some("https://h.example/a/c")
        );
        // Not a redirect, or no Location.
        assert_eq!(redirect_target(base, StatusCode::OK, &location("/x")), None);
        assert_eq!(redirect_target(base, found, &hyper::HeaderMap::new()), None);
    }
}
