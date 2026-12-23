//! Voice gateway connection (v8): Hello → Identify → Ready → IP discovery → Select Protocol →
//! Session Description, periodic Heartbeat (with `seq_ack`) and close.
//!
//! M1 scope: handshake and staying connected. DAVE messages (21–31) are only passed out as
//! [`Event`]s, not handled (M2). Resume (op 7) is not implemented yet: since 4015 and a voice
//! server change cannot be produced on demand, the real test will be done in M7, when the bot
//! sends the `voice` PATCH.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::close_code::{self, Action};
use crate::{binary, ip_discovery, mode, opcode};

/// The information the bot gives Lavalink with the `voice` PATCH + guild and bot id.
#[derive(Debug, Clone)]
pub struct VoiceInfo {
    pub guild_id: String,
    pub user_id: String,
    pub session_id: String,
    pub token: String,
    /// `VOICE_SERVER_UPDATE.endpoint`, e.g. `c-mxp01-7cf748fb.discord.media:2087` (with port).
    pub endpoint: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// `max_dave_protocol_version` in Identify. 0 = no DAVE support.
    pub max_dave_version: u8,
    /// The gateway and the UDP server may be on local or private addresses, and the gateway
    /// unencrypted (`ws://127.0.0.1:…`): for the load test's fake Discord only. Off on servers,
    /// where the endpoint comes from a bot: it could otherwise make the server connect into its
    /// own network.
    pub allow_private: bool,
}

/// Most time from starting to connect to the gateway to its WebSocket being open (DNS, TCP,
/// TLS, upgrade): a gateway that never answers does not hold the attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Events reported out during the connection (for logging and later stages).
#[derive(Debug)]
pub enum Event {
    /// JSON message we sent (not redacted; use [`redact_for_log`] before logging).
    Outgoing(Value),
    /// JSON message from the server (not redacted).
    Incoming(Value),
    /// Binary DAVE frame from the server.
    IncomingBinary { seq: u16, op: u8, payload: Vec<u8> },
    /// Binary DAVE frame we sent (`[opcode][payload]`).
    OutgoingBinary { op: u8, payload: Vec<u8> },
    /// UDP socket to send RTP on (the same one used for IP discovery) and server address.
    UdpReady {
        socket: Arc<UdpSocket>,
        /// std copy bound to the same local port: the send thread (M4) sends with it.
        /// May be non-blocking (shares options with the tokio copy): `WouldBlock` must be
        /// retried.
        send_socket: Arc<std::net::UdpSocket>,
        server: SocketAddr,
        ssrc: u32,
    },
    /// Result of UDP IP discovery.
    IpDiscovered {
        local: SocketAddr,
        server: SocketAddr,
        external_address: String,
        external_port: u16,
    },
}

/// Message to send from outside the connection (e.g. the DAVE session).
#[derive(Debug, Clone)]
pub enum OutgoingMessage {
    /// JSON message (`{"op": .., "d": ..}`).
    Json(Value),
    /// Binary DAVE message: opcode + payload (no sequence number).
    Binary { op: u8, payload: Vec<u8> },
}

/// How the connection ended.
#[derive(Debug, Clone)]
pub struct Close {
    pub code: Option<u16>,
    pub reason: String,
    pub meaning: &'static str,
    pub action: Action,
    /// Did we close the connection (`stop` signal)?
    pub closed_by_us: bool,
}

impl Close {
    /// We closed it (a stop).
    fn by_us() -> Self {
        Close {
            code: Some(1000),
            reason: String::new(),
            meaning: "closed by us",
            action: Action::DoNotReconnect,
            closed_by_us: true,
        }
    }

    fn from_server(code: Option<u16>, reason: String) -> Self {
        let (meaning, action) = match code {
            Some(c) => close_code::interpret(c),
            None => ("dropped without a close frame", Action::Unknown),
        };
        Close {
            code,
            reason,
            meaning,
            action,
            closed_by_us: false,
        }
    }
}

