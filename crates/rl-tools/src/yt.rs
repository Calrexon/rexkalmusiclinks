//! `rl-tools yt` (M6): requests a video with every InnerTube client; playability, format
//! count, is itag 251 (WebM/Opus) there, is its URL plain or ciphered, was it forced to SABR, and
//! what googlevideo says to a closed-range request on the resolved URL — written as a table.
//!
//! M8: `--signature-solver local|yt-cipher` selects the signature solver; `--compare N` compares
//! the local solver with yt-cipher on the live player on N random `n`/`sig` inputs and on the
//! video's real format URLs (needs `--cipher-env`).

use std::path::PathBuf;

use anyhow::{Context, bail};
use rl_youtube::cipher::Cipher;
use rl_youtube::http::Http;
use rl_youtube::innertube::{Client, InnerTube};
use rl_youtube::signature::{LocalSolver, Signer};
use rl_youtube::source::{Container, NetworkSource, SourceEvent, StreamUrl};
use rl_youtube::youtube::{Target, Track, YouTube, identify};
use tracing::{info, warn};

pub struct Options {
    pub video: String,
    pub clients: Vec<Client>,
    pub cipher_env: Option<PathBuf>,
    pub cipher_url: String,
    /// Signature solver: `local` | `yt-cipher` (default: yt-cipher if `--cipher-env` is given).
    pub signature_solver: Option<String>,
    /// Player script folder of the local solver.
    pub player_script_cache: Option<PathBuf>,
    /// Local ↔ yt-cipher comparison: number of random inputs.
    pub compare: Option<usize>,
    /// Write the raw response to a file: (kind, query, file). Kind: search | music | playlist |
    /// continuation | mix.
    pub raw: Option<(String, String, PathBuf)>,
    /// Test the YouTube source: (kind, value). Kind: search | music | playlist | audio | batch | save18.
    pub probe: Option<(String, String)>,
    /// Do not add the visitor id to requests.
    pub no_visitor: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut a = Options {
            video: "dQw4w9WgXcQ".into(),
            clients: Client::ALL.to_vec(),
            cipher_env: None,
            cipher_url: "http://127.0.0.1:8001".into(),
            signature_solver: None,
            player_script_cache: None,
            compare: None,
            raw: None,
            probe: None,
            no_visitor: false,
        };
        let mut it = args.iter();
        while let Some(s) = it.next() {
            let mut value = || it.next().with_context(|| format!("{s} needs a value"));
            match s.as_str() {
                "--video" => a.video = value()?.clone(),
                "--clients" => {
                    a.clients = value()?
                        .split(',')
                        .map(|x| {
                            Client::from_name(x.trim()).with_context(|| format!("client: {x}"))
                        })
                        .collect::<anyhow::Result<_>>()?
                }
                "--cipher-env" => a.cipher_env = Some(PathBuf::from(value()?)),
                "--cipher-url" => a.cipher_url = value()?.clone(),
                "--signature-solver" => {
                    a.signature_solver = Some(crate::connect::signature_solver_choice(value()?)?)
                }
                "--player-script-cache" => a.player_script_cache = Some(PathBuf::from(value()?)),
                "--compare" => {
                    a.compare = Some(value()?.parse().context("--compare needs a number")?)
                }
                "--no-visitor" => a.no_visitor = true,
                "--raw" => {
                    let kind = value()?.clone();
                    let query = it.next().context("--raw kind query file")?.clone();
                    let file = it.next().context("--raw kind query file")?.clone();
                    a.raw = Some((kind, query, PathBuf::from(file)));
                }
                "--save18" => {
                    let query = value()?.clone();
                    let file = it.next().context("--save18 query file")?.clone();
                    a.probe = Some(("save18".into(), format!("{query}|||{file}")));
                }
                "--search" | "--music" | "--playlist" | "--audio" | "--batch" => {
                    a.probe = Some((s.trim_start_matches('-').to_owned(), value()?.clone()))
                }
                d => bail!("unknown option: {d}"),
            }
        }
        Ok(a)
    }
}

