//! Making a track source playable: YouTube id → audio URL (with a refresher that resolves the same
//! format again once it expires), direct URL → network source. Moved from `rl-tools connect`
//! (M6); search / playlist resolution is the bot's job (Lavalink `loadtracks`).
//! A Spotify track is first matched to a YouTube video id (`rl_sources::matching`, cached); if it
//! cannot be matched it is an error, which the engine turns into the usual "load failed" path.
//! A SoundCloud track is resolved to the signed url of its HLS playlist (or, for MP3-only uploads,
//! its MP3 file); when that expires, the track is resolved again (same preset).

use rl_sources::{Bandcamp, SoundCloud, SoundCloudTrack, Twitch};

use std::sync::Arc;
use std::time::Instant;

use rl_sources::{MatchRequest, Matcher};
use rl_youtube::download::Downloader;
use rl_youtube::source::{Container, Refresher, StreamUrl};
use rl_youtube::youtube::YouTube;
use tracing::info;

use crate::TrackSource;
use crate::engine::{InternalSource, Resolved};

/// The source made playable with the engine's shared clients (`loudness_normalization`: apply
/// YouTube's loudness normalization, see [`normalization_gain`]).
pub(crate) async fn resolve(
    source: InternalSource,
    shared: crate::Shared,
) -> Result<Resolved, String> {
    let yt = shared.youtube;
    let matcher: &Matcher = &shared.matcher;
    let normalize = shared.loudness_normalization;
    let (soundcloud, bandcamp, twitch) = (shared.soundcloud, shared.bandcamp, shared.twitch);
    let http = shared.http;
    let local = shared.local;
    let deezer = shared.deezer;
    match source {
        InternalSource::Packets(p) => Ok(Resolved::Memory(p)),
        InternalSource::External(TrackSource::Url { url, mp4 }) => {
            let uri: hyper::Uri = url
                .parse()
                .map_err(|e| format!("invalid url ({url}): {e}"))?;
            info!(%uri, mp4, "will play from network");
            Ok(Resolved::Network {
                downloader: downloader()?,
                url: StreamUrl::fixed(uri),
                container: if mp4 { Container::Mp4 } else { Container::Webm },
                size: None,
                track_gain: 1.0,
            })
        }
        InternalSource::External(TrackSource::YouTube { id }) => youtube(&yt, id, normalize).await,
        InternalSource::External(TrackSource::Spotify {
            id,
            title,
            author,
            duration_ms,
            isrc,
        }) => {
            let t = Instant::now();
            let request = MatchRequest {
                id: &id,
                title: &title,
                author: &author,
                duration_ms,
                isrc: isrc.as_deref(),
            };
            let video = matcher
                .match_track(&yt, &request)
                .await
                .map_err(|e| format!("could not match Spotify track to YouTube: {e}"))?;
            info!(
                spotify = %id,
                youtube = %video,
                ms = t.elapsed().as_millis() as u64,
                "will play Spotify track"
            );
            youtube_with_soundcloud_fallback(
                &yt,
                soundcloud.as_ref(),
                video,
                (&title, &author, duration_ms),
                normalize,
            )
            .await
        }
        InternalSource::External(TrackSource::Deezer {
            id,
            title,
            author,
            duration_ms,
            isrc,
        }) => {
            let t = Instant::now();
            // Its own key in the match cache, apart from Spotify ids.
            let key = rl_sources::deezer::match_key(&id);
            // A track code without an ISRC (an older one): ask Deezer, unless the match is
            // already cached or being searched (then the ISRC would not be used), and not for
            // long (a slow Deezer must not hold the track up: the title match still works).
            let isrc = match (isrc, &deezer) {
                (Some(i), _) => Some(i),
                (None, Some(d)) if !matcher.knows(&key) => {
                    tokio::time::timeout(ISRC_WAIT, d.isrc(&id))
                        .await
                        .ok()
                        .flatten()
                }
                (None, _) => None,
            };
            let request = MatchRequest {
                id: &key,
                title: &title,
                author: &author,
                duration_ms,
                isrc: isrc.as_deref(),
            };
            let video = matcher
                .match_track(&yt, &request)
                .await
                .map_err(|e| format!("could not match Deezer track to YouTube: {e}"))?;
            info!(
                deezer = %id,
                youtube = %video,
                ms = t.elapsed().as_millis() as u64,
                "will play Deezer track"
            );
            youtube_with_soundcloud_fallback(
                &yt,
                soundcloud.as_ref(),
                video,
                (&title, &author, duration_ms),
                normalize,
            )
            .await
        }
        InternalSource::External(TrackSource::AppleMusic {
            id,
            title,
            author,
            duration_ms,
        }) => {
            let t = Instant::now();
            let key = rl_sources::applemusic::match_key(&id);
            let request = MatchRequest {
                id: &key,
                title: &title,
                author: &author,
                duration_ms,
                isrc: None,
            };
            let video = matcher
                .match_track(&yt, &request)
                .await
                .map_err(|e| format!("could not match Apple Music song to YouTube: {e}"))?;
            info!(
                applemusic = %id,
                youtube = %video,
                ms = t.elapsed().as_millis() as u64,
                "will play Apple Music song"
            );
            youtube_with_soundcloud_fallback(
                &yt,
                soundcloud.as_ref(),
                video,
                (&title, &author, duration_ms),
                normalize,
            )
            .await
        }
        InternalSource::External(TrackSource::SoundCloud { url }) => {
            let sc = soundcloud.ok_or("SoundCloud is not enabled on this RezaletLink")?;
            soundcloud_stream(sc, url).await
        }
        InternalSource::External(TrackSource::Bandcamp { url }) => {
            let bc = bandcamp.ok_or("Bandcamp is not enabled on this RezaletLink")?;
            bandcamp_stream(bc, url).await
        }
        InternalSource::External(TrackSource::Twitch { url }) => {
            let tw = twitch.ok_or("Twitch is not enabled on this RezaletLink")?;
            twitch_stream(tw, url).await
        }
        InternalSource::External(TrackSource::Http { url }) => {
            let d = http.ok_or("HTTP audio is not enabled on this RezaletLink")?;
            http_stream(d, url).await
        }
        InternalSource::External(TrackSource::Local { path }) => {
            let d = local.ok_or("local files are not enabled on this RezaletLink")?;
            let url = rl_youtube::download::file_url(std::path::Path::new(&path));
            http_stream(d, url).await
        }
        InternalSource::External(TrackSource::Plugin { plugin, url }) => {
            let plugins = shared
                .plugins
                .ok_or("plugins are not loaded on this RezaletLink")?;
            let t = Instant::now();
            let audio = plugins.resolve(&plugin, &url).await?;
            info!(%plugin, ms = t.elapsed().as_millis() as u64, "plugin track resolved");
            match audio {
                crate::PluginAudio::YouTube(id) => youtube(&yt, id, normalize).await,
                crate::PluginAudio::Url(audio) => {
                    let d = http.ok_or("HTTP audio is not enabled on this RezaletLink (plugin tracks with an audio url need http = true)")?;
                    plugin_stream(d, plugins, plugin, url, audio).await
                }
            }
        }
    }
}

