//! `rl-tools latency`: how long a command takes to be heard.
//!
//! N players on the real audio engine play the file served by `serve` through `fake-discord
//! --index <same file>` (no DAVE: the listener has to see the source packets). Every round runs
//! the same commands a few seconds apart on all players at once and writes a
//! `{"type": "cmd", "guild", "name", "t_ms"}` line for each; `tools/load/latency.py` matches them
//! with the listener's `probe` lines (the first change that shows the command was heard).
//!
//! Commands: seek, pause, resume, volume 50, volume 100, filter (bassboost) on, off, a new track
//! while playing (skip), stop.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rl_player::{Player, Shared, TrackSource};
use rl_voice::connection::VoiceInfo;
use serde_json::json;
use tracing::info;

use crate::script::FilterKind;

pub struct Options {
    pub url: String,
    pub discord: String,
    pub players: usize,
    pub rounds: usize,
    pub depth: usize,
    /// Time between two commands (ms).
    pub gap_ms: u64,
    /// Nightcore on all the time; the commands are volume 0 (`mute`) and back to 100
    /// (`unmute`), told apart by the listener's level (timescale output is never source).
    pub nightcore: bool,
    /// Commands right after a track change: volume 0.5 s after play (`early-volume`), pause
    /// 0.2 s after a skip (`early-pause`).
    pub early: bool,
    /// CPU check instead of latency: play, pause and resume all, each held this long (s); the
    /// process's CPU is sampled from outside, the `cmd` lines say when each phase started.
    pub hold_s: Option<u64>,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            url: "http://127.0.0.1:2340/x.webm".into(),
            discord: "ws://127.0.0.1:2350".into(),
            players: 20,
            rounds: 3,
            depth: 15,
            gap_ms: 2500,
            nightcore: false,
            early: false,
            hold_s: None,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--url" => a.url = value()?.clone(),
                "--discord" => a.discord = value()?.clone(),
                "--players" => a.players = value()?.parse()?,
                "--rounds" => a.rounds = value()?.parse()?,
                "--depth" => a.depth = value()?.parse()?,
                "--gap" => a.gap_ms = value()?.parse()?,
                "--nightcore" => a.nightcore = true,
                "--early" => a.early = true,
                "--hold" => a.hold_s = Some(value()?.parse()?),
                d => anyhow::bail!("unknown option: {d}"),
            }
        }
        Ok(a)
    }
}

fn record(guild: u64, name: &str) {
    let t_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    println!(
        "{}",
        json!({"type": "cmd", "guild": guild, "name": name, "t_ms": t_ms})
    );
}