pub async fn run(a: Options) -> anyhow::Result<()> {
    rl_voice::init_tls();
    let http = Http::new().map_err(anyhow::Error::msg)?;
    let yt = InnerTube::new(http.clone());
    if let Some((kind, query, file)) = &a.raw {
        let v = match kind.as_str() {
            "search" => yt.search_raw(query).await,
            "music" => yt.music_search_raw(query).await,
            "playlist" => yt.playlist_raw(query).await,
            "continuation" => yt.continuation_raw(query).await,
            "mix" => {
                let (v, l) = query.split_once(',').context("mix: video,playlist")?;
                yt.next_raw(Some(v).filter(|v| !v.is_empty()), l).await
            }
            d => bail!("raw kind: {d}"),
        }
        .map_err(anyhow::Error::msg)?;
        std::fs::write(file, serde_json::to_vec_pretty(&v)?)?;
        info!(file = %file.display(), "raw response written");
        return Ok(());
    }
    let cipher = match &a.cipher_env {
        Some(path) => Some(Cipher::new(
            http.clone(),
            a.cipher_url.clone(),
            Cipher::read_key(path).map_err(anyhow::Error::msg)?,
        )),
        None => None,
    };
    let signer = match a.signature_solver.as_deref() {
        Some("local") => Some(Signer::local(LocalSolver::new(
            http.clone(),
            a.player_script_cache.clone(),
        ))),
        Some(_) => {
            Some(Signer::Remote(cipher.clone().context(
                "--signature-solver yt-cipher needs --cipher-env",
            )?))
        }
        None => cipher.clone().map(Signer::Remote),
    };
    if let Some(count) = a.compare {
        let c = cipher.clone().context("--compare needs --cipher-env")?;
        let local = LocalSolver::new(http.clone(), a.player_script_cache.clone());
        return crate::compare::compare(&yt, &local, &c, count, &a.video).await;
    }
    if let Some((kind, value)) = &a.probe {
        return probe(YouTube::with_signer(http.clone(), signer), kind, value).await;
    }
    yt.set_send_visitor(!a.no_visitor);
    match yt.ensure_visitor().await {
        Ok(v) => info!(length = v.len(), "visitor id received"),
        Err(e) => warn!("visitor id: {e}"),
    }
    let mut script = None;
    let mut sts = None;
    if let Some(c) = &signer {
        let s_url = yt.player_script_url().await.map_err(anyhow::Error::msg)?;
        let s = c.sts(&s_url).await.map_err(anyhow::Error::msg)?;
        info!(script = %s_url, sts = s, solver = c.name(), "player script");
        script = Some(s_url);
        sts = Some(s);
    }

    for client in &a.clients {
        let p = match yt.player(*client, &a.video, sts).await {
            Ok(p) => p,
            Err(e) => {
                warn!(client = client.name(), "request failed: {e}");
                continue;
            }
        };
        let f251 = p.formats.iter().find(|f| f.itag == 251);
        let audio = p
            .formats
            .iter()
            .filter(|f| f.mime.starts_with("audio/"))
            .count();
        info!(
            client = client.name(),
            status = %p.status,
            reason = p.reason.as_deref().unwrap_or(""),
            formats = p.formats.len(),
            audio,
            itag251 = f251.is_some(),
            plain = f251.is_some_and(|f| f.url.is_some()),
            ciphered = f251.is_some_and(|f| f.cipher.is_some()),
            sabr = p.sabr,
            title = p.video.as_ref().map(|v| v.title.as_str()).unwrap_or(""),
            "player response"
        );
        let list: Vec<String> = p
            .formats
            .iter()
            .map(|f| {
                let t = if f.url.is_some() {
                    "d"
                } else if f.cipher.is_some() {
                    "s"
                } else {
                    "-"
                };
                format!("{}{t}", f.itag)
            })
            .collect();
        info!(client = client.name(), formats = %list.join(" "), "formats (d direct, s ciphered, - no URL)");
        // If itag 18 (MP4, H.264 + AAC) has a plain URL, download it end to end: does it really stream?
        if let Some(f18) = p.formats.iter().find(|f| f.itag == 18 && f.url.is_some()) {
            let u = f18.url.clone().unwrap_or_default();
            let has_n = u.contains("&n=") || u.contains("?n=");
            let downloader = rl_youtube::download::Downloader::new(Default::default())?
                .with_user_agent(client.user_agent());
            let mut stream = downloader.stream_sized(u.parse()?, 0, f18.content_length);
            let t = std::time::Instant::now();
            let mut bytes = 0usize;
            let mut error = None;
            while let Some(v) = stream.next_chunk().await {
                match v {
                    Ok(v) => bytes += v.len(),
                    Err(e) => {
                        error = Some(e.to_string());
                        break;
                    }
                }
            }
            let secs = t.elapsed().as_secs_f64();
            info!(
                client = client.name(),
                mime = %f18.mime,
                has_n,
                length = ?f18.content_length,
                bytes,
                secs = format!("{secs:.1}"),
                kb_s = format!("{:.0}", bytes as f64 / 1024.0 / secs.max(0.001)),
                error = error.as_deref().unwrap_or(""),
                "itag 18 full download"
            );
        }
        let Some(f) = f251 else { continue };
        // URLs to try: the plain URL as is, and (if any) the one passed through the signature solver.
        let mut urls = Vec::new();
        if let Some(u) = &f.url {
            urls.push(("plain", u.clone()));
        }
        if let (Some(c), Some(s)) = (&signer, &script) {
            match c.resolve(f, s).await {
                Ok(u) => urls.push(("resolved", u)),
                Err(e) => warn!(
                    client = client.name(),
                    solver = c.name(),
                    "signature solver: {e}"
                ),
            }
        }
        let last = f.content_length.unwrap_or(1_000_000).saturating_sub(1);
        for (kind, u) in urls {
            for (start, end) in [
                (0u64, 65_535u64),
                (last / 2, last / 2 + 65_535),
                (0, 1_048_575),
                (1_048_576, 1_114_111),
            ] {
                let range = format!("bytes={start}-{}", end.min(last));
                let ua = client.user_agent();
                let t = std::time::Instant::now();
                let r = http.get(&u, &[("range", &range), ("user-agent", ua)]).await;
                // The plugin's way: the range in a URL parameter (`range=` + `rn=`), no header.
                let pu = format!("{u}&range={start}-{}&rn=1", end.min(last));
                if let Ok(r2) = http.get(&pu, &[("user-agent", ua)]).await {
                    info!(client = client.name(), kind, %range, status = %r2.status, bytes = r2.body.len(), "googlevideo (range= parameter)");
                }
                match r {
                    Ok(r) => info!(
                        client = client.name(),
                        kind,
                        %range,
                        status = %r.status,
                        bytes = r.body.len(),
                        ms = t.elapsed().as_millis() as u64,
                        first4 = %r.body.iter().take(4).map(|x| format!("{x:02X}")).collect::<String>(),
                        "googlevideo"
                    ),
                    Err(e) => warn!(client = client.name(), kind, "googlevideo: {e}"),
                }
            }
        }
    }
    Ok(())
}