/// A plugin track's audio url, played like an HTTP track through the guarded downloader. When
/// it expires the plugin is asked again (the same file is expected: the download continues from
/// the same byte); an url that turned out to be a playlist (`.m3u`, `.pls`) is not refreshed.
async fn plugin_stream(
    downloader: rl_youtube::download::Downloader,
    plugins: Arc<dyn crate::PluginResolver>,
    plugin: String,
    token: String,
    url: String,
) -> Result<Resolved, String> {
    let p = rl_youtube::direct::probe_for_play(&downloader, &url).await?;
    info!(%plugin, container = ?p.container, live = p.live, "plugin audio resolved");
    let uri: hyper::Uri = p
        .url
        .parse()
        .map_err(|_| format!("invalid plugin audio url ({plugin})"))?;
    let stream = if p.url == url {
        let refresher: Refresher = Arc::new(move || {
            let (plugins, plugin, token) = (plugins.clone(), plugin.clone(), token.clone());
            Box::pin(async move {
                match plugins.resolve(&plugin, &token).await? {
                    crate::PluginAudio::Url(u) => Ok(u),
                    crate::PluginAudio::YouTube(_) => Err(format!(
                        "plugin {plugin} refreshed the audio with a YouTube id"
                    )),
                }
            })
        });
        StreamUrl::refreshable(uri, refresher)
    } else {
        StreamUrl::fixed(uri)
    };
    Ok(Resolved::Network {
        downloader: if p.live {
            downloader.live()
        } else {
            downloader
        },
        url: stream,
        container: p.container,
        size: p.size,
        track_gain: 1.0,
    })
}

