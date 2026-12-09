#![allow(dead_code)]
//! A tiny HTTP/1.1 server for the outbound tests: answers each request with the next status of
//! a list (keep-alive), and counts requests and connections.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub struct Server {
    pub addr: SocketAddr,
    pub requests: Arc<AtomicUsize>,
    pub connections: Arc<AtomicUsize>,
}

pub async fn serve(statuses: &'static [u16]) -> Server {
    let replies = statuses
        .iter()
        .map(|&s| (s, if s == 200 { "ok" } else { "" }.to_owned()))
        .collect();
    serve_replies(replies).await
}

/// Like `serve`, with a body for each reply. Request bodies are skipped by `content-length`.
pub async fn serve_replies(replies: Vec<(u16, String)>) -> Server {
    let replies = Arc::new(replies);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(AtomicUsize::new(0));
    let (r, c) = (requests.clone(), connections.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            c.fetch_add(1, Ordering::SeqCst);
            let r = r.clone();
            let replies = replies.clone();
            tokio::spawn(async move {
                loop {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        match s.read_u8().await {
                            Ok(b) => head.push(b),
                            Err(_) => return,
                        }
                    }
                    let length = String::from_utf8_lossy(&head)
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    let mut skip = vec![0; length];
                    if s.read_exact(&mut skip).await.is_err() {
                        return;
                    }
                    let n = r.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = &replies[n.min(replies.len() - 1)];
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if s.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    Server {
        addr,
        requests,
        connections,
    }
}