fn print(i: usize, t: &Track) {
    info!(
        "{i:>3}. {} | {} | {}:{:02}{} | {}",
        t.id,
        t.author,
        t.duration_ms / 60_000,
        t.duration_ms / 1000 % 60,
        if t.live { " LIVE" } else { "" },
        t.title
    );
}

async fn probe(yt: YouTube, kind: &str, value: &str) -> anyhow::Result<()> {
    let t = std::time::Instant::now();
    match kind {
        "search" | "music" => {
            let l = if kind == "search" {
                yt.search(value).await
            } else {
                yt.music_search(value).await
            }
            .map_err(anyhow::Error::msg)?;
            info!(
                results = l.len(),
                ms = t.elapsed().as_millis() as u64,
                "search"
            );
            l.iter().enumerate().for_each(|(i, p)| print(i, p));
        }
        "playlist" => {
            let Some(Target::Playlist { playlist, video }) = identify(value) else {
                bail!("not a playlist URL")
            };
            let l = yt
                .playlist(&playlist, video.as_deref())
                .await
                .map_err(anyhow::Error::msg)?;
            info!(name = %l.name, tracks = l.tracks.len(), selected = ?l.selected, ms = t.elapsed().as_millis() as u64, "playlist");
            l.tracks
                .iter()
                .enumerate()
                .take(5)
                .for_each(|(i, p)| print(i, p));
            if let Some(p) = l.tracks.last() {
                print(l.tracks.len() - 1, p);
            }
        }
        "audio" => {
            let s = yt.audio_url(value).await.map_err(anyhow::Error::msg)?;
            info!(
                client = s.client.name(),
                itag = s.format.itag,
                bytes = ?s.format.content_length,
                ms = t.elapsed().as_millis() as u64,
                "audio URL"
            );
            print(0, &s.track);
        }
        "save18" => {
            // For tests: write itag 18 (ANDROID, MP4/AAC) of the first search result to a file.
            let (query, file) = value.split_once("|||").context("save18")?;
            let p = yt.search(query).await.map_err(anyhow::Error::msg)?;
            let p = p.iter().find(|p| !p.live).context("no results")?;
            yt.innertube().ensure_visitor().await.ok();
            let c = yt
                .innertube()
                .player(Client::Android, &p.id, None)
                .await
                .map_err(anyhow::Error::msg)?;
            let f = c
                .formats
                .iter()
                .find(|f| f.itag == 18 && f.url.is_some())
                .context("no itag 18")?;
            let downloader = rl_youtube::download::Downloader::new(Default::default())?
                .with_user_agent(Client::Android.user_agent());
            let mut stream = downloader.stream(f.url.clone().unwrap_or_default().parse()?, 0);
            let mut v = Vec::new();
            while let Some(x) = stream.next_chunk().await {
                v.extend_from_slice(&x?);
            }
            std::fs::write(file, &v)?;
            info!(id = %p.id, title = %p.title, bytes = v.len(), %file, "itag 18 saved");
        }
        "batch" => {
            let queries: Vec<&str> = value
                .split(';')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .collect();
            let mut succeeded = 0;
            for (i, q) in queries.iter().enumerate() {
                match batch_one(&yt, q).await {
                    Ok(o) => {
                        succeeded += 1;
                        info!("{:>2}. OK     {q} → {o}", i + 1);
                    }
                    Err(e) => warn!("{:>2}. ERROR  {q} → {e:#}", i + 1),
                }
            }
            info!(
                succeeded,
                total = queries.len(),
                secs = t.elapsed().as_secs(),
                "batch test result"
            );
        }
        d => bail!("kind: {d}"),
    }
    Ok(())
}