/// Hides secrets in the copy to be logged: the voice `token` in Identify/Resume and the
/// `secret_key` in Session Description.
pub fn redact_for_log(message: &Value) -> Value {
    let mut v = message.clone();
    let op = v["op"].as_u64();
    if let Some(d) = v.get_mut("d").and_then(Value::as_object_mut) {
        if matches!(op, Some(0) | Some(7)) && d.contains_key("token") {
            d.insert("token".into(), json!("***"));
        }
        if op == Some(4) && d.contains_key("secret_key") {
            d.insert("secret_key".into(), json!("***"));
        }
    }
    v
}

/// `endpoint` → gateway URL. Discord is always `wss://`. Unencrypted `ws://` is accepted only
/// with `allow_private` and on the local machine (`ws://127.0.0.1:…`, `ws://localhost:…`), for
/// the fake server of the load test; everything else becomes `wss://`.
fn gateway_url(endpoint: &str, allow_private: bool) -> String {
    if let Some(rest) = endpoint.strip_prefix("ws://")
        && allow_private
    {
        let rest = rest.trim_end_matches('/');
        let host = rest.rsplit_once(':').map_or(rest, |(a, _)| a);
        if matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
            return format!("ws://{rest}/?v=8");
        }
    }
    let rest = endpoint
        .trim_start_matches("wss://")
        .trim_start_matches("ws://")
        .trim_end_matches('/');
    format!("wss://{rest}/?v=8")
}

/// The voice endpoint's host name does not resolve: the voice server it named is gone (or the
/// voice info is stale), so the same voice info will not connect again. Carried in the error
/// [`run`] returns; test with [`is_host_not_found`]. Displays as the resolver error it wraps, so
/// the error text (logs, the close reason sent to the client) is the same as without it.
#[derive(Debug)]
pub struct HostNotFound(std::io::Error);

impl std::fmt::Display for HostNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// No source: the wrapped error is shown by `Display` already (it would show twice in `{:#}`).
impl std::error::Error for HostNotFound {}

/// Whether the connection could not be opened because the endpoint's host name does not resolve
/// ([`HostNotFound`]).
pub fn is_host_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<HostNotFound>())
}

/// Whether a failed host name lookup says the name does not exist, rather than that the lookup
/// could not be done (no network, resolver failure). Windows gives the resolver's code:
/// `WSAHOST_NOT_FOUND` (11001) and `WSANO_DATA` (11004) count, `WSATRY_AGAIN` (11002) and the
/// rest do not. On Unix the standard library keeps only the `getaddrinfo` message, not its code
/// (`failed to lookup address information: <gai_strerror text>`), so only a message that says the
/// name does not exist counts, compared case-insensitively ([`NO_HOST_MESSAGES`]): glibc's
/// `EAI_NONAME` and `EAI_NODATA`, musl's, and macOS/BSD's. Anything else does not: a temporary
/// failure (`EAI_AGAIN`), a message translated into another language, an error with an OS error
/// code (`EAI_SYSTEM`). The safe side is not counting: then the player keeps reconnecting for the
/// full hour instead of giving up early.
fn names_no_host(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(e.raw_os_error(), Some(11001 | 11004))
    }
    #[cfg(not(windows))]
    {
        e.raw_os_error().is_none() && message_names_no_host(&e.to_string())
    }
}

/// `gai_strerror` texts (lowercase) that say a host name does not exist: glibc `EAI_NONAME` and
/// `EAI_NODATA`, musl `EAI_NONAME`, macOS/BSD `EAI_NONAME`.
#[cfg_attr(windows, allow(dead_code))]
const NO_HOST_MESSAGES: [&str; 4] = [
    "name or service not known",
    "no address associated with hostname",
    "name does not resolve",
    "nodename nor servname provided, or not known",
];

