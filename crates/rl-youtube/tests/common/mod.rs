//! Shared local HTTP server of the tests: range-capable; connection dropping, stalling, range
//! ignoring, overloaded (429/503) and always-500 behaviours.
#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
pub struct Behaviour {
    /// The first N responses drop the connection halfway through the body.
    pub drop_after_half: usize,
    /// The first N responses go silent after the header.
    pub stall: usize,
    /// Ignore the range header, the whole file with 200.
    pub ignore_range: bool,
    /// 500 for every request.
    pub always_error: bool,
    /// Requests whose path contains this text get 403 after the first N (expiring url).
    pub expiring: Option<(&'static str, usize)>,
    /// Status for `expiring` instead of 403 (e.g. 404, 410).
    pub expired_status: u16,
    /// Requests whose path contains this text get 500 after the first N (a broken server).
    pub broken: Option<(&'static str, usize)>,
    /// Every answer is the whole file with 200, no length, and the connection is closed after it
    /// (a server that streams a file it does not know the size of).
    pub no_length: bool,
    /// The first N requests to the original path get 302 to `/moved/...` (googlevideo sends
    /// clients to another server this way). `usize::MAX`: every request, even the moved ones.
    pub redirect: usize,
    /// Redirects start only after this many requests (a redirect in the middle of a track).
    pub redirect_after: usize,
    /// Hops per redirected request: `/x` → `/moved/x` → `/moved/moved/x` … (default 1).
    pub redirect_depth: usize,
    /// Status of the redirect (default 302).
    pub redirect_status: u16,
    /// Absolute `Location` on another server (`http://host:port`); default: a path on this one.
    pub redirect_base: Option<String>,
    /// A redirect without a `Location` header.
    pub redirect_without_location: bool,
    /// The first N requests get an overloaded answer (`busy_status`), then normal ones.
    pub busy: usize,
    /// Status of the `busy` answers (default 429; e.g. 503).
    pub busy_status: u16,
    /// `Retry-After: <seconds>` on the `busy` answers.
    pub busy_retry_after: Option<u64>,
}

pub struct Server {
    pub url: String,
    pub ranges: Arc<Mutex<Vec<String>>>,
}

pub fn data(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

pub async fn server(data: Vec<u8>, b: Behaviour) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/audio.webm", listener.local_addr().unwrap());
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let data = Arc::new(data);
    let b = Arc::new(b);
    let counter = Arc::new(AtomicUsize::new(0));
    let expired = Arc::new(AtomicUsize::new(0));
    let broken = Arc::new(AtomicUsize::new(0));
    let redirected = Arc::new(AtomicUsize::new(0));
    let busy = Arc::new(AtomicUsize::new(0));
    let r2 = ranges.clone();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            tokio::spawn(connection(
                s,
                data.clone(),
                b.clone(),
                counter.clone(),
                r2.clone(),
                expired.clone(),
                broken.clone(),
                redirected.clone(),
                busy.clone(),
            ));
        }
    });
    Server { url, ranges }
}