/// Longest wait for a Deezer track's ISRC before matching it by title instead.
const ISRC_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

async fn http_stream(
    downloader: rl_youtube::download::Downloader,
    url: String,
) -> Result<Resolved, String> {
    let t = Instant::now();
    let p = rl_youtube::direct::probe_for_play(&downloader, &url).await?;
    info!(
        container = ?p.container,
        live = p.live,
        ms = t.elapsed().as_millis() as u64,
        "HTTP audio resolved"
    );
    Ok(Resolved::Network {
        downloader: if p.live {
            downloader.live()
        } else {
            downloader
        },
        url: rl_youtube::direct::stream_url(&p.url)?,
        container: p.container,
        size: p.size,
        track_gain: 1.0,
    })
}

async fn twitch_stream(twitch: Arc<Twitch>, url: String) -> Result<Resolved, String> {
    let t = Instant::now();
    let master = twitch.stream(&url).await.map_err(|e| e.to_string())?;
    info!(%url, ms = t.elapsed().as_millis() as u64, "Twitch: live stream resolved");
    let uri: hyper::Uri = master
        .parse()
        .map_err(|_| "invalid Twitch stream url".to_owned())?;
    // The token lives ~20 minutes: a fresh one when the stream answers 403.
    let refresher: Refresher = Arc::new(move || {
        let (twitch, url) = (twitch.clone(), url.clone());
        Box::pin(async move { twitch.stream(&url).await.map_err(|e| e.to_string()) })
    });
    Ok(Resolved::Network {
        downloader: downloader()?,
        url: StreamUrl::refreshable(uri, refresher),
        container: Container::Live,
        size: None,
        track_gain: 1.0,
    })
}

async fn bandcamp_stream(bc: Arc<Bandcamp>, url: String) -> Result<Resolved, String> {
    let t = Instant::now();
    let mp3 = bc.stream(&url).await.map_err(|e| e.to_string())?;
    info!(%url, ms = t.elapsed().as_millis() as u64, "Bandcamp: stream resolved");
    let uri: hyper::Uri = mp3
        .parse()
        .map_err(|_| "invalid Bandcamp stream url".to_owned())?;
    // The signed url expires: the page is loaded again (same file, so the download continues
    // from the same byte).
    let refresher: Refresher = Arc::new(move || {
        let (bc, url) = (bc.clone(), url.clone());
        Box::pin(async move { bc.stream(&url).await.map_err(|e| e.to_string()) })
    });
    Ok(Resolved::Network {
        downloader: downloader()?,
        url: StreamUrl::refreshable(uri, refresher),
        container: Container::Mp3,
        size: None,
        track_gain: 1.0,
    })
}

async fn soundcloud_stream(sc: Arc<SoundCloud>, url: String) -> Result<Resolved, String> {
    let t = Instant::now();
    let s = sc.stream(&url).await.map_err(|e| e.to_string())?;
    info!(
        %url,
        preset = %s.preset,
        ms = t.elapsed().as_millis() as u64,
        "SoundCloud: stream resolved"
    );
    let uri: hyper::Uri = s
        .url
        .parse()
        .map_err(|_| "invalid SoundCloud stream url".to_owned())?;
    let preset = s.preset;
    let container = if s.mp3 {
        Container::Mp3
    } else {
        Container::Hls
    };
    let refresher: Refresher = Arc::new(move || {
        let (sc, url, preset) = (sc.clone(), url.clone(), preset.clone());
        Box::pin(async move {
            let s = sc.stream(&url).await.map_err(|e| e.to_string())?;
            if s.preset != preset {
                return Err(format!(
                    "refreshed SoundCloud stream has another format ({} ≠ {preset})",
                    s.preset
                ));
            }
            Ok(s.url)
        })
    });
    Ok(Resolved::Network {
        downloader: downloader()?,
        url: StreamUrl::refreshable(uri, refresher),
        container,
        size: None,
        track_gain: 1.0,
    })
}