/// Search → first non-live result → audio URL → download the whole file and parse the WebM.
async fn batch_one(yt: &YouTube, query: &str) -> anyhow::Result<String> {
    let l = yt.search(query).await.map_err(anyhow::Error::msg)?;
    let p = l.iter().find(|p| !p.live).context("no results")?;
    let t = std::time::Instant::now();
    let s = yt.audio_url(&p.id).await.map_err(anyhow::Error::msg)?;
    let resolve_ms = t.elapsed().as_millis() as u64;
    let downloader = rl_youtube::download::Downloader::new(Default::default())?
        .with_user_agent(s.client.user_agent());
    let container = if s.format.is_webm_opus() {
        Container::Webm
    } else {
        Container::Mp4
    };
    // The same chain as in playback: network source → 20 ms Opus frames (for MP4 AAC decode + encode).
    let mut source = NetworkSource::open(
        downloader,
        StreamUrl::fixed(s.url.parse()?),
        container,
        0,
        None,
        s.format.content_length,
    );
    let (mut bytes, mut frames) = (0usize, 0usize);
    let t = std::time::Instant::now();
    loop {
        match source.next_event().await {
            Some(SourceEvent::Frame { data, .. }) => {
                frames += 1;
                bytes += data.len();
            }
            Some(SourceEvent::Info(_)) => {}
            Some(SourceEvent::Finished) | None => break,
            Some(SourceEvent::Error(e)) => anyhow::bail!("{e}"),
        }
    }
    let secs = t.elapsed().as_secs_f64();
    let duration = frames as f64 * 0.02;
    anyhow::ensure!(frames > 0, "no Opus frames");
    let expected = s.track.duration_ms as f64 / 1000.0;
    anyhow::ensure!(
        (duration - expected).abs() < 3.0,
        "duration mismatch: {duration:.0} s / {expected:.0} s"
    );
    Ok(format!(
        "{} | {} itag {} | resolve {resolve_ms} ms | {frames} frames ≈ {duration:.0} s, in {secs:.1} s ({:.0}× real time) | Opus {:.0} kbps",
        s.track.title,
        s.client.name(),
        s.format.itag,
        duration / secs.max(0.001),
        bytes as f64 * 8.0 / 1000.0 / duration.max(0.001)
    ))
}