#[allow(clippy::too_many_arguments)]
async fn connection(
    mut s: TcpStream,
    data: Arc<Vec<u8>>,
    b: Arc<Behaviour>,
    counter: Arc<AtomicUsize>,
    ranges: Arc<Mutex<Vec<String>>>,
    expired: Arc<AtomicUsize>,
    broken: Arc<AtomicUsize>,
    redirected: Arc<AtomicUsize>,
    busy: Arc<AtomicUsize>,
) {
    let mut buffer = Vec::new();
    loop {
        // Read one request header.
        let header = loop {
            if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let h = String::from_utf8_lossy(&buffer[..i]).to_string();
                buffer.drain(..i + 4);
                break h;
            }
            let mut chunk = [0u8; 4096];
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
        };
        let path = header.split_whitespace().nth(1).unwrap_or("").to_owned();
        if b.busy > 0 && busy.fetch_add(1, Ordering::SeqCst) < b.busy {
            let (status, reason) = match b.busy_status {
                0 | 429 => (429, "Too Many Requests"),
                503 => (503, "Service Unavailable"),
                other => (other, "Busy"),
            };
            ranges.lock().unwrap().push(format!("{status} {path}"));
            let retry_after = b
                .busy_retry_after
                .map(|s| format!("retry-after: {s}\r\n"))
                .unwrap_or_default();
            let c = format!("HTTP/1.1 {status} {reason}\r\n{retry_after}content-length: 0\r\n\r\n");
            let _ = s.write_all(c.as_bytes()).await;
            continue;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        let depth = path.matches("/moved").count();
        let starts = b.redirect > 0
            && depth == 0
            && n >= b.redirect_after
            && redirected.fetch_add(1, Ordering::SeqCst) < b.redirect;
        let goes_on = depth > 0
            && b.redirect > 0
            && (b.redirect == usize::MAX || depth < b.redirect_depth.max(1));
        if starts || goes_on {
            let status = if b.redirect_status == 0 {
                302
            } else {
                b.redirect_status
            };
            let reason = match status {
                301 => "Moved Permanently",
                303 => "See Other",
                307 => "Temporary Redirect",
                308 => "Permanent Redirect",
                _ => "Found",
            };
            ranges.lock().unwrap().push(format!("{status} {path}"));
            let location = if b.redirect_without_location {
                String::new()
            } else {
                let base = b.redirect_base.as_deref().unwrap_or("");
                format!("location: {base}/moved{path}\r\n")
            };
            let c = format!("HTTP/1.1 {status} {reason}\r\n{location}content-length: 0\r\n\r\n");
            let _ = s.write_all(c.as_bytes()).await;
            continue;
        }
        if let Some((part, limit)) = b.expiring
            && path.contains(part)
        {
            let k = expired.fetch_add(1, Ordering::SeqCst);
            if k >= limit {
                let status = if b.expired_status == 0 {
                    403
                } else {
                    b.expired_status
                };
                ranges.lock().unwrap().push(format!("{status} {path}"));
                let c = format!("HTTP/1.1 {status} Expired\r\ncontent-length: 0\r\n\r\n");
                let _ = s.write_all(c.as_bytes()).await;
                continue;
            }
        }
        if let Some((part, limit)) = b.broken
            && path.contains(part)
        {
            let k = broken.fetch_add(1, Ordering::SeqCst);
            if k >= limit {
                ranges.lock().unwrap().push(format!("500 {path}"));
                let _ = s
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n")
                    .await;
                continue;
            }
        }
        let range = header
            .lines()
            .find_map(|l| {
                l.strip_prefix("range: ")
                    .or_else(|| l.strip_prefix("Range: "))
            })
            .map(str::to_owned);
        ranges
            .lock()
            .unwrap()
            .push(range.clone().unwrap_or_default());
        if b.no_length {
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK
content-type: audio/mpeg
connection: close

",
                )
                .await;
            let _ = s.write_all(&data).await;
            return;
        }
        if b.always_error {
            let _ = s
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n")
                .await;
            continue;
        }
        let total = data.len();
        let (start, end, status) = match (&range, b.ignore_range) {
            (Some(a), false) => {
                let a = a.strip_prefix("bytes=").unwrap();
                let (x, y) = a.split_once('-').unwrap();
                let x: usize = x.parse().unwrap();
                assert!(!y.is_empty(), "open-ended range requested: {a}");
                let y: usize = y.parse::<usize>().unwrap().min(total - 1);
                if x >= total {
                    let c = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\ncontent-range: bytes */{total}\r\ncontent-length: 0\r\n\r\n"
                    );
                    let _ = s.write_all(c.as_bytes()).await;
                    continue;
                }
                (x, y, "206 Partial Content")
            }
            _ => (0, total - 1, "200 OK"),
        };
        let body = &data[start..=end];
        let c = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-range: bytes {start}-{end}/{total}\r\n\r\n",
            body.len()
        );
        if s.write_all(c.as_bytes()).await.is_err() {
            return;
        }
        if n < b.stall {
            tokio::time::sleep(Duration::from_secs(30)).await;
            return;
        }
        if n < b.stall + b.drop_after_half {
            let _ = s.write_all(&body[..body.len() / 2]).await;
            return;
        }
        if s.write_all(body).await.is_err() {
            return;
        }
    }
}
