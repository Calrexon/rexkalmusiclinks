//! `rl-tools load`: runs N players on the real audio engine (rl-player) and measures under load.
//!
//! Every player is a separate "guild": it connects to `fake-discord` (local `ws://`, no DAVE)
//! and plays the file served by `serve` (YouTube is not used). When the track ends it starts
//! again. The player count grows in `--stages` steps; at every step it first waits `--warmup` s,
//! then measures for `--duration` s:
//! - process CPU (in cores) and system load, memory (working set),
//! - the senders' frame counts (`sent` / `nulled` / expected) and send interval percentiles,
//! - time to first audio, error / stuck / close counts.
//!
//! Every stage writes one JSON line (`"type": "load-stage"`) to stdout.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use rl_player::{EndReason, Player, PlayerEvent, Shared, TrackSource};
use rl_sender::Histogram;
use rl_voice::connection::VoiceInfo;
use serde_json::{Value, json};
use tracing::info;

use crate::script::FilterKind;

pub struct Options {
    pub url: String,
    pub mp4: bool,
    /// A SoundCloud track URL to play instead of `url` (HLS AAC from SoundCloud itself).
    pub soundcloud: Option<String>,
    /// A Bandcamp track URL to play instead of `url` (MP3 from Bandcamp itself).
    pub bandcamp: Option<String>,
    /// A live Twitch channel URL to play instead of `url`.
    pub twitch: Option<String>,
    pub discord: String,
    pub stages: Vec<usize>,
    pub warmup: u64,
    pub duration: u64,
    pub volume: u16,
    pub filter: Option<FilterKind>,
    /// Players started per second.
    pub rate: usize,
    pub depth: usize,
    /// After the stages: stop all, wait 2 s, play again (first audio while connected), N rounds.
    pub replay: usize,
    /// After the stages (and replay): close every player and watch the memory for this many
    /// seconds (`"type": "load-release"` lines every 5 s). 0: off.
    pub release: u64,
    /// Run stages (+ replay + release) this many times; with `--release` it shows whether the
    /// memory after a load returns to the same level every time.
    pub cycles: usize,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            url: "http://127.0.0.1:2340/".into(),
            mp4: false,
            soundcloud: None,
            bandcamp: None,
            twitch: None,
            discord: "ws://127.0.0.1:2350".into(),
            stages: vec![10],
            warmup: 10,
            duration: 60,
            volume: 100,
            filter: None,
            rate: 50,
            depth: 15,
            replay: 0,
            release: 0,
            cycles: 1,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--url" => a.url = value()?.clone(),
                "--mp4" => a.mp4 = true,
                "--soundcloud" => a.soundcloud = Some(value()?.clone()),
                "--bandcamp" => a.bandcamp = Some(value()?.clone()),
                "--twitch" => a.twitch = Some(value()?.clone()),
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
                "--filter" => {
                    let d = value()?;
                    a.filter =
                        Some(FilterKind::from_name(d).with_context(|| format!("filter: {d}"))?)
                }
                "--rate" => a.rate = value()?.parse::<usize>()?.max(1),
                "--depth" => a.depth = value()?.parse()?,
                "--replay" => a.replay = value()?.parse()?,
                "--release" => a.release = value()?.parse()?,
                "--cycles" => a.cycles = value()?.parse::<usize>()?.max(1),
                d => anyhow::bail!("unknown option: {d}"),
            }
        }
        if !a.stages.windows(2).all(|w| w[0] < w[1]) {
            anyhow::bail!("--stages must be increasing");
        }
        Ok(a)
    }
}

#[derive(Default)]
struct Counters {
    started: AtomicU64,
    finished: AtomicU64,
    errors: AtomicU64,
    stuck: AtomicU64,
    closed: AtomicU64,
    connected: AtomicU64,
    /// Time until the first `TrackStarted` (ms).
    first_audio_ms: Mutex<Vec<u64>>,
}

struct Entry {
    player: Arc<Player>,
    guild: u64,
}

/// One memory line: working set and committed private memory of this process, in MB.
fn memory_line(kind: &str, cycle: usize, players: usize) {
    let (_, working_set, private, _) = rl_api::system::memory();
    let mb = |b: u64| (b as f64 / 1048576.0 * 10.0).round() / 10.0;
    let t_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    println!(
        "{}",
        json!({"type": kind, "cycle": cycle, "players": players, "t_ms": t_ms,
               "working_set_mb": mb(working_set), "private_mb": mb(private)})
    );
}

/// The moment of the play command (matched with fake-discord's `fake-first-audio` lines).
pub fn play_record(guild: u64, phase: &str) {
    let t_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    println!(
        "{}",
        json!({"type": "play", "guild": guild, "phase": phase, "t_ms": t_ms})
    );
}

/// The player's current sender counters: `(ssrc, sent, nulled, ticks, interval buckets)`.
fn snapshot(p: &Player) -> Option<(u32, u64, u64, u64, Vec<u64>)> {
    let m = p.metrics()?;
    let s = m.send_stats;
    Some((m.ssrc, s.sent, s.nulled, s.ticks, s.interval.buckets))
}

