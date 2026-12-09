//! `rl-tools play-check`: plays one track of a source on the real audio engine (rl-player) to
//! `fake-discord` and checks what the bot relies on: the track starts, a seek lands where asked
//! and playing continues from there, and a seek near the end lets the track end by itself
//! (`TrackEnded(Finished)`). Live streams (Twitch) are not seekable: only start and steady playing
//! are checked. Prints one JSON line with the measurements; the exit code is 1 if a check fails.
//!
//! The source is reached the way the server does it (the same clients, a fresh stream url).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use rl_player::{EndReason, Player, PlayerEvent, Shared, TrackSource};
use rl_voice::connection::VoiceInfo;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

pub struct Options {
    /// `soundcloud`, `bandcamp`, `twitch` or `youtube`.
    source: String,
    url: String,
    discord: String,
    /// Where the middle seek goes (ms).
    seek_ms: u64,
    /// Transition mode: a YouTube video id played when the first track ends by itself, as a bot
    /// does on `TrackEndEvent`; the gap is measured by fake-discord (`fake-audio-gap`).
    next: Option<String>,
    /// How long the "bot" takes to answer `TrackEnd` with the next track.
    bot_delay_ms: u64,
    /// Resolve the next track's audio url in advance (what the server does for playlists).
    prefetch: bool,
    /// The player's volume from the start (100: unchanged); it is moved by 15 after 3 s and
    /// back after the checks, so volume changes happen while playing.
    volume: u16,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            source: String::new(),
            url: String::new(),
            discord: "ws://127.0.0.1:2350".into(),
            seek_ms: 60_000,
            next: None,
            bot_delay_ms: 0,
            prefetch: false,
            volume: 100,
        };
        let mut it = args.iter();
        while let Some(k) = it.next() {
            let mut value = || it.next().with_context(|| format!("{k} needs a value"));
            match k.as_str() {
                "--soundcloud" | "--bandcamp" | "--twitch" | "--youtube" | "--http" => {
                    a.source = k.trim_start_matches("--").to_owned();
                    a.url = value()?.clone();
                }
                "--discord" => a.discord = value()?.clone(),
                "--seek" => a.seek_ms = value()?.parse()?,
                "--next" => a.next = Some(value()?.clone()),
                "--bot-delay" => a.bot_delay_ms = value()?.parse()?,
                "--prefetch" => a.prefetch = true,
                "--volume" => a.volume = value()?.parse()?,
                other => bail!("unknown option: {other}"),
            }
        }
        if a.source.is_empty() {
            bail!(
                "one of --soundcloud / --bandcamp / --twitch / --youtube / --http <url> is needed"
            );
        }
        Ok(a)
    }
}