/// Whether a resolver error's text holds one of [`NO_HOST_MESSAGES`] (any case).
#[cfg_attr(windows, allow(dead_code))]
fn message_names_no_host(text: &str) -> bool {
    let text = text.to_lowercase();
    NO_HOST_MESSAGES.iter().any(|m| text.contains(m))
}

/// A name that certainly exists, looked up by [`resolver_works`].
const REFERENCE_HOST: &str = "discord.com";
/// Most time [`resolver_works`] waits for its lookup.
const REFERENCE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether host names resolve at all on this machine: one lookup of a name that certainly
/// exists (nothing is connected to). Tells an endpoint that is gone ([`HostNotFound`] while this
/// is true) from a DNS or internet outage on our side (this is false too).
pub async fn resolver_works() -> bool {
    let lookup = tokio::net::lookup_host((REFERENCE_HOST, 443));
    let works = match tokio::time::timeout(REFERENCE_TIMEOUT, lookup).await {
        Ok(Ok(mut addresses)) => addresses.next().is_some(),
        _ => false,
    };
    tracing::debug!(works, "reference host name lookup");
    works
}

/// A failed lookup of the endpoint's host name as an error, marked [`HostNotFound`] if the name
/// does not exist.
fn lookup_error(e: std::io::Error) -> anyhow::Error {
    if names_no_host(&e) {
        HostNotFound(e).into()
    } else {
        e.into()
    }
}

type Gateway =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens the gateway WebSocket. Without `allow_private` the host name is resolved here and only
/// a public address is connected to: the address checked is the one used, so a name that
/// resolves to a private address (or to a public one first and a private one next, DNS
/// rebinding) cannot reach the server's own network.
async fn open(url: &str, allow_private: bool) -> anyhow::Result<Gateway> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    // Gateway messages are a few KB; the default 128 KB buffers add up to hundreds of MB over
    // thousands of connections (load test, docs/yuk-denemesi.md).
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(0);
    if allow_private {
        let (ws, _) =
            tokio_tungstenite::connect_async_with_config(url, Some(ws_config), false).await?;
        return Ok(ws);
    }
    let request = url.into_client_request()?;
    let host = request
        .uri()
        .host()
        .context("no host in the voice endpoint")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = request.uri().port_u16().unwrap_or(443);
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(lookup_error)?
        .filter(|a| crate::address::is_public(a.ip()))
        .collect();
    let mut tcp = None;
    let mut last_error = None;
    for a in addresses {
        match tokio::net::TcpStream::connect(a).await {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let Some(tcp) = tcp else {
        match last_error {
            Some(e) => return Err(e.into()),
            None => bail!("the voice endpoint {host} has no public address"),
        }
    };
    let (ws, _) =
        tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(ws_config), None)
            .await?;
    Ok(ws)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|s| s.as_millis() as u64)
        .unwrap_or(0)
}

