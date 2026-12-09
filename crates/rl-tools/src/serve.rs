//! `rl-tools serve` (M5): serves a file over HTTP with range support (an audio URL "without YouTube").
//! `--cut-kb N`: every connection is cut after sending N KB (to test reconnecting and resuming
//! where it left off in a real measurement).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{info, warn};

pub struct Options {
    pub file: PathBuf,
    pub listen: String,
    pub cut_kb: Option<u64>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut file = None;
        let mut a = Options {
            file: PathBuf::new(),
            listen: "127.0.0.1:2340".into(),
            cut_kb: None,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--file" => file = Some(PathBuf::from(value()?)),
                "--listen" => a.listen = value()?.clone(),
                "--cut-kb" => a.cut_kb = Some(value()?.parse()?),
                d => bail!("unknown option: {d}"),
            }
        }
        a.file = file.context("--file is required")?;
        Ok(a)
    }
}

/// `bytes=a-b` / `bytes=a-` → (a, b); b is clamped to the end of the file.
fn parse_range(value: &str, total: u64) -> Option<(u64, u64)> {
    let (a, b) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let a: u64 = a.parse().ok()?;
    let b: u64 = if b.is_empty() {
        total.checked_sub(1)?
    } else {
        b.parse::<u64>().ok()?.min(total.checked_sub(1)?)
    };
    (a <= b).then_some((a, b))
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let data = Arc::new(
        std::fs::read(&a.file).with_context(|| format!("cannot read {}", a.file.display()))?,
    );
    let listener = TcpListener::bind(&a.listen)
        .await
        .with_context(|| format!("cannot listen on {}", a.listen))?;
    info!(
        url = %format!("http://{}/{}", a.listen, a.file.file_name().unwrap_or_default().to_string_lossy()),
        bytes = data.len(),
        cut_kb = ?a.cut_kb,
        "serving file"
    );
    let requests = Arc::new(AtomicU64::new(0));
    loop {
        let (s, remote) = listener.accept().await?;
        let (data, requests) = (data.clone(), requests.clone());
        let cut = a.cut_kb.map(|k| k * 1024);
        tokio::spawn(async move {
            if let Err(e) = connection(s, data, cut, requests).await {
                warn!(%remote, "connection: {e:#}");
            }
        });
    }
}

async fn connection(
    mut s: TcpStream,
    data: Arc<Vec<u8>>,
    cut: Option<u64>,
    requests: Arc<AtomicU64>,
) -> anyhow::Result<()> {
    let mut buffer = Vec::new();
    let mut sent = 0u64;
    loop {
        let header = loop {
            if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let h = String::from_utf8_lossy(&buffer[..i]).to_string();
                buffer.drain(..i + 4);
                break h;
            }
            let mut b = [0u8; 4096];
            match s.read(&mut b).await? {
                0 => return Ok(()),
                n => buffer.extend_from_slice(&b[..n]),
            }
            if buffer.len() > 64 * 1024 {
                bail!("header too long");
            }
        };
        let seq = requests.fetch_add(1, Ordering::Relaxed) + 1;
        let total = data.len() as u64;
        let range = header.lines().find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("range")
                .then(|| value.to_owned())
        });
        let (start, end, status) = match range {
            Some(r) => match parse_range(&r, total) {
                Some((a, b)) => (a, b, "206 Partial Content"),
                None => {
                    let c = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\ncontent-range: bytes */{total}\r\ncontent-length: 0\r\n\r\n"
                    );
                    s.write_all(c.as_bytes()).await?;
                    continue;
                }
            },
            None => (0, total.saturating_sub(1), "200 OK"),
        };
        info!(seq, start, end, "request");
        let body = &data[start as usize..=end as usize];
        let c = format!(
            "HTTP/1.1 {status}\r\ncontent-type: audio/webm\r\naccept-ranges: bytes\r\ncontent-length: {}\r\ncontent-range: bytes {start}-{end}/{total}\r\n\r\n",
            body.len()
        );
        s.write_all(c.as_bytes()).await?;
        match cut {
            Some(k) if sent + body.len() as u64 > k => {
                let n = (k - sent.min(k)) as usize;
                s.write_all(&body[..n]).await?;
                info!(seq, sent = n, "connection cut on purpose");
                return Ok(());
            }
            _ => {
                s.write_all(body).await?;
                sent += body.len() as u64;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=900-5000", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=1000-1001", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
    }
}