/// One HTTP client for every player: a single TLS config and connection pool (keep-alive
/// connections to googlevideo are reused across tracks and players) instead of one per track.
/// It is `rl_youtube::download::shared`, which the audio-head prefetch uses too.
fn downloader() -> Result<Downloader, String> {
    rl_youtube::download::shared().map_err(|e| e.to_string())
}

/// Below this many dB louder than the reference a track is left alone: passthrough costs nothing,
/// and a difference this small is hardly heard.
const NORMALIZE_FROM_DB: f32 = 1.0;
/// At most this much attenuation (protects against a bogus value).
const NORMALIZE_MAX_DB: f32 = 20.0;

/// YouTube's normalization: a track `loudness_db` louder than the reference is turned down by
/// that much; quieter tracks are not boosted (that would clip). Linear gain, 1 = unchanged.
pub(crate) fn normalization_gain(loudness_db: Option<f32>) -> f32 {
    match loudness_db {
        Some(db) if db.is_finite() && db >= NORMALIZE_FROM_DB => {
            10f32.powf(-db.min(NORMALIZE_MAX_DB) / 20.0)
        }
        _ => 1.0,
    }
}

/// Plays a YouTube video; when YouTube gives no audio (for example the server's IP is on the
/// "confirm you're not a bot" block) and SoundCloud is enabled, the same song is searched on
/// SoundCloud and played from there. The original YouTube error is kept when that fails too.
async fn youtube_with_soundcloud_fallback(
    yt: &YouTube,
    sc: Option<&Arc<SoundCloud>>,
    id: String,
    (title, author, duration_ms): (&str, &str, u64),
    normalize: bool,
) -> Result<Resolved, String> {
    let cause = match youtube(yt, id, normalize).await {
        Ok(r) => return Ok(r),
        Err(e) => e,
    };
    let Some(sc) = sc else {
        return Err(cause);
    };
    let t = Instant::now();
    let query = format!("{title} {author}");
    let tracks = match sc.search(query.trim()).await {
        Ok(tracks) => tracks,
        Err(e) => {
            info!(title, author, error = %e, "SoundCloud fallback search failed");
            return Err(cause);
        }
    };
    let Some(pick) = pick_soundcloud(&tracks, duration_ms) else {
        info!(
            title,
            author,
            results = tracks.len(),
            "SoundCloud fallback found no matching track"
        );
        return Err(cause);
    };
    info!(
        title,
        author,
        url = %pick.url,
        duration_ms = pick.duration_ms,
        ms = t.elapsed().as_millis() as u64,
        "SoundCloud fallback after YouTube failed"
    );
    match soundcloud_stream(sc.clone(), pick.url.clone()).await {
        Ok(r) => Ok(r),
        Err(e) => {
            info!(url = %pick.url, error = %e, "SoundCloud fallback stream failed");
            Err(cause)
        }
    }
}

/// First SoundCloud result (of the top five) whose length fits the wanted length within the
/// same tolerance used for Spotify → YouTube matching. `None` when nothing fits, so a cover or
/// a remix of another length is not played in place of the wanted song.
fn pick_soundcloud(tracks: &[SoundCloudTrack], duration_ms: u64) -> Option<&SoundCloudTrack> {
    let mut candidates = tracks.iter().take(5);
    match duration_ms {
        0 => candidates.next(),
        _ => {
            candidates.find(|t| rl_sources::matching::duration_matches(duration_ms, t.duration_ms))
        }
    }
}

