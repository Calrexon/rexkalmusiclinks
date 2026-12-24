# RezaletLink (Spotify without Premium)

> **Original project: https://rezaletlink.com**
> licensed under AGPL-3.0-only.
> This fork changes Spotify so `spsearch:` and Spotify links work without a Premium
> account: `spotify_web = true` uses public embed pages plus the anonymous Spotify web-player
> token. It also adds an optional built-in admin dashboard (see below). Everything else follows
> upstream RezaletLink.

A single-binary audio server, **Lavalink v4 compatible**. Your bot keeps its Lavalink client
library and node settings; only the server behind the host and port changes.

## Easiest start: `node/bun index.js`

Requires Node.js or Bun (no `npm install`, no `chmod`, no build):

1. Copy these two files into an empty folder: [`index.js`](index.js) and
   [`rezaletlink.toml`](rezaletlink.toml).
2. Run:

   ```bash
   node/bun index.js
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

## YouTube sign-in (optional)

Age-restricted videos and YouTube's "confirm you're not a bot" check need a signed-in account.
RezaletLink still tries the anonymous clients first and uses the sign-in only as a fallback.

```bash
# Device-code login with a burner Google account; saves the refresh token in the config:
rezaletlink get-oauth-token tv --write-config --config rezaletlink.toml
rezaletlink get-oauth-token android-vr --write-config --config rezaletlink.toml
```

Other options: `youtube_tv_refresh_tokens` / `youtube_android_vr_refresh_tokens` (comma-separated
refresh tokens), `youtube_cookies` (raw Cookie header) or `youtube_cookie_file` (Netscape
`cookies.txt`, only youtube.com/google.com cookies are sent). Refresh tokens and cookies count as
secrets: keep the config private. They are never logged and never shown in errors.

## Admin dashboard (optional)

RezaletLink has a built-in web dashboard. Its design is adapted from **WhimsLink**; the data
and login are connected to the RezaletLink process. It needs no extra service, files, or
ports: it is served by the same binary on the same `listen` address. All values come from
the running process memory.

### Enable it

Add a **separate** password to `rezaletlink.toml`:

```toml
dashboard_password = "a-long-private-password"
```

`dashboard_password` must differ from the node `password`. If both are the same, RezaletLink
refuses to start and shows an error. If `dashboard_password` is empty or missing, the
dashboard is off and `/dashboard` returns 404.

Then open `http://127.0.0.1:2333/dashboard` (replace the address with your `listen` value).
While the dashboard is enabled, `/` also opens it. The login page asks for `dashboard_password`.

### What it shows

- **Live charts** over the last 60 seconds: process CPU load, memory (RSS and committed),
  active players, and audio frames sent / nulled / deficit.
- **Summary cards**: uptime, version, players and playing players, sessions, CPU, memory, cache
  entries, and tracks started.
- **YouTube and counters**: resolved routes (direct / pool / proxy), failures, holds, renewals,
  queue timeouts, loads by client, source loads and recoveries, load cache hits, stuck tracks,
  track exceptions, WS queues, voice close reasons, and DAVE state.
- **Active players**: session, guild, user, client, track, author, source, state, position,
  volume, ping, filters, frames, and resuming state.
- **Recent tracks**: the latest started tracks.
- **Live logs** from memory: the newest 1500 lines from the running process, with level filter
  (TRACE / DEBUG / INFO / WARN / ERROR), text search, player-only filter, pause, clear view,
  and auto-scroll. Player events (started, ended, exception, stuck, voice connected / closed)
  are logged as `player: ...` lines.
- **Controls**: refresh interval (500 ms to 5 s), pause / resume, manual refresh, dark / light
  theme, and logout.

### Dashboard API

The page uses these endpoints; you can also call them with curl:

| Endpoint | Purpose |
| --- | --- |
| `GET /dashboard` or `GET /` | Dashboard HTML page (no password needed to load the page). |
| `GET /dashboard/api/stats` | Live snapshot: CPU, memory, players, counters, recent tracks, sessions. |
| `GET /dashboard/api/logs?after=<seq>&limit=<n>` | Log lines after sequence `seq` (default: newest 300, max 1000). |

Both API endpoints need the header `Authorization: <dashboard_password>`. Without it, or with
the node `password`, they return 401.

### Security

- The dashboard password is checked separately from the node password, with a constant-time
  comparison. The node `password` cannot open the dashboard API, and `dashboard_password`
  cannot call the Lavalink API.
- Passwords and voice tokens are never written to the logs or to dashboard JSON. The player
  view strips the voice token.
- Responses use `Cache-Control: no-store`, a strict Content-Security-Policy, `X-Content-Type-Options:
  nosniff`, `X-Frame-Options: DENY`, and `Referrer-Policy: no-referrer`.
- The password is sent in the `Authorization` header. If you expose the dashboard beyond
  localhost, use HTTPS behind a reverse proxy, and use a long random password.
- No CORS headers are opened: the dashboard API is same-origin only. There is no built-in
  login rate limit, so keep the port private or put a rate-limiting proxy in front.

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
