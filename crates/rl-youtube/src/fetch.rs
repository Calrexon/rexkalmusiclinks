//! One whole HTTP request for code RezaletLink does not trust (source plugins): any method,
//! the caller's headers and body, the real status and headers back, redirects followed by hand
//! and checked like the first url ([`crate::guard`]), the body read up to a limit.

use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Uri, header};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

use crate::guard::check_uri;
use crate::http::{MAX_REDIRECTS, redirect_target};
use crate::outbound::Connector;

/// Headers the caller may not set: the client sets them itself.
const OWN_HEADERS: [&str; 6] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
];

/// Headers that carry credentials: not sent on to another host after a redirect.
const CREDENTIALS: [&str; 3] = ["authorization", "cookie", "proxy-authorization"];

/// A request for [`Fetcher::send`].
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// The answer: the last response after redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub struct Fetcher {
    client: Client<HttpsConnector<Connector>, Full<Bytes>>,
    public_only: bool,
    user_agent: String,
    max_body: usize,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("public_only", &self.public_only)
            .finish()
    }
}

impl Fetcher {
    /// `public_only`: only public addresses (the url, every redirect and every DNS answer).
    /// `max_body`: the largest response body read.
    pub fn new(public_only: bool, user_agent: &str, max_body: usize) -> Result<Self, String> {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(Arc::new(rustls::crypto::ring::default_provider()))
            .map_err(|e| format!("TLS config: {e}"))?
            .https_or_http()
            .enable_http1()
            .wrap_connector(Connector::new(public_only));
        Ok(Fetcher {
            client: Client::builder(TokioExecutor::new()).build(https),
            public_only,
            user_agent: user_agent.to_owned(),
            max_body,
        })
    }

    fn check(&self, uri: &Uri) -> Result<(), String> {
        if self.public_only {
            return check_uri(uri);
        }
        match uri.scheme_str() {
            Some("http" | "https") if uri.host().is_some() => Ok(()),
            _ => Err("only http and https urls with a host".into()),
        }
    }