/// Connects to the voice gateway and stays connected until `stop` fires or the server closes.
pub async fn run(
    info: &VoiceInfo,
    config: Config,
    mut stop: oneshot::Receiver<()>,
    mut from_outside: mpsc::UnboundedReceiver<OutgoingMessage>,
    mut event: impl FnMut(Event),
) -> anyhow::Result<Close> {
    crate::init_tls();
    let url = gateway_url(&info.endpoint, config.allow_private);
    // Until it is open, a close (a newer voice update, the player going away) ends the attempt
    // at once, and it gives up after CONNECT_TIMEOUT.
    let connect = tokio::time::timeout(CONNECT_TIMEOUT, open(&url, config.allow_private));
    let mut ws = tokio::select! {
        _ = &mut stop => return Ok(Close::by_us()),
        r = connect => r
            .map_err(|_| anyhow::anyhow!("voice gateway did not answer in {CONNECT_TIMEOUT:?}"))
            .and_then(|r| r)
            .with_context(|| format!("could not connect to voice gateway: {url}"))?,
    };
    tracing::info!(%url, "connected to voice gateway");

    let mut last_seq: Option<i64> = None;
    let mut heartbeat: Option<tokio::time::Interval> = None;
    let mut udp_socket: Option<Arc<UdpSocket>> = None;

    loop {
        let heartbeat_tick = async {
            match heartbeat.as_mut() {
                Some(interval) => {
                    interval.tick().await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        let outgoing: Option<Value> = tokio::select! {
            _ = &mut stop => {
                let _ = ws
                    .close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))
                    .await;
                drop(udp_socket);
                return Ok(Close::by_us());
            }
            Some(m) = from_outside.recv() => match m {
                OutgoingMessage::Json(v) => Some(v),
                OutgoingMessage::Binary { op, payload } => {
                    let frame = binary::client_frame(op, &payload);
                    event(Event::OutgoingBinary { op, payload });
                    ws.send(Message::binary(frame))
                        .await
                        .context("could not write to voice gateway")?;
                    None
                }
            },
            _ = heartbeat_tick => {
                let mut d = json!({ "t": now_ms() });
                if let Some(s) = last_seq {
                    d["seq_ack"] = json!(s);
                }
                Some(json!({ "op": opcode::HEARTBEAT, "d": d }))
            }
            message = ws.next() => match message {
                None => return Ok(Close::from_server(None, "stream ended".into())),
                Some(Err(error)) => {
                    tracing::warn!("voice gateway read error: {error}");
                    return Ok(Close::from_server(None, error.to_string()));
                }
                Some(Ok(Message::Close(frame))) => {
                    let (code, reason) = frame
                        .map(|c| (Some(u16::from(c.code)), c.reason.to_string()))
                        .unwrap_or((None, String::new()));
                    return Ok(Close::from_server(code, reason));
                }
                Some(Ok(Message::Binary(data))) => {
                    match binary::parse_server_frame(&data) {
                        Some(c) => {
                            last_seq = Some(i64::from(c.seq));
                            event(Event::IncomingBinary { seq: c.seq, op: c.op, payload: c.payload.to_vec() });
                        }
                        None => tracing::warn!(length = data.len(), "unparseable binary frame"),
                    }
                    None
                }
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(text.as_str())
                        .context("invalid JSON from voice gateway")?;
                    if let Some(s) = v["seq"].as_i64() {
                        last_seq = Some(s);
                    }
                    event(Event::Incoming(v.clone()));
                    handle(&v, info, config, &mut heartbeat, &mut udp_socket, &mut event).await?
                }
                Some(Ok(_)) => None,
            }
        };

        if let Some(v) = outgoing {
            event(Event::Outgoing(v.clone()));
            ws.send(Message::text(v.to_string()))
                .await
                .context("could not write to voice gateway")?;
        }
    }
}

