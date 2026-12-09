//! `rl-tools load-lavalink`: the same as `load`, but with a (local, test) Lavalink as the audio engine.
//!
//! It connects to Lavalink's WebSocket (session), every player is set up with
//! `PATCH /v4/sessions/{id}/players/{guild}`: `voice` (fake-discord's `wss://` address) +
//! `track.identifier` (serve's http URL) + `volume`. When the track ends it is given again. CPU
//! and memory of the Lavalink process are measured with the Windows API from the process given by
//! `--pid`. The output format is the same as `load` (`tools/load/analyze.py` reads both).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use futures_util::StreamExt;
use hyper::Method;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{info, warn};

/// First guild id; snowflake-shaped, as NodeLink refuses any other player path.
const GUILD_BASE: u64 = 100_000_000_000_000_000;

pub struct Options {
    pub lavalink: String,
    pub password: String,
    pub pid: u32,
    pub url: String,
    /// Track identifiers played in turn instead of `url` (e.g. YouTube video ids; soak test).
    pub tracks: Vec<String>,
    pub discord: String,
    pub stages: Vec<usize>,
    pub warmup: u64,
    pub duration: u64,
    pub volume: u16,
    pub rate: usize,
    /// After the stages: stop all, wait 2 s, play again, N rounds.
    pub replay: usize,
    /// Load every track first and play it by `track.encoded` (for servers without
    /// `track.identifier` in a player update, e.g. NodeLink).
    pub encoded: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            lavalink: "127.0.0.1:2400".into(),
            password: "load-test".into(),
            pid: 0,
            url: "http://127.0.0.1:2340/x.webm".into(),
            tracks: Vec::new(),
            discord: "127.0.0.1:2352".into(),
            stages: vec![10],
            warmup: 10,
            duration: 60,
            volume: 100,
            rate: 50,
            replay: 0,
            encoded: false,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--lavalink" => a.lavalink = value()?.clone(),
                "--password" => a.password = value()?.clone(),
                // `password = "..."` from a RezaletLink config file (not echoed anywhere).
                "--password-file" => a.password = password_from_config(value()?)?,
                // Comma-separated identifiers, or @file with one per line (# comments).
                "--tracks" => a.tracks = read_tracks(value()?)?,
                "--pid" => a.pid = value()?.parse()?,
                "--url" => a.url = value()?.clone(),
                "--discord" => a.discord = value()?.clone(),
                "--stages" => {
                    a.stages = value()?
                        .split(',')
                        .map(|k| k.trim().parse())
                        .collect::<Result<_, _>>()
                        .context("--stages: like 10,50,100")?
                }
                "--warmup" => a.warmup = value()?.parse()?,
                "--duration" => a.duration = value()?.parse()?,
                "--volume" => a.volume = value()?.parse()?,
                "--rate" => a.rate = value()?.parse::<usize>()?.max(1),
                "--replay" => a.replay = value()?.parse()?,
                "--encoded" => a.encoded = true,
                d => anyhow::bail!("unknown option: {d}"),
            }
        }
        if a.pid == 0 {
            anyhow::bail!("--pid: the Lavalink (java.exe) process id is required");
        }
        Ok(a)
    }
}

fn password_from_config(path: &str) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {path}"))?;
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("password"))
        .filter_map(|l| l.trim_start().strip_prefix('='))
        .map(|v| {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.split('"').next())
                .unwrap_or(v);
            v.to_owned()
        })
        .next()
        .with_context(|| format!("no password in {path}"))
}

fn read_tracks(v: &str) -> anyhow::Result<Vec<String>> {
    let list: Vec<String> = match v.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {path}"))?
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect(),
        None => v
            .split(',')
            .map(|x| x.trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect(),
    };
    anyhow::ensure!(!list.is_empty(), "--tracks is empty");
    Ok(list)
}

/// The identifier of the next track: `url`, or the next of `tracks` in turn.
struct Picker {
    url: String,
    tracks: Vec<String>,
    next: AtomicU64,
    /// identifier → encoded track (`--encoded`).
    encoded: HashMap<String, String>,
}

impl Picker {
    fn body(&self) -> Value {
        let identifier = if self.tracks.is_empty() {
            self.url.clone()
        } else {
            let i = self.next.fetch_add(1, Ordering::Relaxed) as usize;
            self.tracks[i % self.tracks.len()].clone()
        };
        match self.encoded.get(&identifier) {
            Some(e) => json!({"track": {"encoded": e}}),
            None => json!({"track": {"identifier": identifier}}),
        }
    }
}

