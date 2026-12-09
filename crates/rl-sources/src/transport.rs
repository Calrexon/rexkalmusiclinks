//! HTTP transport: the real one is `rl_youtube::http::Http` (hyper + rustls); tests run without
//! internet with [`crate::fake`].

use hyper::Method;
use rl_youtube::http::Http;

use crate::BoxFuture;

/// Response returned by the transport.
#[derive(Debug, Clone)]
pub struct TransportResponse {
    pub status: u16,
    /// `Retry-After` (s), if any.
    pub retry_after_secs: Option<u64>,
    /// `Location`, if any (redirects are not followed by the transport).
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// Transport that can do GET / POST.
pub trait Transport: Send + Sync + 'static {
    fn request<'a>(
        &'a self,
        post: bool,
        url: &'a str,
        headers: &'a [(&'a str, &'a str)],
        body: Option<Vec<u8>>,
    ) -> BoxFuture<'a, Result<TransportResponse, String>>;
}

impl Transport for Http {
    fn request<'a>(
        &'a self,
        post: bool,
        url: &'a str,
        headers: &'a [(&'a str, &'a str)],
        body: Option<Vec<u8>>,
    ) -> BoxFuture<'a, Result<TransportResponse, String>> {
        Box::pin(async move {
            let method = if post { Method::POST } else { Method::GET };
            let c = Http::request(self, method, url, headers, body).await?;
            Ok(TransportResponse {
                status: c.status.as_u16(),
                retry_after_secs: c
                    .headers
                    .get("retry-after")
                    .and_then(|d| d.to_str().ok())
                    .and_then(|s| s.trim().parse().ok()),
                location: c
                    .headers
                    .get("location")
                    .and_then(|d| d.to_str().ok())
                    .map(str::to_owned),
                body: c.body.to_vec(),
            })
        })
    }
}