async fn youtube(yt: &YouTube, id: String, normalize: bool) -> Result<Resolved, String> {
    let t = Instant::now();
    let s = yt.audio_url(&id).await?;
    if s.live {
        return youtube_live(yt, id, s, t);
    }
    let track_gain = if normalize {
        normalization_gain(s.loudness_db)
    } else {
        1.0
    };
    let container = if s.format.is_webm_opus() {
        Container::Webm
    } else {
        Container::Mp4
    };
    info!(
        id = %id,
        title = %s.track.title,
        author = %s.track.author,
        duration_s = s.track.duration_ms / 1000,
        client = s.client.name(),
        itag = s.format.itag,
        container = ?container,
        loudness_db = s.loudness_db,
        track_gain,
        ms = t.elapsed().as_millis() as u64,
        "YouTube: audio url resolved"
    );
    let downloader = downloader()?.with_user_agent(s.client.user_agent());
    let uri: hyper::Uri = s
        .url
        .parse()
        .map_err(|e| format!("invalid audio url: {e}"))?;
    // If the URL expires (403) the same format of the same video is resolved again and the
    // download continues from the byte where it stopped. If a different format comes back the
    // byte positions do not match → error.
    let itag = s.format.itag;
    let yt2 = yt.clone();
    let refresher: Refresher = Arc::new(move || {
        let (yt, id) = (yt2.clone(), id.clone());
        Box::pin(async move {
            // Always fresh: a prefetched url would be the same (expired) one.
            let s = yt.resolve_audio_url(&id).await?;
            if s.format.itag != itag {
                return Err(format!(
                    "refreshed url has another format (itag {} ≠ {itag})",
                    s.format.itag
                ));
            }
            Ok(s.url)
        })
    });
    Ok(Resolved::Network {
        downloader,
        url: StreamUrl::refreshable(uri, refresher),
        container,
        size: s.format.content_length,
        track_gain,
    })
}

/// A YouTube live stream: its HLS playlist, played like a Twitch stream. When the playlist is
/// refused (it expires after some hours) it is resolved again.
fn youtube_live(
    yt: &YouTube,
    id: String,
    s: rl_youtube::youtube::AudioUrl,
    t: Instant,
) -> Result<Resolved, String> {
    info!(
        id = %id,
        title = %s.track.title,
        author = %s.track.author,
        client = s.client.name(),
        ms = t.elapsed().as_millis() as u64,
        "YouTube: live stream resolved"
    );
    let downloader = downloader()?.with_user_agent(s.client.user_agent());
    let uri: hyper::Uri = s
        .url
        .parse()
        .map_err(|e| format!("invalid live stream url: {e}"))?;
    let yt = yt.clone();
    let refresher: Refresher = Arc::new(move || {
        let (yt, id) = (yt.clone(), id.clone());
        Box::pin(async move {
            let s = yt.resolve_audio_url(&id).await?;
            if !s.live {
                return Err("the live stream is over".into());
            }
            Ok(s.url)
        })
    });
    Ok(Resolved::Network {
        downloader,
        url: StreamUrl::refreshable(uri, refresher),
        container: Container::Live,
        size: None,
        track_gain: 1.0,
    })
}

#[cfg(test)]
mod tests {
    use super::normalization_gain;
    use super::resolve;
    use crate::engine::{InternalSource, Resolved};
    use crate::{PluginAudio, PluginResolver, Shared, TrackSource};
    use std::sync::{Arc, Mutex};

    /// Answers every token with `audio`, recording the tokens it was asked.
    struct FakePlugins {
        audio: String,
        asked: Mutex<Vec<(String, String)>>,
    }

    impl PluginResolver for FakePlugins {
        fn resolve<'a>(
            &'a self,
            plugin: &'a str,
            url: &'a str,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<PluginAudio, String>> + Send + 'a>>
        {
            self.asked
                .lock()
                .unwrap()
                .push((plugin.to_owned(), url.to_owned()));
            let audio = self.audio.clone();
            Box::pin(async move { Ok(PluginAudio::Url(audio)) })
        }
    }