/// Send-side view of the same run: whether a listener-side gap came from an empty queue (nulled
/// while playing) or from the send thread waking late.
fn sender_summary(players: &[(u64, Arc<Player>)]) {
    let (mut nulled, mut ticks, mut catchup, mut late_wakeups, mut wakeup_max) = (0, 0, 0, 0, 0);
    let (mut long_intervals, mut interval_max, mut silence) = (0, 0, 0);
    let (mut produce_over_40, mut produce_max) = (0, 0);
    for (_, p) in players {
        let Some(m) = p.metrics() else { continue };
        let s = &m.send_stats;
        nulled += s.nulled;
        ticks += s.ticks;
        catchup = catchup.max(s.longest_catchup);
        late_wakeups += s.wakeup.at_or_above(20_000);
        wakeup_max = wakeup_max.max(s.wakeup.max_us);
        long_intervals += s.interval.at_or_above(40_000);
        interval_max = interval_max.max(s.interval.max_us);
        silence += m.silence_frames;
        produce_over_40 += m.production_interval.at_or_above(40_000);
        produce_max = produce_max.max(m.production_interval.max_us);
    }
    println!(
        "{}",
        json!({"type": "sender", "ticks": ticks, "nulled": nulled, "silence_frames": silence,
               "longest_catchup": catchup, "wakeups_late_20ms": late_wakeups,
               "wakeup_max_ms": wakeup_max as f64 / 1000.0,
               "intervals_over_40ms": long_intervals,
               "interval_max_ms": interval_max as f64 / 1000.0,
               "produce_gaps_over_40ms": produce_over_40,
               "produce_gap_max_ms": produce_max as f64 / 1000.0})
    );
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let shared = Shared::new(rl_youtube::youtube::YouTube::new(http, None), a.depth)
        .with_voice_allow_private(true);
    let source = TrackSource::Url {
        url: a.url.clone(),
        mp4: false,
    };
    let mut players = Vec::new();
    for i in 0..a.players as u64 {
        let guild = 2_000_000 + i;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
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
        players.push((guild, p));
    }
    info!(
        players = a.players,
        depth = a.depth,
        "latency test starting"
    );
    let gap = Duration::from_millis(a.gap_ms);
    // Every player runs the command; spread over 1 ms so the lines keep the order.
    let all = |name: &'static str, f: &dyn Fn(&Player)| {
        for (guild, p) in &players {
            record(*guild, name);
            f(p);
        }
    };
    if a.nightcore {
        for (_, p) in &players {
            p.filters(FilterKind::Nightcore.body());
        }
        for round in 0..a.rounds {
            info!(round, "round");
            all("start", &|p| p.play(source.clone(), 10_000));
            tokio::time::sleep(gap * 2).await;
            all("mute", &|p| p.volume(0));
            tokio::time::sleep(gap).await;
            all("unmute", &|p| p.volume(100));
            tokio::time::sleep(gap).await;
            if round + 1 == a.rounds {
                sender_summary(&players);
            }
            all("stop", &|p| p.stop());
            tokio::time::sleep(gap).await;
        }
        info!("latency test finished");
        return Ok(());
    }
    if let Some(hold) = a.hold_s {
        let hold = Duration::from_secs(hold);
        all("start", &|p| p.play(source.clone(), 10_000));
        tokio::time::sleep(hold).await;
        all("pause", &|p| p.pause(true));
        tokio::time::sleep(hold).await;
        all("resume", &|p| p.pause(false));
        tokio::time::sleep(hold).await;
        sender_summary(&players);
        all("stop", &|p| p.stop());
        tokio::time::sleep(gap).await;
        info!("latency test finished");
        return Ok(());
    }
    if a.early {
        for round in 0..a.rounds {
            info!(round, "round");
            all("start", &|p| p.play(source.clone(), 10_000));
            tokio::time::sleep(Duration::from_millis(500)).await;
            all("early-volume", &|p| p.volume(50));
            tokio::time::sleep(gap).await;
            all("volume100", &|p| p.volume(100));
            tokio::time::sleep(gap).await;
            all("skip", &|p| p.play(source.clone(), 30_000));
            tokio::time::sleep(Duration::from_millis(200)).await;
            all("early-pause", &|p| p.pause(true));
            tokio::time::sleep(gap).await;
            all("resume", &|p| p.pause(false));
            tokio::time::sleep(gap).await;
            if round + 1 == a.rounds {
                sender_summary(&players);
            }
            all("stop", &|p| p.stop());
            tokio::time::sleep(gap).await;
        }
        info!("latency test finished");
        return Ok(());
    }
    for round in 0..a.rounds {
        info!(round, "round");
        all("start", &|p| p.play(source.clone(), 10_000));
        tokio::time::sleep(gap * 2).await;
        all("seek", &|p| p.seek(60_000));
        tokio::time::sleep(gap).await;
        all("pause", &|p| p.pause(true));
        tokio::time::sleep(gap).await;
        all("resume", &|p| p.pause(false));
        tokio::time::sleep(gap).await;
        all("volume", &|p| p.volume(50));
        tokio::time::sleep(gap).await;
        all("volume100", &|p| p.volume(100));
        tokio::time::sleep(gap).await;
        all("filter", &|p| p.filters(FilterKind::Bassboost.body()));
        tokio::time::sleep(gap).await;
        all("filteroff", &|p| p.filters(json!({})));
        tokio::time::sleep(gap).await;
        all("skip", &|p| p.play(source.clone(), 30_000));
        tokio::time::sleep(gap).await;
        if round + 1 == a.rounds {
            sender_summary(&players);
        }
        all("stop", &|p| p.stop());
        tokio::time::sleep(gap).await;
    }
    info!("latency test finished");
    Ok(())
}
