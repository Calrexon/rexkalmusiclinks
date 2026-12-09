//! Fake transport: gives canned responses by url prefix and records the requests. So the tests of
//! this crate and of `rl-api` run without going to Spotify.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use crate::BoxFuture;
use crate::transport::{Transport, TransportResponse};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|z| z.into_inner())
}

/// Prefix → response queue. When a single response is left in the queue, it is repeated forever.
#[derive(Default)]
pub struct FakeTransport {
    rules: Mutex<Vec<(String, VecDeque<TransportResponse>)>>,
    history: Mutex<Vec<String>>,
}

impl FakeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Always this response for urls starting with `prefix` (the longest prefix wins).
    pub fn add(&self, prefix: &str, status: u16, body: &str) -> &Self {
        self.sequence(prefix, vec![(status, None, body.to_owned())])
    }

    /// Responses given in order: `(status, Retry-After, body)`.
    pub fn sequence(&self, prefix: &str, responses: Vec<(u16, Option<u64>, String)>) -> &Self {
        let queue = responses
            .into_iter()
            .map(|(status, retry_after_secs, b)| TransportResponse {
                status,
                retry_after_secs,
                location: None,
                body: b.into_bytes(),
            })
            .collect();
        let mut r = lock(&self.rules);
        r.retain(|(p, _)| p != prefix);
        r.push((prefix.to_owned(), queue));
        self
    }

    /// A redirect (`status` with `Location: location`) for urls starting with `prefix`.
    pub fn redirect(&self, prefix: &str, status: u16, location: &str) -> &Self {
        let mut r = lock(&self.rules);
        r.retain(|(p, _)| p != prefix);
        r.push((
            prefix.to_owned(),
            VecDeque::from([TransportResponse {
                status,
                retry_after_secs: None,
                location: Some(location.to_owned()),
                body: Vec::new(),
            }]),
        ));
        self
    }

    /// Requests made: `"GET <url> | <Authorization>"`.
    pub fn history(&self) -> Vec<String> {
        lock(&self.history).clone()
    }

    fn response(&self, url: &str) -> TransportResponse {
        let mut r = lock(&self.rules);
        let Some((_, queue)) = r
            .iter_mut()
            .filter(|(p, _)| url.starts_with(p.as_str()))
            .max_by_key(|(p, _)| p.len())
        else {
            return TransportResponse {
                status: 404,
                retry_after_secs: None,
                location: None,
                body: br#"{"error":{"status":404,"message":"fake: no rule"}}"#.to_vec(),
            };
        };
        if queue.len() > 1 {
            queue.pop_front().expect("queue is not empty")
        } else {
            queue
                .front()
                .cloned()
                .expect("at least one response in the rule")
        }
    }
}

impl Transport for FakeTransport {
    fn request<'a>(
        &'a self,
        post: bool,
        url: &'a str,
        headers: &'a [(&'a str, &'a str)],
        _body: Option<Vec<u8>>,
    ) -> BoxFuture<'a, Result<TransportResponse, String>> {
        Box::pin(async move {
            let auth = headers
                .iter()
                .find(|(a, _)| a.eq_ignore_ascii_case("authorization"))
                .map_or("", |(_, d)| *d);
            lock(&self.history).push(format!(
                "{} {url} | {auth}",
                if post { "POST" } else { "GET" }
            ));
            Ok(self.response(url))
        })
    }
}
