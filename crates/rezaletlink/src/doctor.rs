//! `rezaletlink check` and `rezaletlink doctor`: what is wrong before a bot finds out.
//!
//! `check` reads the config file only (no network): errors, renamed and unknown keys. `doctor`
//! also tries what the server needs at run time: the listen port, a YouTube audio url (with the
//! configured signature solver), each switched-on source, the hosted key service, outbound UDP
//! (Discord voice is UDP), the clock (TLS and DAVE need it close) and the version. Every line is
//! `[ ok ]`, `[warn]` or `[FAIL]` with what to do; the exit code is 1 if anything failed.
//!
//! Nothing secret is printed: not the password, not the Spotify secret, not tokens or urls with
//! keys in them.

use std::net::UdpSocket;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::{Settings, read_settings, unknown_keys};

/// A known, long-lived public video for the YouTube check.
const PROBE_VIDEO: &str = "dQw4w9WgXcQ";
/// Longest wait for one network check.
const WAIT: Duration = Duration::from_secs(20);
/// More clock difference than this breaks TLS certificates' validity windows and DAVE's.
const CLOCK_WARN_S: f64 = 30.0;

#[derive(Default)]
struct Report {
    failed: usize,
    warned: usize,
}

impl Report {
    fn ok(&mut self, what: &str, text: impl AsRef<str>) {
        println!("  [ ok ] {what:<10} {}", text.as_ref());
    }
    fn warn(&mut self, what: &str, text: impl AsRef<str>) {
        self.warned += 1;
        println!("  [warn] {what:<10} {}", text.as_ref());
    }
    fn fail(&mut self, what: &str, text: impl AsRef<str>) {
        self.failed += 1;
        println!("  [FAIL] {what:<10} {}", text.as_ref());
    }
    fn end(&self) -> bool {
        println!();
        match (self.failed, self.warned) {
            (0, 0) => println!("Everything looks right."),
            (0, w) => println!("No problems, {w} warning{}.", plural(w)),
            (f, w) => println!(
                "{f} problem{}, {w} warning{}. See https://rezaletlink.com/docs/troubleshooting/",
                plural(f),
                plural(w)
            ),
        }
        self.failed == 0
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// The config part shared by `check` and `doctor`; `None` if the file cannot be used.
fn config(path: &Path, r: &mut Report) -> Option<Settings> {
    let a = match read_settings(path) {
        Ok(a) => a,
        Err(e) => {
            r.fail("config", format!("{e:#}"));
            return None;
        }
    };
    r.ok("config", format!("{} is valid", path.display()));
    for (key, near) in unknown_keys(path) {
        match near {
            Some(k) => r.warn(
                "config",
                format!("unknown key \"{key}\": did you mean \"{k}\"?"),
            ),
            None => r.warn("config", format!("unknown key \"{key}\" is ignored")),
        }
    }
    let on: Vec<&str> = [
        (
            "spotify",
            a.spotify.is_some() || a.spotify_token_url.is_some() || a.spotify_web,
        ),
        ("soundcloud", a.soundcloud),
        ("bandcamp", a.bandcamp),
        ("twitch", a.twitch),
        ("deezer", a.deezer),
        ("applemusic", a.applemusic),
        ("lyrics", a.lyrics),
        ("sponsorblock", a.sponsorblock),
        ("http", a.http),
    ]
    .into_iter()
    .filter_map(|(n, on)| on.then_some(n))
    .collect();
    r.ok(
        "sources",
        format!(
            "youtube{}{}",
            if on.is_empty() { "" } else { ", " },
            on.join(", ")
        ),
    );
    if a.http && a.http_allow_private {
        r.warn(
            "http",
            "http_allow_private is on: links may reach this machine's own network; keep it off if others use this server",
        );
    }
    if let Some(dir) = &a.plugins_dir {
        if !crate::plugins::BUILT_IN {
            r.warn(
                "plugins",
                "plugins_dir is set, but this build has no plugin support (use the release with \"plugins\" in its name); ignored",
            );
        } else if !dir.is_dir() {
            r.fail(
                "plugins",
                format!("plugins_dir {} is not a folder", dir.display()),
            );
        } else if !a.http {
            r.warn(
                "plugins",
                "http is off: plugin tracks with an audio url will not play (YouTube ones will)",
            );
        }
    }
    if let Some(p) = &a.proxy {
        r.ok("outbound", format!("source requests through {p}"));
    }
    if let Some(p) = &a.youtube_proxy {
        r.ok(
            "outbound",
            format!("YouTube audio through {p} when YouTube refuses the direct address"),
        );
    }
    if let Some((block, strategy)) = &a.ip_block {
        r.ok(
            "outbound",
            format!("source requests from {block} ({})", strategy.name()),
        );
    }
    let mut yt_auth = Vec::new();
    if !a.youtube_tv_refresh_tokens.is_empty() {
        yt_auth.push(format!(
            "TV OAuth ({} token(s))",
            a.youtube_tv_refresh_tokens.len()
        ));
    }
    if !a.youtube_android_vr_refresh_tokens.is_empty() {
        yt_auth.push(format!(
            "AndroidVR OAuth ({} token(s))",
            a.youtube_android_vr_refresh_tokens.len()
        ));
    }
    if a.youtube_cookies.is_some() || a.youtube_cookie_file.is_some() {
        yt_auth.push("cookies".into());
    }
    if !yt_auth.is_empty() {
        r.ok("youtube", format!("sign-in: {}", yt_auth.join(", ")));
    }
    if a.hosted.is_none() && a.password.len() < 8 {
        r.warn(
            "password",
            "the password is short; anyone who guesses it can use the server",
        );
    }
    if let Some(dp) = &a.dashboard_password {
        r.ok(
            "dashboard",
            format!("http://{}/dashboard (separate password)", a.listen),
        );
        if dp.len() < 8 {
            r.warn(
                "dashboard",
                "dashboard_password is short; use a longer password to keep the dashboard private",
            );
        }
    }
    Some(a)
}

/// `rezaletlink check`: the config file only.
pub fn check(path: &Path) -> bool {
    println!(
        "RezaletLink {} check: {}",
        env!("CARGO_PKG_VERSION"),
        path.display()
    );
    let mut r = Report::default();
    config(path, &mut r);
    r.end()
}

/// Whether a TCP connection to the proxy opens.
async fn proxy_answers(r: &mut Report, what: &str, p: &rl_youtube::outbound::Proxy) {
    let connect = tokio::net::TcpStream::connect((p.host.as_str(), p.port));
    match tokio::time::timeout(Duration::from_secs(10), connect).await {
        Ok(Ok(_)) => r.ok(what, format!("{p} answers")),
        Ok(Err(e)) => r.fail(what, format!("cannot reach {p}: {e}")),
        Err(_) => r.fail(what, format!("cannot reach {p}: timed out")),
    }
}

/// The proxy answers / the server may send from the block's addresses.
async fn outbound(r: &mut Report) {
    if let Some(p) = rl_youtube::outbound::proxy() {
        proxy_answers(r, "proxy", p).await;
    }
    if let Some(p) = rl_youtube::outbound::youtube_proxy() {
        proxy_answers(r, "youtube_proxy", p).await;
    }
    if let Some(planner) = rl_youtube::outbound::planner() {
        let ip = planner.pick();
        let socket = if ip.is_ipv6() {
            tokio::net::TcpSocket::new_v6()
        } else {
            tokio::net::TcpSocket::new_v4()
        };
        match socket.and_then(|s| s.bind(std::net::SocketAddr::new(ip, 0))) {
            Ok(()) => r.ok("ip_block", format!("can send from {ip}")),
            Err(e) => r.fail(
                "ip_block",
                format!(
                    "cannot send from {ip} ({e}); the block must be routed to this server (Linux: ip -6 route add local {} dev lo, sysctl net.ipv6.ip_nonlocal_bind=1)",
                    planner.block()
                ),
            ),
        }
    }
}

/// `rezaletlink doctor`: the config, then what the server needs from this machine and network.
pub async fn doctor(path: &Path) -> bool {
    println!(
        "RezaletLink {} doctor: {}",
        env!("CARGO_PKG_VERSION"),
        path.display()
    );
    let mut r = Report::default();
    let Some(a) = config(path, &mut r) else {
        return r.end();
    };
    rl_voice::init_tls();
    if let Err(e) = crate::config::install_outbound(&a) {
        r.fail("outbound", format!("{e:#}"));
        return r.end();
    }
    outbound(&mut r).await;
    let http = match rl_youtube::http::Http::new() {
        Ok(h) => h,
        Err(e) => {
            r.fail("network", format!("cannot set up HTTPS: {e}"));
            return r.end();
        }
    };

    // The port.
    match tokio::net::TcpListener::bind(a.listen).await {
        Ok(l) => {
            drop(l);
            r.ok("listen", format!("{} is free", a.listen));
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => r.fail(
            "listen",
            format!(
                "{} is in use: is Lavalink or another RezaletLink running?",
                a.listen
            ),
        ),
        Err(e) => r.fail("listen", format!("cannot listen on {}: {e}", a.listen)),
    }

    // YouTube, through the configured signature solver.
    let (youtube, solver) = crate::build_youtube(&a, &http);
    let t = Instant::now();
    match tokio::time::timeout(WAIT, youtube.resolve_audio_url(PROBE_VIDEO)).await {
        Ok(Ok(u)) => r.ok(
            "youtube",
            format!(
                "audio url resolved in {} ms (client {}, {}signature solver {solver})",
                t.elapsed().as_millis(),
                u.client.name(),
                youtube
                    .route_label(u.route)
                    .map(|r| format!("route {r}, "))
                    .unwrap_or_default()
            ),
        ),
        Ok(Err(e)) => r.fail(
            "youtube",
            format!("no audio url ({e}); see the troubleshooting page about the signature solver"),
        ),
        Err(_) => r.fail(
            "youtube",
            "no answer in 20 s: is the network or a firewall blocking YouTube?",
        ),
    }

    let transport = || Arc::new(http.clone());
    if a.spotify_web {
        // No account: anonymous web player, with spotify_token_url as fallback (gettoken).
        let s = match (&a.spotify, &a.spotify_token_url) {
            (Some((id, secret)), url) => {
                let mut s = rl_sources::Spotify::new(transport(), id, secret, &a.spotify_market);
                if let Some(url) = url {
                    s = s.with_token_fallback(url);
                }
                s
            }
            (None, url) => {
                let mut s = rl_sources::Spotify::new_web(transport(), &a.spotify_market);
                if let Some(url) = url {
                    s = s.with_token_fallback(url);
                }
                s
            }
        };
        match tokio::time::timeout(WAIT, s.search("Never Gonna Give You Up")).await {
            Ok(Ok(v)) if !v.is_empty() => r.ok("spotify", "anonymous web/gettoken search works"),
            Ok(Ok(_)) => r.warn("spotify", "spotify search found nothing"),
            Ok(Err(e)) => r.fail("spotify", format!("{e} (spotify_web / spotify_token_url)")),
            Err(_) => r.fail("spotify", "no answer in 20 s"),
        }
    } else if let Some(url) = &a.spotify_token_url {
        let s = rl_sources::Spotify::new_with_token_url(transport(), url, &a.spotify_market);
        match tokio::time::timeout(WAIT, s.search("Never Gonna Give You Up")).await {
            Ok(Ok(v)) if !v.is_empty() => r.ok("spotify", "token endpoint works, search works"),
            Ok(Ok(_)) => r.warn(
                "spotify",
                "token endpoint works, but the search found nothing",
            ),
            Ok(Err(e)) => r.fail("spotify", format!("{e} (check spotify_token_url)")),
            Err(_) => r.fail("spotify", "no answer in 20 s"),
        }
    } else if let Some((id, secret)) = &a.spotify {
        let s = rl_sources::Spotify::new(transport(), id, secret, &a.spotify_market);
        match tokio::time::timeout(WAIT, s.search("Never Gonna Give You Up")).await {
            Ok(Ok(v)) if !v.is_empty() => r.ok("spotify", "credentials accepted, search works"),
            Ok(Ok(_)) => r.warn(
                "spotify",
                "credentials accepted, but the search found nothing",
            ),
            Ok(Err(e)) => r.fail(
                "spotify",
                format!("{e} (check spotify_client_id / spotify_client_secret)"),
            ),
            Err(_) => r.fail("spotify", "no answer in 20 s"),
        }
    }
    if a.soundcloud {
        let s = rl_sources::SoundCloud::new(transport(), a.soundcloud_client_id.as_deref());
        match tokio::time::timeout(WAIT, s.search("lofi")).await {
            Ok(Ok(_)) => r.ok("soundcloud", "search works"),
            Ok(Err(e)) => r.fail("soundcloud", e.to_string()),
            Err(_) => r.fail("soundcloud", "no answer in 20 s"),
        }
    }
    if a.deezer {
        let d = rl_sources::Deezer::new(transport());
        match tokio::time::timeout(WAIT, d.search("Never Gonna Give You Up")).await {
            Ok(Ok(v)) if !v.is_empty() => r.ok("deezer", "search works"),
            Ok(Ok(_)) => r.warn("deezer", "Deezer answered, but the search found nothing"),
            Ok(Err(e)) => r.fail("deezer", e.to_string()),
            Err(_) => r.fail("deezer", "no answer in 20 s"),
        }
    }
    if a.applemusic {
        let m = rl_sources::AppleMusic::new(transport());
        match tokio::time::timeout(WAIT, m.search("Never Gonna Give You Up")).await {
            Ok(Ok(v)) if !v.is_empty() => r.ok("applemusic", "search works"),
            Ok(Ok(_)) => r.warn("applemusic", "Apple answered, but the search found nothing"),
            Ok(Err(e)) => r.fail("applemusic", e.to_string()),
            Err(_) => r.fail("applemusic", "no answer in 20 s"),
        }
    }
    if a.bandcamp {
        match tokio::time::timeout(WAIT, http.get("https://bandcamp.com/", &[])).await {
            Ok(Ok(resp)) if resp.status.is_success() || resp.status.is_redirection() => {
                r.ok("bandcamp", "bandcamp.com answers")
            }
            Ok(Ok(resp)) => r.warn(
                "bandcamp",
                format!("bandcamp.com answered HTTP {}", resp.status),
            ),
            Ok(Err(e)) => r.fail("bandcamp", e),
            Err(_) => r.fail("bandcamp", "no answer in 20 s"),
        }
    }
    if a.twitch {
        let tw = rl_sources::Twitch::new(transport());
        match tokio::time::timeout(WAIT, tw.load("https://www.twitch.tv/twitch")).await {
            Ok(Ok(_) | Err(rl_sources::TwitchError::Offline(_))) => {
                r.ok("twitch", "Twitch answers")
            }
            Ok(Err(e)) => r.fail("twitch", e.to_string()),
            Err(_) => r.fail("twitch", "no answer in 20 s"),
        }
    }
    if let Some(h) = &a.hosted {
        let auth = format!("Bearer {}", h.token);
        match tokio::time::timeout(WAIT, http.get(&h.keys_url, &[("authorization", &auth)])).await {
            Ok(Ok(resp)) if resp.status.is_success() => r.ok("hosted", "the key service answers"),
            Ok(Ok(resp)) => r.fail(
                "hosted",
                format!("the key service answered HTTP {}", resp.status),
            ),
            Ok(Err(e)) => r.fail("hosted", format!("the key service is not reachable: {e}")),
            Err(_) => r.fail("hosted", "the key service did not answer in 20 s"),
        }
    }

    // Plugins: loaded as the server would (their settings are never printed).
    if let Some(dir) = a
        .plugins_dir
        .as_ref()
        .filter(|d| crate::plugins::BUILT_IN && d.is_dir())
    {
        match crate::plugins::inspect(dir, a.http_allow_private, a.plugin_settings.clone()).await {
            Ok(i) => {
                for (name, what) in &i.loaded {
                    r.ok("plugins", format!("{name} loaded ({what})"));
                }
                for (file, e) in &i.failed {
                    r.fail("plugins", format!("{file}: {e}"));
                }
                if i.loaded.is_empty() && i.failed.is_empty() {
                    r.warn("plugins", format!("no *.wasm in {}", dir.display()));
                }
                let names: Vec<&String> = i.loaded.iter().map(|(n, _)| n).collect();
                for name in a.plugin_settings.keys().filter(|n| !names.contains(n)) {
                    r.warn(
                        "plugins",
                        format!("plugin.{name}.* is set, but no plugin of that name was loaded"),
                    );
                }
            }
            Err(e) => r.fail("plugins", format!("{e:#}")),
        }
    }

    // Outbound UDP: Discord voice sends and receives UDP. A DNS question to public resolvers
    // shows whether UDP leaves this machine (it does not prove every port is open).
    match tokio::task::spawn_blocking(udp_check).await {
        Ok(Ok((server, ms))) => r.ok(
            "udp",
            format!("outbound UDP works ({server} answered in {ms} ms)"),
        ),
        Ok(Err(e)) => r.fail(
            "udp",
            format!("{e}: Discord voice needs outbound UDP; check the firewall"),
        ),
        Err(e) => r.fail("udp", e.to_string()),
    }

    // The clock, from YouTube's `Date` header.
    match tokio::time::timeout(WAIT, http.get("https://www.youtube.com/generate_204", &[])).await {
        Ok(Ok(resp)) => {
            match resp
                .headers
                .get("date")
                .and_then(|v| v.to_str().ok())
                .and_then(http_date)
            {
                Some(server) => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    let off = now - server as f64;
                    if off.abs() > CLOCK_WARN_S {
                        r.fail("clock", format!("off by {off:.0} s: set the system clock (TLS and DAVE need it right)"));
                    } else {
                        r.ok("clock", format!("off by {:.1} s", off.abs()));
                    }
                }
                None => r.warn("clock", "could not read the time from the network"),
            }
        }
        _ => r.warn("clock", "could not read the time from the network"),
    }

    // The version.
    if a.update_check {
        match tokio::time::timeout(WAIT, crate::update::latest(&http)).await {
            Ok(Ok((tag, url))) => match crate::update::newer(env!("CARGO_PKG_VERSION"), &tag) {
                Some(v) => r.warn("version", format!("{v} is out: {url}")),
                None => r.ok("version", "this is the latest release"),
            },
            _ => r.warn("version", "could not check for a newer release"),
        }
    }
    r.end()
}

/// A DNS question for `discord.com` to public resolvers over UDP: who answered, in how many ms.
fn udp_check() -> Result<(&'static str, u128), String> {
    // Header: id 0x5254, recursion desired, one question; then discord.com A IN.
    let mut q = vec![0x52, 0x54, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["discord", "com"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    let mut last = String::from("no resolver answered");
    for server in ["1.1.1.1:53", "8.8.8.8:53"] {
        let socket =
            UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("cannot open a UDP socket: {e}"))?;
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        let t = Instant::now();
        if let Err(e) = socket.send_to(&q, server) {
            last = format!("cannot send UDP: {e}");
            continue;
        }
        let mut buf = [0u8; 512];
        match socket.recv_from(&mut buf) {
            Ok((n, _)) if n >= 12 && buf[0] == 0x52 && buf[1] == 0x54 => {
                return Ok((server.trim_end_matches(":53"), t.elapsed().as_millis()));
            }
            Ok(_) => last = "an unexpected UDP answer".into(),
            Err(_) => last = "no UDP answer in 3 s".into(),
        }
    }
    Err(last)
}

/// `Tue, 15 Nov 1994 08:12:31 GMT` → seconds since 1970.
fn http_date(s: &str) -> Option<i64> {
    let mut it = s.split_whitespace().skip(1);
    let day: i64 = it.next()?.parse().ok()?;
    let name = it.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == name)? as i64
        + 1;
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|x| x.parse::<i64>().ok());
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    // Days from 1970-01-01 (proleptic Gregorian; Howard Hinnant's algorithm).
    let (y, mo) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * mo + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + m * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            http_date("Tue, 15 Nov 1994 08:12:31 GMT"),
            Some(784_887_151)
        );
        assert_eq!(
            http_date("Wed, 11 Nov 2026 12:00:00 GMT"),
            Some(1_794_398_400)
        );
        assert_eq!(http_date("nonsense"), None);
    }
}
