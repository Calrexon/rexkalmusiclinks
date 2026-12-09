//! Keeping user-given urls away from the server's own network (SSRF).
//!
//! A bot may ask the server to play any HTTP url. Without a guard it could make the server fetch
//! `http://127.0.0.1:3200/internal/...`, a router page, a cloud metadata address and so on. Two
//! checks, both applied by the downloader when `public_only` is on:
//! - [`check_uri`]: only `http`/`https`, and a host written as an IP must be public. Done for the
//!   url and for every redirect target.
//! - [`GuardedResolver`]: host names are resolved, the non-public addresses are dropped, and the
//!   connection goes to one of the remaining addresses. The check happens on the addresses the
//!   connection really uses, so a name that resolves to a public address once and a private one
//!   the next time (DNS rebinding) cannot slip through.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};

use hyper::Uri;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use tower_service::Service;

pub use rl_voice::address::is_public;

/// The url may be fetched: `http`/`https`, with a host, and a literal IP host must be public.
pub fn check_uri(uri: &Uri) -> Result<(), String> {
    match uri.scheme_str() {
        Some("http" | "https") => {}
        _ => return Err("only http and https urls can be played".into()),
    }
    let host = uri.host().ok_or("the url has no host")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !is_public(ip) {
            return Err(format!("address not allowed: {ip} (not a public address)"));
        }
    }
    Ok(())
}

/// DNS resolver that keeps only public addresses when `public_only` (otherwise the system
/// resolver as it is).
#[derive(Clone)]
pub struct GuardedResolver {
    inner: GaiResolver,
    public_only: bool,
}

impl GuardedResolver {
    pub fn new(public_only: bool) -> Self {
        GuardedResolver {
            inner: GaiResolver::new(),
            public_only,
        }
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl Service<Name> for GuardedResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let public_only = self.public_only;
        let host = name.as_str().to_owned();
        let lookup = self.inner.call(name);
        Box::pin(async move {
            let all: Vec<SocketAddr> = lookup.await?.collect();
            if !public_only {
                return Ok(all.into_iter());
            }
            let public: Vec<SocketAddr> = all.into_iter().filter(|a| is_public(a.ip())).collect();
            if public.is_empty() {
                return Err(format!("address not allowed: {host} has no public address").into());
            }
            Ok(public.into_iter())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_not() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.68",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "::127.0.0.1",
            "::192.168.1.1",
            "2002:c0a8:0101::1",
            "2002:7f00:1::",
            "2001:0:4136:e378::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "2002:0808:0808::1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn urls() {
        let ok = |u: &str| check_uri(&u.parse().unwrap());
        assert!(ok("https://radio.example.com/stream.mp3").is_ok());
        assert!(ok("http://8.8.8.8/a.mp3").is_ok());
        assert!(ok("http://127.0.0.1:3200/internal/keys").is_err());
        assert!(ok("http://[::1]/x").is_err());
        assert!(ok("http://192.168.1.1/").is_err());
        assert!(ok("ftp://example.com/a.mp3").is_err());
    }

    #[tokio::test]
    async fn resolver_drops_private_addresses() {
        let mut r = GuardedResolver::new(true);
        let e = r.call("localhost".parse().unwrap()).await;
        assert!(e.is_err());
        let mut open = GuardedResolver::new(false);
        let all: Vec<_> = open
            .call("localhost".parse().unwrap())
            .await
            .unwrap()
            .collect();
        assert!(all.iter().all(|a| a.ip().is_loopback()));
    }
}