    /// A local server answering every request with the WAV test file.
    async fn wav_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const WAV: &[u8] = include_bytes!("../../rl-media/tests/data/wav-sine.wav");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK
content-type: audio/wav
content-length: {}
connection: close

",
                        WAV.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(WAV).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn shared(http: bool, plugins: Option<Arc<dyn PluginResolver>>) -> Shared {
        let client = rl_youtube::http::Http::new().unwrap();
        let downloader = rl_youtube::download::Downloader::new(rl_youtube::download::Config {
            public_only: false,
            ..Default::default()
        })
        .unwrap();
        Shared::new(rl_youtube::youtube::YouTube::new(client, None), 15)
            .with_http(http.then_some(downloader))
            .with_plugins(plugins)
    }

    fn plugin_track() -> InternalSource {
        InternalSource::External(TrackSource::Plugin {
            plugin: "test".into(),
            url: "https://example.com/track/1".into(),
        })
    }

    /// A plugin track asks its plugin when it starts and plays the audio url it gives through
    /// the HTTP source.
    #[tokio::test]
    async fn plugin_track_is_resolved_when_it_plays() {
        let audio = format!("{}/a.wav", wav_server().await);
        let fake = Arc::new(FakePlugins {
            audio: audio.clone(),
            asked: Mutex::default(),
        });
        let r = resolve(plugin_track(), shared(true, Some(fake.clone())))
            .await
            .unwrap();
        match r {
            Resolved::Network { url, container, .. } => {
                assert_eq!(container, rl_youtube::source::Container::Wav);
                assert_eq!(url.current().to_string(), audio);
            }
            Resolved::Memory(_) => panic!("not a network source"),
        }
        assert_eq!(
            *fake.asked.lock().unwrap(),
            [("test".to_owned(), "https://example.com/track/1".to_owned())]
        );
    }

    #[tokio::test]
    async fn plugin_track_needs_plugins_and_http() {
        let e = resolve(plugin_track(), shared(true, None))
            .await
            .err()
            .unwrap();
        assert!(e.contains("plugins are not loaded"), "{e}");
        let fake = Arc::new(FakePlugins {
            audio: "https://example.com/a.mp3".into(),
            asked: Mutex::default(),
        });
        let e = resolve(plugin_track(), shared(false, Some(fake)))
            .await
            .err()
            .unwrap();
        assert!(e.contains("http = true"), "{e}");
    }

    fn sc_track(url: &str, duration_ms: u64) -> rl_sources::SoundCloudTrack {
        rl_sources::SoundCloudTrack {
            id: url.to_owned(),
            url: url.to_owned(),
            title: "t".into(),
            author: "a".into(),
            duration_ms,
            artwork_url: None,
            isrc: None,
        }
    }

    #[test]
    fn soundcloud_fallback_picks_the_closest_length() {
        let tracks = [
            sc_track("remix", 240_000),
            sc_track("song", 186_000),
            sc_track("short", 30_000),
        ];
        assert_eq!(
            super::pick_soundcloud(&tracks, 186_000).map(|t| t.url.as_str()),
            Some("song")
        );
        assert_eq!(
            super::pick_soundcloud(&tracks, 30_000).map(|t| t.url.as_str()),
            Some("short")
        );
        // Unknown length: the first result.
        assert_eq!(
            super::pick_soundcloud(&tracks, 0).map(|t| t.url.as_str()),
            Some("remix")
        );
        // Nothing close enough: no track, not a cover of another length.
        assert!(super::pick_soundcloud(&tracks, 100_000).is_none());
        assert!(super::pick_soundcloud(&[], 186_000).is_none());
    }

    #[test]
    fn normalization_only_turns_loud_tracks_down() {
        assert_eq!(normalization_gain(None), 1.0);
        assert_eq!(normalization_gain(Some(-6.0)), 1.0);
        assert_eq!(normalization_gain(Some(0.5)), 1.0);
        assert!((normalization_gain(Some(6.0)) - 0.501_187).abs() < 1e-5);
        assert!((normalization_gain(Some(80.0)) - 0.1).abs() < 1e-6);
        assert_eq!(normalization_gain(Some(f32::NAN)), 1.0);
    }
}
