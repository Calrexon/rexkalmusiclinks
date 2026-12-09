//! Lavalink traffic recording (M0).
//!
//! Bot → `--listen` → (this program) → `--target` (the real Lavalink). The program forwards both
//! directions untouched; meanwhile it writes every REST request/response and every frame on
//! `/v4/websocket` to a JSONL file. Goal: find the endpoints, fields and events the bot really
//! uses (`docs/lavalink-trafik.md`).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tracing::{info, warn};

use crate::record::Recorder;

/// Command line options.
pub struct Options {
    pub listen: SocketAddr,
    /// The real Lavalink, `host:port` (plain HTTP only; to minipc over an SSH tunnel).
    pub target: String,
    pub output: PathBuf,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut options = Options {
            listen: "127.0.0.1:2336".parse()?,
            target: "127.0.0.1:2335".into(),
            output: PathBuf::from("records/traffic.jsonl"),
        };
        let mut it = args.iter();
        while let Some(option) = it.next() {
            let mut value = || it.next().with_context(|| format!("{option} needs a value"));
            match option.as_str() {
                "--listen" => {
                    options.listen = value()?
                        .parse()
                        .context("--listen must be in address:port form")?
                }
                "--target" => options.target = value()?.clone(),
                "--output" => options.output = PathBuf::from(value()?),
                other => bail!("unknown option: {other}"),
            }
        }
        Ok(options)
    }
}

struct State {
    record: Recorder,
    target: String,
    counter: AtomicU64,
}

pub async fn run(options: Options) -> anyhow::Result<()> {
    let state = Arc::new(State {
        record: Recorder::start(options.output.clone()),
        target: options.target.clone(),
        counter: AtomicU64::new(0),
    });
    let listener = TcpListener::bind(options.listen)
        .await
        .with_context(|| format!("cannot listen on {}", options.listen))?;
    info!(
        listen = %options.listen,
        target = %options.target,
        output = %options.output.display(),
        "traffic recording started (Ctrl+C to stop)"
    );

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (socket, remote) = accepted?;
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let state = state.clone();
                        async move { Ok::<_, Infallible>(state.handle(request).await) }
                    });
                    if let Err(error) = http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), service)
                        .with_upgrades()
                        .await
                    {
                        warn!(%remote, "connection error: {error}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => {
                info!("stopped");
                return Ok(());
            }
        }
    }
}

impl State {
    async fn handle(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let result = if is_ws_request(&request) {
            self.ws(request, seq).await
        } else {
            self.rest(request, seq).await
        };
        result.unwrap_or_else(|error| {
            warn!(seq, "could not forward: {error:#}");
            self.record
                .write(json!({"type": "error", "seq": seq, "message": format!("{error:#}")}));
            let mut response = Response::new(Full::new(Bytes::from(format!(
                "rl-tools traffic: could not forward to Lavalink: {error:#}"
            ))));
            *response.status_mut() = StatusCode::BAD_GATEWAY;
            response
        })
    }

    /// Forwards a plain REST request to Lavalink; request and response are recorded with bodies.
    async fn rest(
        &self,
        request: Request<Incoming>,
        seq: u64,
    ) -> anyhow::Result<Response<Full<Bytes>>> {
        let (parts, body) = request.into_parts();
        let body = body.collect().await?.to_bytes();
        let path = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_owned())
            .unwrap_or_else(|| "/".into());
        self.record.write(json!({
            "type": "rest-request",
            "seq": seq,
            "method": parts.method.as_str(),
            "path": path,
            "headers": headers_record(&parts.headers),
            "body": body_record(&body),
        }));

        let mut forward = Request::builder()
            .method(parts.method.clone())
            .uri(&path)
            .header(header::HOST, &self.target);
        for (name, value) in &parts.headers {
            if !skipped_header(name) && name != header::HOST {
                forward = forward.header(name, value);
            }
        }
        let forward = forward.body(Full::new(body))?;

        // A new connection per request: enough for a recording tool and the simplest way.
        let tcp = TcpStream::connect(&self.target)
            .await
            .with_context(|| format!("cannot connect to {}", self.target))?;
        let (mut send, connection) = client_http1::handshake(TokioIo::new(tcp)).await?;
        tokio::spawn(connection);
        let response = send.send_request(forward).await?;