/// Does what an incoming JSON message calls for; returns the reply if one is needed.
async fn handle(
    v: &Value,
    info: &VoiceInfo,
    config: Config,
    heartbeat: &mut Option<tokio::time::Interval>,
    udp_socket: &mut Option<Arc<UdpSocket>>,
    event: &mut impl FnMut(Event),
) -> anyhow::Result<Option<Value>> {
    let d = &v["d"];
    let Some(op) = v["op"].as_u64() else {
        return Ok(None);
    };
    Ok(match op as u8 {
        opcode::HELLO => {
            let ms = d["heartbeat_interval"]
                .as_f64()
                .context("no heartbeat_interval in Hello")?;
            let interval = Duration::from_secs_f64(ms / 1000.0);
            let mut i = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            *heartbeat = Some(i);
            Some(json!({
                "op": opcode::IDENTIFY,
                "d": {
                    "server_id": info.guild_id,
                    "user_id": info.user_id,
                    "session_id": info.session_id,
                    "token": info.token,
                    "max_dave_protocol_version": config.max_dave_version,
                }
            }))
        }
        opcode::READY => {
            let ssrc = d["ssrc"].as_u64().context("no ssrc in Ready")? as u32;
            let ip = d["ip"].as_str().context("no ip in Ready")?;
            let port = d["port"].as_u64().context("no port in Ready")? as u16;
            let modes: Vec<String> = d["modes"]
                .as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|m| m.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let Some(chosen) = mode::select(&modes) else {
                bail!("no supported encryption mode: {modes:?}");
            };

            let server: SocketAddr = format!("{ip}:{port}")
                .parse()
                .with_context(|| format!("could not parse Ready address: {ip}:{port}"))?;
            // The UDP server comes from the gateway: not into the server's own network.
            if !config.allow_private && !crate::address::is_public(server.ip()) {
                bail!("the voice server address is not public: {server}");
            }
            // std socket first: its clone goes to the send thread, the socket itself to tokio.
            let std_socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
            let send_socket = Arc::new(std_socket.try_clone()?);
            std_socket.set_nonblocking(true)?;
            let socket = UdpSocket::from_std(std_socket)?;
            let (external_address, external_port) =
                ip_discovery::discover(&socket, server, ssrc).await?;
            event(Event::IpDiscovered {
                local: socket.local_addr()?,
                server,
                external_address: external_address.clone(),
                external_port,
            });
            let socket = Arc::new(socket);
            event(Event::UdpReady {
                socket: socket.clone(),
                send_socket,
                server,
                ssrc,
            });
            *udp_socket = Some(socket);
            Some(json!({
                "op": opcode::SELECT_PROTOCOL,
                "d": {
                    "protocol": "udp",
                    "data": { "address": external_address, "port": external_port, "mode": chosen }
                }
            }))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_urls() {
        assert_eq!(
            gateway_url("c-otp02-e4df34be.discord.media:2053", false),
            "wss://c-otp02-e4df34be.discord.media:2053/?v=8"
        );
        assert_eq!(
            gateway_url("wss://x.discord.media:443/", false),
            "wss://x.discord.media:443/?v=8"
        );
        // Unencrypted only for the local fake Discord, and only when allowed.
        assert_eq!(
            gateway_url("ws://127.0.0.1:2350", true),
            "ws://127.0.0.1:2350/?v=8"
        );
        assert_eq!(
            gateway_url("ws://127.0.0.1:2350", false),
            "wss://127.0.0.1:2350/?v=8"
        );
        // Non-local ws:// does not stay unencrypted.
        assert_eq!(
            gateway_url("ws://evil.example:80", true),
            "wss://evil.example:80/?v=8"
        );
        assert_eq!(
            gateway_url("ws://127.0.0.1.evil.example:80", true),
            "wss://127.0.0.1.evil.example:80/?v=8"
        );
    }

    fn info(endpoint: String) -> VoiceInfo {
        VoiceInfo {
            guild_id: "1".into(),
            user_id: "2".into(),
            session_id: "s".into(),
            token: "t".into(),
            endpoint,
        }
    }

    /// A bot's endpoint may not take the server into its own network: local and private
    /// addresses, written or resolved, are refused before anything is sent.
    #[tokio::test]
    async fn private_gateways_are_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        for endpoint in [
            format!("127.0.0.1:{port}"),
            format!("ws://127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
            "10.0.0.1:443".to_owned(),
            "169.254.169.254:80".to_owned(),
        ] {
            let url = gateway_url(&endpoint, false);
            let Err(e) = open(&url, false).await else {
                panic!("{endpoint}: connected");
            };
            assert!(
                e.to_string().contains("no public address"),
                "{endpoint}: {e}"
            );
        }
        // Nothing reached the listener.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    /// A gateway that accepts the connection and never answers: a stop (a newer voice update)
    /// ends the attempt at once instead of after the handshake.
    #[tokio::test]
    async fn a_stop_ends_a_hanging_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(s);
        });
        let (stop_tx, stop_rx) = oneshot::channel();
        let (_out_tx, out_rx) = mpsc::unbounded_channel();
        let config = Config {
            max_dave_version: 0,
            allow_private: true,
        };
        let i = info(format!("ws://127.0.0.1:{port}"));
        let run = tokio::spawn(async move { run(&i, config, stop_rx, out_rx, |_| {}).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = stop_tx.send(());
        let close = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("stopped at once")
            .unwrap()
            .unwrap();
        assert!(close.closed_by_us);
        held.abort();
    }

    /// A lookup that says the name does not exist is marked; the error text stays as it was.
    #[test]
    fn host_not_found_is_marked_without_changing_the_text() {
        #[cfg(windows)]
        let (missing, other) = (
            std::io::Error::from_raw_os_error(11001),
            std::io::Error::from_raw_os_error(11002),
        );
        #[cfg(not(windows))]
        let (missing, other) = (
            std::io::Error::other(
                "failed to lookup address information: Name or service not known",
            ),
            std::io::Error::from_raw_os_error(101),
        );
        let wrap = |e: anyhow::Error| e.context("could not connect to voice gateway: wss://x/?v=8");
        let text = format!("{:#}", wrap(anyhow::Error::from(clone(&missing))));
        let marked = wrap(lookup_error(missing));
        assert!(is_host_not_found(&marked));
        assert_eq!(format!("{marked:#}"), text);
        // A temporary failure (Windows) or an OS error during the lookup (Unix): not marked.
        assert!(!is_host_not_found(&wrap(lookup_error(other))));
        // Nor any other failure to connect.
        assert!(!is_host_not_found(&anyhow::anyhow!(
            "voice gateway did not answer in 10s"
        )));
    }

    /// Unix: only resolver messages that say the name does not exist count.
    #[test]
    fn only_no_such_host_messages_count() {
        let lookup = |m: &str| format!("failed to lookup address information: {m}");
        for m in [
            "Name or service not known",
            "No address associated with hostname",
            "Name does not resolve",
            "nodename nor servname provided, or not known",
        ] {
            assert!(message_names_no_host(&lookup(m)), "{m}");
            assert!(message_names_no_host(&lookup(&m.to_uppercase())), "{m}");
        }
        for m in [
            "Temporary failure in name resolution",
            "Try again",
            "Nom ou service inconnu",
            "connection refused",
        ] {
            assert!(!message_names_no_host(&lookup(m)), "{m}");
        }
        #[cfg(not(windows))]
        {
            let other = |m: &str| std::io::Error::other(lookup(m));
            assert!(names_no_host(&other("Name or service not known")));
            assert!(names_no_host(&other("Name does not resolve")));
            assert!(!names_no_host(&other(
                "Temporary failure in name resolution"
            )));
            assert!(!names_no_host(&other("Try again")));
            assert!(!names_no_host(&std::io::Error::from_raw_os_error(101)));
            assert!(!names_no_host(&std::io::Error::other("unrelated")));
        }
    }

    fn clone(e: &std::io::Error) -> std::io::Error {
        match e.raw_os_error() {
            Some(code) => std::io::Error::from_raw_os_error(code),
            None => std::io::Error::other(e.to_string()),
        }
    }

    #[test]
    fn secrets_are_redacted() {
        let identify = json!({"op": 0, "d": {"token": "secret", "session_id": "s"}});
        assert_eq!(redact_for_log(&identify)["d"]["token"], "***");
        assert_eq!(redact_for_log(&identify)["d"]["session_id"], "s");

        let session = json!({"op": 4, "d": {"secret_key": [1, 2, 3], "mode": "m"}});
        assert_eq!(redact_for_log(&session)["d"]["secret_key"], "***");

        let hb = json!({"op": 3, "d": {"t": 1, "token": "x"}});
        assert_eq!(
            redact_for_log(&hb),
            hb,
            "only the Identify/Resume token is redacted"
        );
    }
}