fn percentile(h: &Histogram, ratio: f64) -> String {
    let total: u64 = h.buckets.iter().sum();
    if total == 0 {
        return "-".into();
    }
    let target = (total as f64 * ratio).ceil() as u64;
    let mut sum = 0;
    for (i, b) in h.buckets.iter().enumerate() {
        sum += b;
        if sum >= target {
            return match h.bounds.get(i) {
                Some(s) => format!("≤{:.1}", *s as f64 / 1000.0),
                None => format!(">{:.1}", *h.bounds.last().unwrap_or(&0) as f64 / 1000.0),
            };
        }
    }
    "-".into()
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let soundcloud = a
        .soundcloud
        .as_ref()
        .map(|_| Arc::new(rl_sources::SoundCloud::new(Arc::new(http.clone()), None)));
    let bandcamp = a
        .bandcamp
        .as_ref()
        .map(|_| Arc::new(rl_sources::Bandcamp::new(Arc::new(http.clone()))));
    let twitch = a
        .twitch
        .as_ref()
        .map(|_| Arc::new(rl_sources::Twitch::new(Arc::new(http.clone()))));
    let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), a.depth)
        .with_soundcloud(soundcloud)
        .with_bandcamp(bandcamp)
        .with_twitch(twitch)
        .with_voice_allow_private(true);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let counters = Arc::new(Counters::default());
    let mut players: Vec<Entry> = Vec::new();
    let source = match (&a.soundcloud, &a.bandcamp, &a.twitch) {
        (Some(url), _, _) => TrackSource::SoundCloud { url: url.clone() },
        (None, Some(url), _) => TrackSource::Bandcamp { url: url.clone() },
        (None, None, Some(url)) => TrackSource::Twitch { url: url.clone() },
        (None, None, None) => TrackSource::Url {
            url: a.url.clone(),
            mp4: a.mp4,
        },
    };
    info!(
        stages = ?a.stages, duration = a.duration, volume = a.volume, filter = ?a.filter, mp4 = a.mp4,
        cores, "load test starting"
    );

    let c = counters.clone();
    crate::mem::spawn_reporter(move || c.started.load(Ordering::Relaxed));
    memory_line("load-baseline", 0, 0);
    for cycle in 0..a.cycles {
        for &target in &a.stages {
            // Start `rate` players per second.
            let interval = Duration::from_secs_f64(1.0 / a.rate as f64);
            while players.len() < target {
                let i = players.len() as u64;
                let guild = 1_000_000 + i;
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let p = Arc::new(Player::new(guild, 1, shared.clone(), tx));
                p.voice_info_with_channel(
                    VoiceInfo {
                        guild_id: guild.to_string(),
                        user_id: "1".into(),
                        session_id: format!("s{i}"),
                        token: "test".into(),
                        endpoint: a.discord.clone(),
                    },
                    Some(guild + 7),
                );
                if a.volume != 100 {
                    p.volume(a.volume);
                }
                if let Some(f) = a.filter {
                    p.filters(f.body());
                }
                let played_at = Instant::now();
                play_record(guild, "connect");
                p.play(source.clone(), 0);
                // Weak: closing the player (dropping the last handle) must not wait for this task.
                let (p2, c2, s2) = (Arc::downgrade(&p), counters.clone(), source.clone());
                tokio::spawn(async move {
                    let mut first = true;
                    while let Some(event) = rx.recv().await {
                        match event {
                            PlayerEvent::TrackStarted => {
                                c2.started.fetch_add(1, Ordering::Relaxed);
                                if first {
                                    first = false;
                                    c2.first_audio_ms
                                        .lock()
                                        .unwrap()
                                        .push(played_at.elapsed().as_millis() as u64);
                                }
                            }
                            PlayerEvent::TrackEnded(r) => {
                                c2.finished.fetch_add(1, Ordering::Relaxed);
                                if r == EndReason::Finished
                                    && let Some(p) = p2.upgrade()
                                {
                                    p.play(s2.clone(), 0);
                                }
                            }
                            PlayerEvent::TrackException { .. } => {
                                c2.errors.fetch_add(1, Ordering::Relaxed);
                            }
                            PlayerEvent::TrackStuck { .. } => {
                                c2.stuck.fetch_add(1, Ordering::Relaxed);
                            }
                            PlayerEvent::VoiceClosed { .. } => {
                                c2.closed.fetch_add(1, Ordering::Relaxed);
                            }
                            PlayerEvent::Connected => {
                                c2.connected.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                });
                players.push(Entry { player: p, guild });
                tokio::time::sleep(interval).await;
            }
            info!(players = players.len(), warmup = a.warmup, "stage ready");
            tokio::time::sleep(Duration::from_secs(a.warmup)).await;

            // Measurement window.
            let before: Vec<_> = players.iter().map(|e| snapshot(&e.player)).collect();
            let (errors0, stuck0, closed0) = (
                counters.errors.load(Ordering::Relaxed),
                counters.stuck.load(Ordering::Relaxed),
                counters.closed.load(Ordering::Relaxed),
            );
            let mut meter = rl_api::system::CpuMeter::new();
            let start = Instant::now();
            let mut peak_memory = 0u64;
            let mut cpu_samples = Vec::new();
            while start.elapsed() < Duration::from_secs(a.duration) {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let (process, system) = meter.measure(cores);
                let (_, memory, _, _) = rl_api::system::memory();
                peak_memory = peak_memory.max(memory);
                cpu_samples.push((process, system));
                info!(
                    players = players.len(),
                    core_usage = format!("{:.2}", process * cores as f64),
                    system = format!("{:.0}%", system * 100.0),
                    memory_mb = memory / (1024 * 1024),
                    "measuring"
                );
            }
            let elapsed = start.elapsed().as_secs_f64();
            let after: Vec<_> = players.iter().map(|e| snapshot(&e.player)).collect();
            let reencoded: u64 = players
                .iter()
                .filter_map(|e| e.player.metrics())
                .map(|m| m.reencoded)
                .sum();

            let (mut sent, mut nulled, mut ticks) = (0u64, 0u64, 0u64);
            let mut interval_h = Histogram::new(rl_sender::INTERVAL_BOUNDS);
            let mut measured = 0usize;
            for (b, s) in before.iter().zip(&after) {
                if let (Some(b), Some(s)) = (b, s)
                    && b.0 == s.0
                {
                    measured += 1;
                    sent += s.1.saturating_sub(b.1);
                    nulled += s.2.saturating_sub(b.2);
                    ticks += s.3.saturating_sub(b.3);
                    for (i, k) in interval_h.buckets.iter_mut().enumerate() {
                        *k +=
                            s.4.get(i)
                                .copied()
                                .unwrap_or(0)
                                .saturating_sub(b.4.get(i).copied().unwrap_or(0));
                    }
                }
            }
            let avg = |f: fn(&(f64, f64)) -> f64| {
                cpu_samples.iter().map(f).sum::<f64>() / cpu_samples.len().max(1) as f64
            };
            let (process_avg, system_avg) = (avg(|x| x.0), avg(|x| x.1));
            let process_peak = cpu_samples.iter().map(|x| x.0).fold(0.0f64, f64::max);
            let mut first = counters.first_audio_ms.lock().unwrap().clone();
            first.sort_unstable();
            let pct = |v: &[u64], o: f64| -> Value {
                if v.is_empty() {
                    Value::Null
                } else {
                    json!(v[((v.len() as f64 - 1.0) * o).round() as usize])
                }
            };
            let expected = (measured as f64 * elapsed * 50.0).round() as u64;
            let report = json!({
                "type": "load-stage",
                "players": players.len(),
                "measured": measured,
                "duration_s": (elapsed * 10.0).round() / 10.0,
                "cores": cores,
                "process_cores_avg": (process_avg * cores as f64 * 100.0).round() / 100.0,
                "process_cores_peak": (process_peak * cores as f64 * 100.0).round() / 100.0,
                "system_percent_avg": (system_avg * 1000.0).round() / 10.0,
                "memory_mb_peak": peak_memory / (1024 * 1024),
                "memory_kb_per_player": peak_memory / 1024 / players.len().max(1) as u64,
                "reencoded_total": reencoded,
                "sender_threads": rl_sender::Sender::thread_count(),
                "sent": sent, "nulled": nulled, "ticks": ticks, "expected": expected,
                "missing": expected as i64 - (sent + nulled) as i64,
                "interval_p50_ms": percentile(&interval_h, 0.5),
                "interval_p99_ms": percentile(&interval_h, 0.99),
                "interval_p999_ms": percentile(&interval_h, 0.999),
                "first_audio_ms_p50": pct(&first, 0.5), "first_audio_ms_p99": pct(&first, 0.99),
                "first_audio_ms_max": first.last(),
                "connected": counters.connected.load(Ordering::Relaxed),
                "errors": counters.errors.load(Ordering::Relaxed) - errors0,
                "stuck": counters.stuck.load(Ordering::Relaxed) - stuck0,
                "closed": counters.closed.load(Ordering::Relaxed) - closed0,
            });
            println!("{report}");
            info!("stage result: {report}");
        }
        for round in 0..a.replay {
            for e in &players {
                e.player.stop();
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            let interval = Duration::from_secs_f64(1.0 / a.rate as f64);
            for e in &players {
                play_record(e.guild, "switch");
                e.player.play(source.clone(), 0);
                tokio::time::sleep(interval).await;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            info!(round, "replay round finished");
        }
        if a.release > 0 {
            let count = players.len();
            memory_line("load-release", cycle, count);
            // Dropping the handles closes the players (voice connection, decoder, buffers).
            players.clear();
            let start = Instant::now();
            while start.elapsed().as_secs() < a.release {
                tokio::time::sleep(Duration::from_secs(5)).await;
                memory_line("load-release", cycle, 0);
            }
        }
    }
    info!("load test finished");
    Ok(())
}