        let (mut rparts, rbody) = response.into_parts();
        let rbody = rbody.collect().await?.to_bytes();
        self.record.write(json!({
            "type": "rest-response",
            "seq": seq,
            "status": rparts.status.as_u16(),
            "headers": headers_record(&rparts.headers),
            "body": body_record(&rbody),
        }));
        // We return the body in one piece; let hyper rewrite the length.
        let to_remove: Vec<_> = rparts
            .headers
            .keys()
            .filter(|name| skipped_header(name))
            .cloned()
            .collect();
        for name in to_remove {
            rparts.headers.remove(name);
        }
        Ok(Response::from_parts(rparts, Full::new(rbody)))
    }

    /// `/v4/websocket` upgrade: first connect to Lavalink (so its response headers, e.g.
    /// `Session-Resumed`, go back to the bot unchanged), then give the bot 101 and relay both ways.
    async fn ws(
        &self,
        mut request: Request<Incoming>,
        seq: u64,
    ) -> anyhow::Result<Response<Full<Bytes>>> {
        let key = request
            .headers()
            .get(header::SEC_WEBSOCKET_KEY)
            .context("no Sec-WebSocket-Key header")?
            .clone();
        let path = request
            .uri()
            .path_and_query()
            .map(|p| p.as_str().to_owned())
            .unwrap_or_else(|| "/".into());
        self.record.write(json!({
            "type": "ws-request",
            "seq": seq,
            "path": path,
            "headers": headers_record(request.headers()),
        }));

        let mut upstream_request = format!("ws://{}{}", self.target, path).into_client_request()?;
        for (name, value) in request.headers() {
            let name_text = name.as_str();
            if !skipped_header(name)
                && name != header::HOST
                && !name_text.starts_with("sec-websocket-")
            {
                upstream_request
                    .headers_mut()
                    .insert(name.clone(), value.clone());
            }
        }
        let (upstream_ws, upstream_response) = tokio_tungstenite::connect_async(upstream_request)
            .await
            .context("cannot open a WebSocket to Lavalink")?;
        self.record.write(json!({
            "type": "ws-response",
            "seq": seq,
            "status": upstream_response.status().as_u16(),
            "headers": headers_record(upstream_response.headers()),
        }));

        let mut response = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(
                header::SEC_WEBSOCKET_ACCEPT,
                derive_accept_key(key.as_bytes()),
            );
        for (name, value) in upstream_response.headers() {
            if !skipped_header(name) && !name.as_str().starts_with("sec-websocket-") {
                response = response.header(name, value);
            }
        }

        let record = self.record.clone();
        tokio::spawn(async move {
            match hyper::upgrade::on(&mut request).await {
                Ok(upgraded) => {
                    let downstream = WebSocketStream::from_raw_socket(
                        TokioIo::new(upgraded),
                        Role::Server,
                        None,
                    )
                    .await;
                    relay(downstream, upstream_ws, record, seq).await;
                }
                Err(error) => warn!(seq, "WebSocket upgrade failed: {error}"),
            }
        });
        Ok(response.body(Full::new(Bytes::new()))?)
    }
}

/// Relays frames both ways between two WebSockets and records them.
async fn relay<A, B>(
    downstream: WebSocketStream<A>,
    upstream: WebSocketStream<B>,
    record: Recorder,
    seq: u64,
) where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut down_write, mut down_read) = downstream.split();
    let (mut up_write, mut up_read) = upstream.split();
    let (r1, r2) = (record.clone(), record.clone());

    let from_bot = async move {
        while let Some(Ok(message)) = down_read.next().await {
            if let Some(line) = ws_record(seq, "bot->lavalink", &message) {
                r1.write(line);
            }
            if up_write.send(message).await.is_err() {
                break;
            }
        }
        let _ = up_write.close().await;
    };
    let from_lavalink = async move {
        while let Some(Ok(message)) = up_read.next().await {
            if let Some(line) = ws_record(seq, "lavalink->bot", &message) {
                r2.write(line);
            }
            if down_write.send(message).await.is_err() {
                break;
            }
        }
        let _ = down_write.close().await;
    };
    tokio::join!(from_bot, from_lavalink);
    record.write(json!({"type": "ws-closed", "seq": seq}));
}

fn ws_record(seq: u64, direction: &str, message: &Message) -> Option<Value> {
    let data = match message {
        Message::Text(text) => json!({
            "kind": "text",
            "body": serde_json::from_str::<Value>(text.as_str())
                .unwrap_or_else(|_| Value::String(text.as_str().to_owned())),
        }),
        Message::Binary(b) => json!({"kind": "binary", "length": b.len()}),
        Message::Close(frame) => json!({
            "kind": "close",
            "code": frame.as_ref().map(|c| u16::from(c.code)),
            "reason": frame.as_ref().map(|c| c.reason.as_str().to_owned()),
        }),
        // Ping/Pong/raw frames clutter the record; they are forwarded but not written.
        _ => return None,
    };
    let mut line = json!({"type": "ws", "seq": seq, "direction": direction});
    if let (Some(l), Value::Object(v)) = (line.as_object_mut(), data) {
        l.extend(v);
    }
    Some(line)
}

/// Connection-specific (hop-by-hop) and length headers: not forwarded, hyper writes them itself.
fn skipped_header(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "transfer-encoding"
            | "upgrade"
            | "te"
            | "trailer"
            | "content-length"
    )
}

/// Converts headers to a record; the password (`Authorization`) is hidden.
fn headers_record(headers: &HeaderMap<HeaderValue>) -> Value {
    let mut object = Map::new();
    for (name, value) in headers {
        let text = if name == header::AUTHORIZATION {
            "***".to_owned()
        } else {
            String::from_utf8_lossy(value.as_bytes()).into_owned()
        };
        object.insert(name.as_str().to_owned(), Value::String(text));
    }
    Value::Object(object)
}

fn body_record(body: &Bytes) -> Value {
    if body.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).into_owned()))
}

fn is_ws_request<B>(request: &Request<B>) -> bool {
    request
        .headers()
        .get(header::UPGRADE)
        .and_then(|d| d.to_str().ok())
        .is_some_and(|d| d.eq_ignore_ascii_case("websocket"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_not_recorded() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("secret"));
        h.insert("user-id", HeaderValue::from_static("123"));
        let record = headers_record(&h);
        assert_eq!(record["authorization"], "***");
        assert_eq!(record["user-id"], "123");
    }

    #[test]
    fn json_body_is_parsed() {
        assert_eq!(body_record(&Bytes::from_static(br#"{"a":1}"#))["a"], 1);
        assert_eq!(body_record(&Bytes::from_static(b"plain")), "plain");
        assert_eq!(body_record(&Bytes::new()), Value::Null);
    }

    #[test]
    fn default_options_and_flags() {
        let a = Options::parse(&["--target".into(), "10.0.0.5:2333".into()]).unwrap();
        assert_eq!(a.target, "10.0.0.5:2333");
        assert_eq!(a.listen.port(), 2336);
        assert!(Options::parse(&["--unknown".into()]).is_err());
        assert!(Options::parse(&["--listen".into()]).is_err());
    }
}