#[derive(Default)]
struct Counters {
    started: AtomicU64,
    finished: AtomicU64,
    errors: AtomicU64,
    stuck: AtomicU64,
    closed: AtomicU64,
    /// guild → time of the PATCH (until the first `TrackStartEvent`).
    pending: Mutex<HashMap<u64, Instant>>,
    first_audio_ms: Mutex<Vec<u64>>,
    /// `frameStats` of the last `stats` message.
    frames: Mutex<Option<Value>>,
}

/// The Lavalink process's `(CPU time in 100 ns, working set bytes)`.
#[cfg(windows)]
#[allow(unsafe_code)] // Win32 calls; each only fills local structs.
fn measure_process(pid: u32) -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let number = |f: &FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    // SAFETY: the handle is opened and closed in this function; pointers point to local structs.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            return None;
        }
        let (mut a, mut b, mut c, mut k) = (zero, zero, zero, zero);
        let times = GetProcessTimes(h, &mut a, &mut b, &mut c, &mut k) != 0;
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let memory = K32GetProcessMemoryInfo(h, &mut m, m.cb) != 0;
        CloseHandle(h);
        (times && memory).then(|| (number(&c) + number(&k), m.WorkingSetSize as u64))
    }
}

/// Linux: from `/proc/<pid>/stat` (utime + stime, clock ticks of 10 ms) and `/proc/<pid>/status`
/// (`VmRSS`).
#[cfg(target_os = "linux")]
fn measure_process(pid: u32) -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks: u64 = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss_kb: u64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    // USER_HZ is 100 on practically every Linux: one tick = 10 ms = 100_000 × 100 ns.
    Some((ticks * 100_000, rss_kb * 1024))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn measure_process(_pid: u32) -> Option<(u64, u64)> {
    None
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let counters = Arc::new(Counters::default());

    // Session.
    let mut request = format!("ws://{}/v4/websocket", a.lavalink).into_client_request()?;
    let h = request.headers_mut();
    h.insert("Authorization", a.password.parse()?);
    // A snowflake-shaped id: NodeLink refuses the WebSocket for anything else.
    h.insert("User-Id", "100000000000000001".parse()?);
    h.insert("Client-Name", "rl-load/0.1".parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .context("Lavalink WebSocket")?;
    let session = loop {
        let m = ws.next().await.context("Lavalink closed")??;
        let v: Value = serde_json::from_str(m.to_text()?)?;
        if v["op"] == "ready" {
            break v["sessionId"].as_str().context("sessionId")?.to_owned();
        }
    };
    info!(%session, lavalink = %a.lavalink, "Lavalink session opened");

    let player_url = move |root: &str, guild: u64| {
        format!("http://{root}/v4/sessions/{session}/players/{guild}")
    };
    let mut encoded = HashMap::new();
    if a.encoded {
        let ids = if a.tracks.is_empty() {
            vec![a.url.clone()]
        } else {
            a.tracks.clone()
        };
        for id in ids {
            let url = format!(
                "http://{}/v4/loadtracks?identifier={}",
                a.lavalink,
                percent_encode(&id)
            );
            let r = http
                .request(Method::GET, &url, &[("authorization", &a.password)], None)
                .await
                .map_err(anyhow::Error::msg)?;
            let v: Value = serde_json::from_slice(&r.body).context("loadtracks")?;
            let e = v["data"]["encoded"]
                .as_str()
                .with_context(|| format!("loadtracks {id}: {v}"))?;
            encoded.insert(id, e.to_owned());
        }
        info!(tracks = encoded.len(), "tracks loaded (played by encoded)");
    }
    let picker = Arc::new(Picker {
        url: a.url.clone(),
        tracks: a.tracks.clone(),
        next: AtomicU64::new(0),
        encoded,
    });
    let play_body = {
        let picker = picker.clone();
        move |_: &Options| picker.body()
    };

    // Events: start, end (play again), error, stuck, close, stats.
    {
        let (counters, http, password, root, picker) = (
            counters.clone(),
            http.clone(),
            a.password.clone(),
            a.lavalink.clone(),
            picker.clone(),
        );
        let player_url = player_url.clone();
        tokio::spawn(async move {
            while let Some(Ok(m)) = ws.next().await {
                let Ok(text) = m.to_text() else { continue };
                let Ok(v) = serde_json::from_str::<Value>(text) else {
                    continue;
                };
                if v["op"] == "stats" {
                    *counters.frames.lock().unwrap() = Some(v["frameStats"].clone());
                    continue;
                }
                if v["op"] != "event" {
                    continue;
                }
                let guild: u64 = v["guildId"]
                    .as_str()
                    .and_then(|g| g.parse().ok())
                    .unwrap_or(0);
                match v["type"].as_str().unwrap_or("") {
                    "TrackStartEvent" => {
                        counters.started.fetch_add(1, Ordering::Relaxed);
                        if let Some(t) = counters.pending.lock().unwrap().remove(&guild) {
                            counters
                                .first_audio_ms
                                .lock()
                                .unwrap()
                                .push(t.elapsed().as_millis() as u64);
                        }
                    }
                    "TrackEndEvent" => {
                        counters.finished.fetch_add(1, Ordering::Relaxed);
                        // Next track on a natural end; with a track list also after a load
                        // failure (a few seconds later), so the soak test keeps playing.
                        let failed = v["reason"] == "loadFailed" && !picker.tracks.is_empty();
                        if v["reason"] == "finished" || failed {
                            if failed {
                                warn!(guild, "track failed to load, playing the next one");
                            }
                            let (http, password, url, body) = (
                                http.clone(),
                                password.clone(),
                                player_url(&root, guild),
                                picker.body().to_string(),
                            );
                            tokio::spawn(async move {
                                if failed {
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                }
                                let _ = http
                                    .request(
                                        Method::PATCH,
                                        &url,
                                        &[
                                            ("authorization", &password),
                                            ("content-type", "application/json"),
                                        ],
                                        Some(body.into_bytes()),
                                    )
                                    .await;
                            });
                        }
                    }
                    "TrackExceptionEvent" => {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                        warn!(guild, error = %v["exception"], "TrackExceptionEvent");
                    }
                    "TrackStuckEvent" => {
                        counters.stuck.fetch_add(1, Ordering::Relaxed);
                    }
                    "WebSocketClosedEvent" => {
                        counters.closed.fetch_add(1, Ordering::Relaxed);
                        warn!(guild, code = %v["code"], reason = %v["reason"], "WebSocketClosedEvent");
                    }
                    _ => {}
                }
            }
            warn!("Lavalink WebSocket closed");
        });
    }

    let mut players = 0usize;
    for &target in &a.stages {
        let interval = Duration::from_secs_f64(1.0 / a.rate as f64);
        while players < target {
            let guild = GUILD_BASE + players as u64;
            let body = json!({
                "voice": {
                    "token": "test", "endpoint": a.discord,
                    "sessionId": format!("s{players}"), "channelId": (guild + 7).to_string()
                },
                "track": picker.body()["track"].clone(),
                "volume": a.volume,
            });
            counters
                .pending
                .lock()
                .unwrap()
                .insert(guild, Instant::now());
            crate::load::play_record(guild, "connect");
            let r = http
                .request(
                    Method::PATCH,
                    &player_url(&a.lavalink, guild),
                    &[
                        ("authorization", &a.password),
                        ("content-type", "application/json"),
                    ],
                    Some(body.to_string().into_bytes()),
                )
                .await
                .map_err(anyhow::Error::msg)?;
            if !r.status.is_success() {
                anyhow::bail!("PATCH {}: {}", r.status, String::from_utf8_lossy(&r.body));
            }
            players += 1;
            tokio::time::sleep(interval).await;
        }
        info!(players, warmup = a.warmup, "stage ready");
        tokio::time::sleep(Duration::from_secs(a.warmup)).await;

        let (errors0, stuck0, closed0) = (
            counters.errors.load(Ordering::Relaxed),
            counters.stuck.load(Ordering::Relaxed),
            counters.closed.load(Ordering::Relaxed),
        );
        let mut system = rl_api::system::CpuMeter::new();
        let start = Instant::now();
        let (cpu0, _) =
            measure_process(a.pid).context("cannot measure the Lavalink process (--pid)")?;
        let mut peak_memory = 0u64;
        let mut samples = Vec::new();
        let (mut previous_t, mut previous_cpu) = (start, cpu0);
        while start.elapsed() < Duration::from_secs(a.duration) {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let (cpu, ws) = measure_process(a.pid).context("the Lavalink process is gone")?;
            let now = Instant::now();
            let core_usage =
                (cpu - previous_cpu) as f64 / 1e7 / now.duration_since(previous_t).as_secs_f64();
            let (_, sys) = system.measure(cores);
            (previous_t, previous_cpu) = (now, cpu);
            peak_memory = peak_memory.max(ws);
            samples.push((core_usage, sys));
            info!(
                players,
                core_usage = format!("{core_usage:.2}"),
                system = format!("{:.0}%", sys * 100.0),
                memory_mb = ws / (1024 * 1024),
                "measuring"
            );
        }
        let elapsed = start.elapsed().as_secs_f64();
        let (cpu1, _) = measure_process(a.pid).context("the Lavalink process is gone")?;
        let process_avg = (cpu1 - cpu0) as f64 / 1e7 / elapsed;
        let system_avg = samples.iter().map(|x| x.1).sum::<f64>() / samples.len().max(1) as f64;
        let process_peak = samples.iter().map(|x| x.0).fold(0.0f64, f64::max);
        let stats = http
            .get(
                &format!("http://{}/v4/stats", a.lavalink),
                &[("authorization", &a.password)],
            )
            .await
            .ok()
            .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .unwrap_or(Value::Null);
        let mut first = counters.first_audio_ms.lock().unwrap().clone();
        first.sort_unstable();
        let pct = |v: &[u64], o: f64| -> Value {
            if v.is_empty() {
                Value::Null
            } else {
                json!(v[((v.len() as f64 - 1.0) * o).round() as usize])
            }
        };
        let report = json!({
            "type": "load-stage",
            "engine": "lavalink",
            "players": players,
            "duration_s": (elapsed * 10.0).round() / 10.0,
            "cores": cores,
            "process_cores_avg": (process_avg * 100.0).round() / 100.0,
            "process_cores_peak": (process_peak * 100.0).round() / 100.0,
            "system_percent_avg": (system_avg * 1000.0).round() / 10.0,
            "memory_mb_peak": peak_memory / (1024 * 1024),
            "memory_kb_per_player": peak_memory / 1024 / players.max(1) as u64,
            "jvm_heap_used_mb": stats["memory"]["used"].as_u64().map(|b| b / (1024 * 1024)),
            "jvm_heap_allocated_mb": stats["memory"]["allocated"].as_u64().map(|b| b / (1024 * 1024)),
            "playing": stats["playingPlayers"],
            "lavalink_frame_stats": counters.frames.lock().unwrap().clone(),
            "first_audio_ms_p50": pct(&first, 0.5), "first_audio_ms_p99": pct(&first, 0.99),
            "first_audio_ms_max": first.last(),
            "started": counters.started.load(Ordering::Relaxed),
            "errors": counters.errors.load(Ordering::Relaxed) - errors0,
            "stuck": counters.stuck.load(Ordering::Relaxed) - stuck0,
            "closed": counters.closed.load(Ordering::Relaxed) - closed0,
        });
        println!("{report}");
        info!("stage result: {report}");
    }
    let patch = |guild: u64, body: Value| {
        let (http, password, url) = (
            http.clone(),
            a.password.clone(),
            player_url(&a.lavalink, guild),
        );
        async move {
            http.request(
                Method::PATCH,
                &url,
                &[
                    ("authorization", &password),
                    ("content-type", "application/json"),
                ],
                Some(body.to_string().into_bytes()),
            )
            .await
            .map_err(anyhow::Error::msg)
        }
    };
    // On replay Lavalink may not answer some PATCHes (until it loads the track) within 15 s:
    // they are counted and skipped.
    let mut patch_errors = 0u64;
    for round in 0..a.replay {
        for i in 0..players {
            if let Err(e) = patch(GUILD_BASE + i as u64, json!({"track": {"encoded": null}})).await
            {
                patch_errors += 1;
                warn!("stop PATCH: {e}");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let interval = Duration::from_secs_f64(1.0 / a.rate as f64);
        for i in 0..players {
            let guild = GUILD_BASE + i as u64;
            crate::load::play_record(guild, "switch");
            if let Err(e) = patch(guild, play_body(&a)).await {
                patch_errors += 1;
                warn!(guild, "play PATCH: {e}");
            }
            tokio::time::sleep(interval).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        info!(round, patch_errors, "replay round finished");
    }
    info!(patch_errors, "load test finished");
    Ok(())
}

/// Query-string escaping of everything but unreserved characters.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
