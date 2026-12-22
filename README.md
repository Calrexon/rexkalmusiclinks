# RezaletLink (Spotify without Premium)

> **Original project: https://rezaletlink.com** (`https://github.com/rezaletdev/rezaletlink`),
> licensed under AGPL-3.0-only.
> This fork **only changes Spotify** so `spsearch:` and Spotify links work without a Premium
> account: `spotify_web = true` uses public embed pages plus the anonymous Spotify web-player
> token. Everything else follows upstream RezaletLink.

A single-binary audio server, **Lavalink v4 compatible**. Your bot keeps its Lavalink client
library and node settings; only the server behind the host and port changes.

## Easiest start: `node index.js`

Requires Node.js (no `npm install`, no `chmod`, no build):

1. Copy these two files into an empty folder: [`index.js`](index.js) and
   [`rezaletlink.toml`](rezaletlink.toml).
2. Run:

   ```bash
   node index.js
   ```

`index.js` downloads the SHA-256-verified binary for this OS/arch from GitHub Releases
(via `SHA256SUMS`) into `./bin`, creates `rezaletlink.toml` if missing, then runs it.
**The output is RezaletLink's own log, directly.** Updates are checked every 10 minutes and
installed automatically; set `REZALETLINK_AUTO_UPDATE=false` to disable them.

Set `listen` and `password` in `rezaletlink.toml` to the same values your bot uses for its
Lavalink node (`spotify_web = true` is already on in this file, so Spotify shows up in the
bot's play/search options out of the box).

Optional environment variables: `REZALETLINK_REPO` (default `Calrexon/rexkalmusiclinks`),
`REZALETLINK_UPDATE_MINUTES`, `GITHUB_TOKEN` (private repos), `PORT`/`HOST` (used when
generating `rezaletlink.toml`).

## Build from source

Requires a stable Rust toolchain and CMake (for the bundled Opus library):

```bash
cargo build --profile dist -p rezaletlink
# result: target/dist/rezaletlink(.exe)
```

Then run `./target/dist/rezaletlink rezaletlink.toml`. Full documentation:
**https://rezaletlink.com/docs/**.

Docker (from the release): `docker pull ghcr.io/rezaletdev/rezaletlink:1`, config at
`/config/rezaletlink.toml` with `listen = "0.0.0.0:2334"`.

## License & attribution

Based on [RezaletLink](https://rezaletlink.com) by RezaletDev, licensed
[AGPL-3.0-only](LICENSE). See also [NOTICE](NOTICE). This project is not affiliated with
Lavalink, Discord, YouTube, or Spotify.