    /// Sends `request`, following up to [`MAX_REDIRECTS`] redirects (a 303, and a 301/302 after
    /// a POST, continue as a GET without a body, as browsers do). The caller bounds the time.
    pub async fn send(&self, request: FetchRequest) -> Result<FetchResponse, String> {
        let mut uri: Uri = request
            .url
            .parse()
            .map_err(|_| format!("invalid url: {}", request.url))?;
        let mut method = request.method;
        let mut body = Bytes::from(request.body);
        let mut hops = 0;
        let origin = uri.authority().cloned();
        loop {
            self.check(&uri)?;
            let same_host = uri.authority() == origin.as_ref();
            let mut b = Request::builder().method(method.clone()).uri(uri.clone());
            let mut agent = false;
            for (k, v) in &request.headers {
                let lower = k.to_ascii_lowercase();
                if OWN_HEADERS.contains(&lower.as_str())
                    || (!same_host && CREDENTIALS.contains(&lower.as_str()))
                {
                    continue;
                }
                agent |= lower == "user-agent";
                b = b.header(k.as_str(), v.as_str());
            }
            if !agent {
                b = b.header(header::USER_AGENT, self.user_agent.as_str());
            }
            let req = b
                .body(Full::new(body.clone()))
                .map_err(|e| format!("request: {e}"))?;
            let response = self.client.request(req).await.map_err(|e| {
                // The guard's own words when it refused an address; the rest as is.
                let text = format!("{e:?}");
                match text.find("address not allowed") {
                    Some(i) => text[i..]
                        .split('"')
                        .next()
                        .unwrap_or("address not allowed")
                        .to_owned(),
                    None => format!("connection: {}", crate::outbound::error_chain(&e)),
                }
            })?;
            let status = response.status();
            crate::outbound::note(status, response.extensions());
            if let Some(next) = redirect_target(&uri.to_string(), status, response.headers()) {
                hops += 1;
                if hops > MAX_REDIRECTS {
                    return Err(format!("more than {MAX_REDIRECTS} redirects"));
                }
                uri = next.parse().map_err(|_| format!("redirect url: {next}"))?;
                if status.as_u16() == 303
                    || (matches!(status.as_u16(), 301 | 302) && method == Method::POST)
                {
                    if method != Method::HEAD {
                        method = Method::GET;
                    }
                    body = Bytes::new();
                }
                continue;
            }
            let headers = response
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
                .collect();
            let body = Limited::new(response.into_body(), self.max_body)
                .collect()
                .await
                .map_err(|e| {
                    if e.is::<http_body_util::LengthLimitError>() {
                        format!("the answer is larger than {} bytes", self.max_body)
                    } else {
                        format!("reading the answer: {e}")
                    }
                })?
                .to_bytes()
                .to_vec();
            return Ok(FetchResponse {
                status: status.as_u16(),
                headers,
                body,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(url: &str) -> FetchRequest {
        FetchRequest {
            method: Method::GET,
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    #[tokio::test]
    async fn refuses_private_and_odd_urls() {
        let f = Fetcher::new(true, "test", 1024).unwrap();
        let e = f.send(get("http://127.0.0.1:9/")).await.unwrap_err();
        assert!(e.contains("address not allowed"), "{e}");
        assert!(f.send(get("file:///etc/passwd")).await.is_err());
        let open = Fetcher::new(false, "test", 1024).unwrap();
        assert!(open.send(get("ftp://example.com/")).await.is_err());
    }

    /// A local server: status, headers, the body limit, a redirect, a POST body.
    #[tokio::test]
    async fn status_headers_redirects_and_limits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let reply = match path.as_str() {
                        "/teapot" => "HTTP/1.1 418 I'm a teapot\r\nx-kind: tea\r\ncontent-length: 3\r\nconnection: close\r\n\r\ntea".to_owned(),
                        "/big" => format!("HTTP/1.1 200 OK\r\ncontent-length: 2000\r\nconnection: close\r\n\r\n{}", "x".repeat(2000)),
                        "/moved" => "HTTP/1.1 303 See Other\r\nlocation: /echo\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
                        // To the same server by another name (another host for the client).
                        "/away" => format!("HTTP/1.1 302 Found\r\nlocation: http://localhost:{}/auth\r\ncontent-length: 0\r\nconnection: close\r\n\r\n", addr.port()),
                        "/auth" => {
                            let auth = req.lines().any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
                            let text = format!("auth={auth}");
                            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len())
                        }
                        _ => {
                            let first = req.lines().next().unwrap_or("").to_owned();
                            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                            let text = format!("{first}|{body}");
                            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len())
                        }
                    };
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        let f = Fetcher::new(false, "test", 1024).unwrap();
        let base = format!("http://{addr}");
        let r = f.send(get(&format!("{base}/teapot"))).await.unwrap();
        assert_eq!(r.status, 418);
        assert_eq!(r.body, b"tea");
        assert!(r.headers.contains(&("x-kind".into(), "tea".into())));
        let e = f.send(get(&format!("{base}/big"))).await.unwrap_err();
        assert!(e.contains("larger"), "{e}");
        let post = FetchRequest {
            method: Method::POST,
            url: format!("{base}/echo"),
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"hello".to_vec(),
        };
        let r = f.send(post.clone()).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&r.body),
            "POST /echo HTTP/1.1|hello"
        );
        // 303 after a POST: a GET without the body.
        let r = f
            .send(FetchRequest {
                url: format!("{base}/moved"),
                ..post
            })
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&r.body), "GET /echo HTTP/1.1|");
        // Credentials go to the same host, not on to another one after a redirect.
        let auth = |path: &str| FetchRequest {
            headers: vec![("Authorization".into(), "Bearer x".into())],
            ..get(&format!("{base}{path}"))
        };
        let r = f.send(auth("/auth")).await.unwrap();
        assert_eq!(r.body, b"auth=true");
        let r = f.send(auth("/away")).await.unwrap();
        assert_eq!(r.body, b"auth=false");
        // The same server is private: refused when only public addresses are allowed.
        let guarded = Fetcher::new(true, "test", 1024).unwrap();
        assert!(guarded.send(get(&format!("{base}/echo"))).await.is_err());
    }
}
