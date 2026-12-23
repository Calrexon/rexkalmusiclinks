//! `rl-tools`: small test programs used during development.
//!
//! Subcommands:
//! - `traffic` — a proxy between the bot and Lavalink that records all REST and WebSocket
//!   traffic as JSONL (M0: to see which endpoints/fields the bot really uses).
//! - `connect` — joins a voice channel with the test bot and runs the audio engine (`rl-player`) (M1–M7).

mod compare;
mod compat;
mod connect;
mod fake_discord;
mod latency;
mod load;
mod load_lavalink;
mod mem;
mod play_check;
mod record;
mod script;
mod serve;
mod timer;
mod traffic;
mod yt;

use tracing_subscriber::EnvFilter;

const HELP: &str = "\
Usage:
  rl-tools traffic [--listen 127.0.0.1:2336] [--target 127.0.0.1:2335] [--output records/traffic.jsonl]

  traffic  Point the bot at the --listen address; requests are forwarded to the Lavalink at
           --target, every REST request/response and every WebSocket frame is written to the
           --output file. The Authorization header is recorded as '***'.

  rl-tools connect --guild ID --channel ID [--env .env] [--dave 1] [--duration 600]
                   [--output records/voice.jsonl] [--depth 15]
                   [--yt \"search|url\" [--yt-clients VISIONOS,ANDROID] [--cipher-env C:/yt-cipher/.env]
                    [--signature-solver local|yt-cipher] | --url http://127.0.0.1:2340/x.webm | --play file.opus] [--loop]
                   [--commands \"5:pause,8:resume,12:seek=60,20:volume=30,30:reconnect,40:stop\"]

  connect  Joins the voice channel with DISCORD_TOKEN from .env, hands the voice info to the
           audio engine (rl-player) and plays the track; writes engine events, state and the
           per-minute send metrics (M4) to the log and to the --output file.
           --dave 0: no DAVE support (4017 expected; exits 5 s after a remote close).
           --commands times are seconds since the first audio; seek in seconds, volume 0–1000
           (100 = unchanged), reconnect: rebuild the connection with the same voice info (the
           track must continue from the same position).
           filter=8d|bassboost|nightcore|vaporwave|slowedreverb|volume|clear: body of the bot's filter button (M9).
           --loop: with --play the file is repeated in memory, with a network source the track
           restarts when it ends.

  rl-tools timer [--duration 120] [--spin-us 1500] [--fake-stall-ms 150]

  timer    Measures the 20 ms timing of the sender thread over local UDP (M4).

  rl-tools serve --file x.webm [--listen 127.0.0.1:2340] [--cut-kb 512]

  rl-tools yt [--video ID] [--clients ANDROID,WEB,...] [--cipher-env C:/yt-cipher/.env]
              [--signature-solver local|yt-cipher] [--player-script-cache folder] [--compare N]

  yt       Requests the video with every InnerTube client; is itag 251 there, is the URL plain
           or ciphered, what does googlevideo say to a closed range (M6 probe).
           --signature-solver: signature solver (default: yt-cipher if --cipher-env is given).
           --compare N: local solver vs yt-cipher on the live player: sts, N random n/sig and
           the video's real format URLs (needs --cipher-env; exit code 1 on any difference).

  serve    Serves a file over HTTP with range support (M5); with --cut-kb every connection is
           cut after N KB (resume test).

  rl-tools fake-discord [--listen 127.0.0.1:2350] [--udp 127.0.0.1:2351] [--tls cert.pem key.pem] [--dave]
                [--index file.webm]
  rl-tools latency [--url http://127.0.0.1:2340/x.webm] [--players 20] [--rounds 3] [--depth 15]
                [--gap 2500] [--nightcore | --early | --hold 20]

  latency  How long commands (seek, pause, resume, volume, filter, skip, stop) take to be heard:
           with fake-discord --index (same file), tools/load/latency.py matches cmd and probe lines.
           --nightcore: volume 0 and back with nightcore on. --early: volume 0.5 s after play,
           pause 0.2 s after a skip. --hold S: play, pause and resume all, S seconds each
           (sample the process's CPU from outside).

  fake-discord  Fake Discord voice server for load tests (ws://; --dave: DAVE with one listener;
           --index: where in that file the listener is). Every second it
           prints stream / packet / loss / interval percentiles as a JSON line.

  rl-tools compat [--listen 127.0.0.1:2333] [--password youshallnotpass] [--discord 127.0.0.1:2350]
                  [--udp 127.0.0.1:2351] [--stats 127.0.0.1:2352] [--opus file.opus]
                  [--state-file state.json]

  compat   The real server and audio engine with a fixed catalog (ytsearch:compat), tracks
           played from memory and the fake Discord voice server, for the client library
           tests in compat/. GET http://<stats>/ gives the packets the fake server received.

  rl-tools load [--url http://127.0.0.1:2340/] [--mp4] [--soundcloud <track URL>] [--bandcamp <track URL>]
                [--twitch <channel URL>]
                [--discord ws://127.0.0.1:2350]
                [--stages 10,50,100] [--warmup 10] [--duration 60] [--volume 100] [--filter bassboost]
                [--rate 50] [--depth 15] [--replay 0] [--release 0] [--cycles 1]

  load     N players (each a separate guild) on the real audio engine connect to fake-discord
           and play serve's file (or a SoundCloud / Bandcamp track, a live Twitch channel); CPU, memory, frame and interval
           metrics for every stage.

  rl-tools play-check (--soundcloud | --bandcamp | --twitch | --youtube) <url> [--seek 60000]
                [--discord ws://127.0.0.1:2350] [--next <video id> [--bot-delay <ms>] [--prefetch]]

  play-check  One track on the real audio engine to fake-discord: it starts, a seek lands and
           playing continues, a seek near the end ends it by itself (live: steady playing).
           One JSON line; exit code 1 if a check fails. --next: when the track ends, play a
           YouTube video after --bot-delay ms (as a bot does on TrackEnd; --prefetch resolves it
           in advance like the server does for playlists); fake-discord prints the gap
           (fake-audio-gap).

  rl-tools load-lavalink --pid <java PID> [--lavalink 127.0.0.1:2400] [--password load-test]
                [--discord 127.0.0.1:2352] [--url http://127.0.0.1:2340/x.webm]
                [--stages 10,50,100] [--warmup 10] [--duration 60] [--volume 100] [--rate 50] [--replay 0] [--encoded]

  load-lavalink  The same test against a (local, test) Lavalink; fake-discord must serve
           wss:// with --tls. CPU/memory of the Lavalink process is measured via --pid.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    // Load tests open many sockets (see rl_api::system::raise_open_file_limit).
    let _ = rl_api::system::raise_open_file_limit();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("traffic") => traffic::run(traffic::Options::parse(&args[1..])?).await,
        Some("connect") => connect::run(connect::Options::parse(&args[1..])?).await,
        Some("yt") => yt::run(yt::Options::parse(&args[1..])?).await,
        Some("serve") => serve::run(serve::Options::parse(&args[1..])?).await,
        Some("fake-discord") => fake_discord::run(fake_discord::Options::parse(&args[1..])?).await,
        Some("compat") => compat::run(compat::Options::parse(&args[1..])?).await,
        Some("load") => load::run(load::Options::parse(&args[1..])?).await,
        Some("load-lavalink") => {
            load_lavalink::run(load_lavalink::Options::parse(&args[1..])?).await
        }
        Some("latency") => latency::run(latency::Options::parse(&args[1..])?).await,
        Some("play-check") => play_check::run(play_check::Options::parse(&args[1..])?).await,
        Some("timer") => timer::run(timer::Options::parse(&args[1..])?),
        _ => {
            eprintln!("{HELP}");
            std::process::exit(2);
        }
    }
}
