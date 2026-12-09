<p align="center">
  <img src=".github/readme-banner.png" alt="RezaletLink: the Lavalink v4 compatible audio server, written in Rust" width="100%">
</p>

<p align="center">
  <a href="https://github.com/rezaletdev/rezaletlink/releases/latest"><img src="https://img.shields.io/github/v/release/rezaletdev/rezaletlink?label=release" alt="Latest release"></a>
  <a href="https://github.com/rezaletdev/rezaletlink/actions/workflows/ci.yml"><img src="https://github.com/rezaletdev/rezaletlink/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="https://github.com/RezaletDev/rezaletlink/pkgs/container/rezaletlink"><img src="https://img.shields.io/badge/docker-ghcr.io-2496ED" alt="Docker image"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue" alt="License: AGPL-3.0"></a>
</p>

# RezaletLink

A single-binary, **Lavalink v4 compatible** audio server for Discord bots, written in Rust.
Your bot keeps its Lavalink client library and its node settings; only the server behind the
host and port changes.

- **Drop-in:** the Lavalink v4 REST and WebSocket API, sessions, resuming, players and filters.
  Track codes a bot stored while it used Lavalink still decode and play.
- **Restarts without silence:** with `state_file`, players come back after a restart and play
  on from where they were, when the bot resumes its session.
- **Light:** about 25 MB idle, about 1/50 of Lavalink's CPU and 1/5 of its memory at 1000 players at volume 100 (re-encoded audio: about half its CPU; see the benchmarks)
  ([benchmarks](https://rezaletlink.com/docs/benchmarks/)).
- **One file:** no Java. YouTube (with a built-in signature solver) and Spotify are built in;
  Deezer, Apple Music, SoundCloud, Bandcamp, live Twitch channels, HTTP audio and local files
  can be switched on.
- **Source plugins:** add your own search prefixes as sandboxed WebAssembly plugins, in the
  `rezaletlink-plugins-*` build ([source plugins](https://rezaletlink.com/docs/plugins/)).
- **DAVE:** Discord's end-to-end encryption for voice, implemented from the protocol spec.
- **Tested with real clients:** lavalink-client, Shoukaku and Lavalink.py run against it on every
  change ([compatibility tests](https://rezaletlink.com/docs/clients/#compatibility-tests)).
- **Observable:** `GET /health` for load balancers and `GET /metrics` for Prometheus
  ([monitoring](https://rezaletlink.com/docs/api/#monitoring)).

Documentation: **https://rezaletlink.com/docs/**

## Quick start

1. Download the archive for your system from
   [rezaletlink.com/download](https://rezaletlink.com/download/) and unpack it.
2. Copy `rezaletlink.example.toml` to `rezaletlink.toml` and set the address and the password
   your bot already uses:

   ```toml
   listen = "127.0.0.1:2333"
   password = "youshallnotpass"
   ```

3. Run it:

   ```bash
   ./rezaletlink rezaletlink.toml
   ```

Stop Lavalink, start RezaletLink on the same port with the same password, and your bot
reconnects by itself. Check the [known differences](https://rezaletlink.com/docs/api/#known-differences-from-lavalink)
first: RezaletLink plays YouTube and Spotify, plus Deezer, Apple Music, SoundCloud, Bandcamp,
live Twitch channels and HTTP audio (files and internet radio) when switched on (`deezer`,
`applemusic`, `soundcloud`, `bandcamp`, `twitch`, `http = true`) and local files with
`local_dir`, and applies all ten Lavalink filters. Spotify search (`spsearch:`) needs
`spotify_client_id`/`spotify_client_secret` or a `spotify_token_url`; `spotify_web = true` opens
Spotify links without any account, from Spotify's public embed pages (playlists: the first 50
tracks), with search still needing a token.

Downloads: Windows x64, Linux x64 and Linux ARM64 (glibc 2.35 or newer: Ubuntu 22.04, Debian 12),
each with and without source plugins, plus the source code.
`rezaletlink --version` prints the version, and the server logs a warning when a newer release is
out (`update_check = false` turns that off).

Docker (Linux x64 and ARM64): `docker pull ghcr.io/rezaletdev/rezaletlink:1`. The config goes in `/config/rezaletlink.toml` and must set `listen = "0.0.0.0:2334"`; see [Run as a service](https://rezaletlink.com/docs/deploy/#docker).

## Hosted servers

Don't want to run a server? Members of the RezaletBot Discord server can use ours: sign in with
Discord at https://rezaletlink.com/hosted/, create a key, and use it as the Lavalink password with
host `rezaletlink.com`, port `443`, secure `true`. Every source, lyrics and SponsorBlock are switched
on there. Their uptime and load are on the
[status page](https://rezaletlink.com/status/).

## Build from source

A stable Rust toolchain and CMake (for the bundled Opus library):

```bash
cargo build --profile dist -p rezaletlink
# result: target/dist/rezaletlink(.exe)
```

Or build the container image from source with the [Dockerfile](Dockerfile) (`docker build -t rezaletlink .`). The published image is built by `Dockerfile.release` from the release binaries.

## Repository

| Path | What |
|---|---|
| `crates/rezaletlink` | The executable: configuration, startup |
| `crates/rl-api` | The Lavalink v4 REST and WebSocket API, sessions, players |
| `crates/rl-player`, `crates/rl-sender` | Playback engine and the shared voice sender |
| `crates/rl-voice` | Discord voice gateway, UDP, RTP and transport encryption |
| `crates/rl-dave` | DAVE (MLS) end-to-end encryption for Discord voice |
| `crates/rl-media` | Opus, WebM, Ogg, MP4, fMP4, MPEG-TS, AAC/HE-AAC and MP3 decoding |
| `crates/rl-sources`, `crates/rl-youtube`, `crates/rl-signature` | YouTube, Spotify, SoundCloud, Bandcamp and Twitch sources, HLS, the signature solver |
| `crates/rl-tools` | Developer tools: traffic recorder, voice test client, load test, compatibility harness |
| `compat/` | Compatibility tests with lavalink-client, Shoukaku and Lavalink.py |
| `fuzz/` | Fuzz targets for the parsers |
| `tools/load/` | The load test behind the benchmarks |

`check.ps1` / `check.sh` run formatting, Clippy and the tests.

## License

RezaletLink is free software under the [GNU Affero General Public License v3.0](LICENSE)
(AGPL-3.0-only). Selling it, building it into a commercial product or service, or using it
without the AGPL-3.0 obligations needs a separate commercial license: see [NOTICE](NOTICE).

RezaletLink is an independent project and is not affiliated with or endorsed by the Lavalink
project, Discord, YouTube or Spotify. "Lavalink" is used only to describe API compatibility.