/// Waits for an event matching `want` (other events are kept in `seen`), up to `limit`.
async fn wait_for(
    rx: &mut UnboundedReceiver<PlayerEvent>,
    limit: Duration,
    seen: &mut Vec<String>,
    want: impl Fn(&PlayerEvent) -> bool,
) -> Option<PlayerEvent> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(e)) if want(&e) => return Some(e),
            Ok(Some(e)) => seen.push(format!("{e:?}")),
            _ => return None,
        }
    }
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    let http = rl_youtube::http::Http::new().map_err(anyhow::Error::msg)?;
    let transport = || Arc::new(http.clone());
    let mut shared = Shared::new(rl_youtube::youtube::YouTube::new(http.clone(), None), 15)
        .with_voice_allow_private(true);
    // Duration from the source (the bot has it from loadtracks); 0 for live.
    let (source, duration_ms, live) = match a.source.as_str() {
        "soundcloud" => {
            let sc = Arc::new(rl_sources::SoundCloud::new(transport(), None));
            let rl_sources::soundcloud::Loaded::Track(t) =
                sc.load(&a.url).await.map_err(|e| anyhow::anyhow!("{e}"))?
            else {
                bail!("not a SoundCloud track");
            };
            shared = shared.with_soundcloud(Some(sc));
            (TrackSource::SoundCloud { url: t.url }, t.duration_ms, false)
        }
        "bandcamp" => {
            let bc = Arc::new(rl_sources::Bandcamp::new(transport()));
            let rl_sources::bandcamp::Loaded::Track(t) =
                bc.load(&a.url).await.map_err(|e| anyhow::anyhow!("{e}"))?
            else {
                bail!("not a Bandcamp track");
            };
            shared = shared.with_bandcamp(Some(bc));
            (TrackSource::Bandcamp { url: t.url }, t.duration_ms, false)
        }
        "twitch" => {
            let tw = Arc::new(rl_sources::Twitch::new(transport()));
            let s = tw.load(&a.url).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            shared = shared.with_twitch(Some(tw));
            (TrackSource::Twitch { url: s.url }, 0, true)
        }
        "http" => {
            let d = rl_youtube::download::Downloader::new(rl_youtube::download::Config {
                public_only: true,
                ..Default::default()
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let pr = rl_youtube::direct::probe(&d, &a.url)
                .await
                .map_err(anyhow::Error::msg)?;
            println!(
                "probe: container {:?}, live {}, title {:?}, duration {:?} ms",
                pr.container, pr.live, pr.title, pr.duration_ms
            );
            shared = shared.with_http(Some(d));
            (
                TrackSource::Http { url: pr.url },
                pr.duration_ms.unwrap_or(0),
                pr.live,
            )
        }
        "youtube" => {
            let id = a
                .url
                .rsplit(['=', '/'])
                .next()
                .unwrap_or_default()
                .to_owned();
            let v = shared
                .youtube
                .video(&id)
                .await
                .map_err(anyhow::Error::msg)?;
            (TrackSource::YouTube { id }, v.duration_ms, v.live)
        }
        _ => unreachable!(),
    };
    let youtube = shared.youtube.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let guild = 7_000_001;
    let p = Player::new(guild, 1, shared, tx);
    p.voice_info_with_channel(
        VoiceInfo {
            guild_id: guild.to_string(),
            user_id: "1".into(),
            session_id: "check".into(),
            token: "test".into(),
            endpoint: a.discord.clone(),
        },
        Some(guild + 7),
    );
    let mut seen = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let t = Instant::now();
    if a.volume != 100 {
        p.volume(a.volume);
    }
    p.play(source, 0);
    let started = wait_for(&mut rx, Duration::from_secs(20), &mut seen, |e| {
        matches!(e, PlayerEvent::TrackStarted | PlayerEvent::TrackEnded(_))
    })
    .await;
    let first_audio_ms = t.elapsed().as_millis() as u64;
    if !matches!(started, Some(PlayerEvent::TrackStarted)) {
        bail!("track did not start: {started:?}, events {seen:?}");
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    if a.volume != 100 {
        p.volume(a.volume.saturating_sub(15));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let at_5s = p.state().position_ms;
    if !(3_500..=7_000).contains(&at_5s) {
        failures.push(format!("after 5 s the position is {at_5s} ms"));
    }
    // How the playing track's frames went out so far.
    let frames = |p: &Player, report: &mut serde_json::Value| {
        if let Some(m) = p.metrics() {
            report["reencoded_frames"] = json!(m.reencoded);
            report["packet_volume_frames"] = json!(m.packet_frames);
        }
    };
    let mut report = json!({
        "type": "play-check", "source": a.source, "live": live, "duration_ms": duration_ms,
        "first_audio_ms": first_audio_ms, "position_after_5s_ms": at_5s,
    });
    if live {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let at_25 = p.state().position_ms;
        frames(&p, &mut report);
        report["position_after_25s_ms"] = json!(at_25);
        if !(22_000..=28_000).contains(&at_25) {
            failures.push(format!("live: after 25 s the position is {at_25} ms"));
        }
    } else {
        let target = a.seek_ms.min(duration_ms.saturating_sub(30_000));
        p.seek(target);
        tokio::time::sleep(Duration::from_secs(4)).await;
        let after_seek = p.state().position_ms;
        report["seek_to_ms"] = json!(target);
        report["position_4s_after_seek_ms"] = json!(after_seek);
        // The seek reopens the source: up to ~1 s to get going again, then real time.
        if !(target + 2_000..=target + 5_000).contains(&after_seek) {
            failures.push(format!(
                "seek to {target}: position {after_seek} ms after 4 s"
            ));
        }
        frames(&p, &mut report);
        // Near the end: the track must end by itself.
        let near_end = duration_ms.saturating_sub(8_000);
        p.seek(near_end);
        if let Some(next) = a.next.as_deref().filter(|_| a.prefetch) {
            youtube.prefetch_audio_url(next);
        }
        let t_end = Instant::now();
        let ended = wait_for(&mut rx, Duration::from_secs(25), &mut seen, |e| {
            matches!(e, PlayerEvent::TrackEnded(_))
        })
        .await;
        report["seek_to_end_ms"] = json!(near_end);
        report["ended_after_ms"] = json!(t_end.elapsed().as_millis() as u64);
        report["end_reason"] = json!(format!("{ended:?}"));
        if !matches!(ended, Some(PlayerEvent::TrackEnded(EndReason::Finished))) {
            failures.push(format!("near the end: {ended:?}"));
        } else if !(5_000..=12_000).contains(&(t_end.elapsed().as_millis() as u64)) {
            failures.push(format!(
                "ended {} ms after seeking 8 s before the end",
                t_end.elapsed().as_millis()
            ));
        }
    }
    // Transition: the "bot" answers the natural end with the next track.
    if let Some(next) = a.next.clone() {
        // Only after a clean natural end (the checks above passed).
        if failures.is_empty() && !live {
            tokio::time::sleep(Duration::from_millis(a.bot_delay_ms)).await;
            let t = Instant::now();
            p.play(TrackSource::YouTube { id: next }, 0);
            let started = wait_for(&mut rx, Duration::from_secs(20), &mut seen, |e| {
                matches!(e, PlayerEvent::TrackStarted | PlayerEvent::TrackEnded(_))
            })
            .await;
            report["next_prefetched"] = json!(a.prefetch);
            report["bot_delay_ms"] = json!(a.bot_delay_ms);
            report["next_started_after_ms"] = json!(t.elapsed().as_millis() as u64);
            if !matches!(started, Some(PlayerEvent::TrackStarted)) {
                failures.push(format!("next track: {started:?}"));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    if let Some(f) = p.frame_stats() {
        report["nulled_frames_last_minute"] = json!(f.nulled);
    }
    let errors: Vec<&String> = seen
        .iter()
        .filter(|e| e.contains("Exception") || e.contains("Stuck"))
        .collect();
    if !errors.is_empty() {
        failures.push(format!("events: {errors:?}"));
    }
    report["failures"] = json!(failures);
    println!("{report}");
    p.close();
    if !failures.is_empty() {
        bail!("{} check(s) failed", failures.len());
    }
    Ok(())
}
