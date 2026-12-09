//! `GET /v4/loadtracks`: resolves the identifier, asks the YouTube source (or Spotify) and
//! produces a Lavalink `LoadResult`. The YouTube source sits behind a trait; tests run offline
//! with a fake source (and a fake transport for Spotify).
//!
//! Spotify (like LavaSrc): `spsearch:` → `search`; track URL → `track`; album / playlist /
//! artist URL → `playlist` (`pluginInfo`: `type, url, artworkUrl, author, totalTracks`).
//! Spotify's own playlists → `error` ("generated playlists"; the bot counts this as
//! `spotify_editoryal`). If Spotify is not configured, `spsearch:` → `empty` and a Spotify URL →
//! `error` (with a clear message; the bot does not send the URL at all when `sourceManagers` lacks
//! `spotify`).
//!
//! SoundCloud (like Lavalink's source): `scsearch:` → `search`; track URL → `track`; set, profile,
//! `/likes` or `/reposts` URL → `playlist` (`pluginInfo` `{}`). Go+ previews are left out of
//! searches and lists; a single one is an `error` that says why. Disabled (the default): all
//! `empty`, as before SoundCloud existed (and as on Lavalink without the source).
//!
//! Bandcamp: track URL → `track`; album URL → `playlist` (`pluginInfo` `{}`); tracks that cannot
//! be streamed are left out. `bcsearch:` is `empty` (Bandcamp's search answers server clients
//! with a bot challenge). Disabled (the default): `empty`.
//!
//! HTTP (like Lavalink's source, `http = true`): any other `http(s)://` url → `track` after
//! probing it (an audio file, or a radio stream with `isStream`); not playable → `error` saying
//! why. Disabled (the default): `empty`. Only public addresses unless allowed.
//!
//! Twitch (like Lavalink's source): a channel URL → `track` (a live stream: `isStream`, not seekable); an offline channel →
//! `error` saying so. Disabled (the default): `empty`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rl_sources::soundcloud::{self, Loaded};
use rl_sources::{
    Bandcamp, BandcampAlbum, BandcampError, MatchQuery, Matcher, SoundCloud, SoundCloudError,
    SoundCloudPlaylist, Spotify, SpotifyError, SpotifyPlaylist, SpotifyTrack, Twitch, TwitchError,
    bandcamp,
};
use rl_youtube::youtube::{Target, Track as YtTrack, YouTube, identify};
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::track::{self, Track};

/// A Spotify URL arrived but Spotify is not enabled.
pub const SPOTIFY_DISABLED: &str = "Spotify is not configured on this RezaletLink (rezaletlink.toml: spotify_client_id / spotify_client_secret)";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A source that fetches track info from YouTube (the real one is `rl_youtube::youtube::YouTube`).
pub trait Source: Send + Sync + 'static {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>>;
    fn music_search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>>;
    fn video<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<YtTrack, String>>;
    fn playlist<'a>(
        &'a self,
        playlist: &'a str,
        video: Option<&'a str>,
    ) -> BoxFuture<'a, Result<rl_youtube::youtube::Playlist, String>>;
    /// A single track is being loaded: it will most likely be played within a second, so its
    /// audio url can be resolved in the background now. Default: nothing.
    fn prefetch(&self, _id: &str) {}
    /// Same for a single track from a metadata source (Spotify, Deezer, Apple Music; all give a
    /// match query in Spotify's shape): match it to YouTube and prefetch that audio url.
    /// Default: nothing.
    fn prefetch_match(&self, _track: &SpotifyTrack) {}
    /// A track that will be played later (the next one of a playlist): like
    /// [`Source::prefetch`], and the first seconds of its audio may be fetched too.
    /// Default: [`Source::prefetch`].
    fn prepare(&self, id: &str) {
        self.prefetch(id);
    }
    /// [`Source::prepare`] for a metadata source's track. Default: [`Source::prefetch_match`].
    fn prepare_match(&self, track: &SpotifyTrack) {
        self.prefetch_match(track);
    }
}

/// The real source: YouTube plus the players' Spotify → YouTube matcher (shared with
/// `rl_player::Shared`, so a prefetched match is what the play command finds).
pub struct YouTubeSource {
    youtube: YouTube,
    matcher: Arc<Matcher>,
    recent: Recent,
}

impl YouTubeSource {
    pub fn new(youtube: YouTube, matcher: Arc<Matcher>) -> Self {
        YouTubeSource {
            youtube,
            matcher,
            recent: Recent::default(),
        }
    }
}

impl Source for YouTubeSource {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>> {
        Box::pin(async move {
            let r = YouTube::search(&self.youtube, query).await;
            if let Ok(t) = &r {
                self.recent.remember(t);
            }
            r
        })
    }
    fn music_search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>> {
        Source::music_search(&self.youtube, query)
    }
    fn video<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<YtTrack, String>> {
        Box::pin(async move {
            if let Some(t) = self.recent.get(id) {
                debug!(id, "video answered from a recent search");
                return Ok(t);
            }
            YouTube::video(&self.youtube, id).await
        })
    }
    fn playlist<'a>(
        &'a self,
        playlist: &'a str,
        video: Option<&'a str>,
    ) -> BoxFuture<'a, Result<rl_youtube::youtube::Playlist, String>> {
        Source::playlist(&self.youtube, playlist, video)
    }
    fn prefetch(&self, id: &str) {
        self.youtube.prefetch_audio_url(id);
    }
    fn prefetch_match(&self, t: &SpotifyTrack) {
        self.match_then(t, false);
    }
    fn prepare(&self, id: &str) {
        self.youtube.prepare_audio(id);
    }
    fn prepare_match(&self, t: &SpotifyTrack) {
        self.match_then(t, true);
    }
}

impl YouTubeSource {
    /// Matches `t` to YouTube in the background, then prefetches (or prepares) that audio url.
    fn match_then(&self, t: &SpotifyTrack, prepare: bool) {
        let yt = self.youtube.clone();
        let query = MatchQuery {
            id: t.id.clone(),
            title: t.title.clone(),
            author: t.author.clone(),
            duration_ms: t.duration_ms,
            isrc: t.isrc.clone(),
        };
        self.matcher
            .prefetch(self.youtube.clone(), query, move |video| {
                if prepare {
                    yt.prepare_audio(video)
                } else {
                    yt.prefetch_audio_url(video)
                }
            });
    }
}

/// Tracks from recent YouTube searches (`ytsearch:`). The bot searches, the user picks a result
/// and the bot loads its url: the search already said what the video is, so the url load is
/// answered from here instead of asking YouTube again (~100 ms). Only plain videos with a
/// duration: a search guesses "live" from a missing duration, so those still ask YouTube. YouTube
/// Music results are not kept: their titles are the song's, not the video's.
///
/// The price: a search does not say whether a video can be played, so a result that cannot
/// (age-restricted, members-only, removed since) loads as a track and fails when it starts,
/// instead of failing the load. The play path reports it like any other unplayable track.
#[derive(Default)]
pub(crate) struct Recent {
    tracks: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, YtTrack)>>,
}

impl Recent {
    const TTL: std::time::Duration = std::time::Duration::from_secs(600);
    const CAPACITY: usize = 4096;

    pub(crate) fn remember(&self, tracks: &[YtTrack]) {
        let now = std::time::Instant::now();
        let mut m = self.tracks.lock().unwrap();
        for t in tracks.iter().filter(|t| !t.live && t.duration_ms > 0) {
            if m.len() >= Self::CAPACITY && !m.contains_key(&t.id) {
                m.retain(|_, (at, _)| now.duration_since(*at) < Self::TTL);
                if m.len() >= Self::CAPACITY {
                    let oldest = m
                        .iter()
                        .min_by_key(|(_, (at, _))| *at)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        m.remove(&k);
                    }
                }
            }
            m.insert(t.id.clone(), (now, t.clone()));
        }
    }

    pub(crate) fn get(&self, id: &str) -> Option<YtTrack> {
        let m = self.tracks.lock().unwrap();
        m.get(id)
            .filter(|(at, _)| at.elapsed() < Self::TTL)
            .map(|(_, t)| t.clone())
    }
}

impl Source for YouTube {
    fn search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>> {
        Box::pin(YouTube::search(self, query))
    }
    fn music_search<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Result<Vec<YtTrack>, String>> {
        Box::pin(YouTube::music_search(self, query))
    }
    fn video<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<YtTrack, String>> {
        Box::pin(YouTube::video(self, id))
    }
    fn prefetch(&self, id: &str) {
        self.prefetch_audio_url(id);
    }
    fn prepare(&self, id: &str) {
        self.prepare_audio(id);
    }
    fn playlist<'a>(
        &'a self,
        playlist: &'a str,
        video: Option<&'a str>,
    ) -> BoxFuture<'a, Result<rl_youtube::youtube::Playlist, String>> {
        Box::pin(YouTube::playlist(self, playlist, video))
    }
}

/// A `playlist` load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
    /// Index of the track selected with `v=` in the URL.
    pub selected: Option<usize>,
    /// Lavalink `pluginInfo` (YouTube: `{}`; Spotify: LavaSrc fields).
    pub plugin_info: Value,
}

impl From<rl_youtube::youtube::Playlist> for Playlist {
    fn from(l: rl_youtube::youtube::Playlist) -> Self {
        Playlist {
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: l.selected,
            plugin_info: json!({}),
        }
    }
}

impl From<SpotifyPlaylist> for Playlist {
    fn from(l: SpotifyPlaylist) -> Self {
        Playlist {
            plugin_info: json!({
                "type": l.kind.name(),
                "url": l.url,
                "artworkUrl": l.artwork_url,
                "author": l.author,
                "totalTracks": l.total,
            }),
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: None,
        }
    }
}

impl From<rl_sources::DeezerPlaylist> for Playlist {
    fn from(l: rl_sources::DeezerPlaylist) -> Self {
        Playlist {
            plugin_info: json!({
                "type": l.kind.name(),
                "url": l.url,
                "artworkUrl": l.artwork_url,
                "author": l.author,
                "totalTracks": l.total,
            }),
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: None,
        }
    }
}

impl From<rl_sources::AppleList> for Playlist {
    fn from(l: rl_sources::AppleList) -> Self {
        Playlist {
            plugin_info: json!({
                "type": l.kind.name(),
                "url": l.url,
                "artworkUrl": l.artwork_url,
                "author": l.author,
                "totalTracks": l.total,
            }),
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: None,
        }
    }
}

impl From<BandcampAlbum> for Playlist {
    fn from(l: BandcampAlbum) -> Self {
        Playlist {
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: None,
            plugin_info: json!({}),
        }
    }
}

impl From<SoundCloudPlaylist> for Playlist {
    fn from(l: SoundCloudPlaylist) -> Self {
        Playlist {
            name: l.name,
            tracks: l.tracks.into_iter().map(Track::from).collect(),
            selected: None,
            plugin_info: json!({}),
        }
    }
}

/// Counterpart of Lavalink's `loadType`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadResult {
    Track(Track),
    Search(Vec<Track>),
    Playlist(Playlist),
    Empty,
    Error(String),
}

impl LoadResult {
    /// Lavalink's `loadType`.
    pub fn load_type(&self) -> &'static str {
        match self {
            LoadResult::Track(_) => "track",
            LoadResult::Search(_) => "search",
            LoadResult::Playlist(_) => "playlist",
            LoadResult::Empty => "empty",
            LoadResult::Error(_) => "error",
        }
    }

    /// Lavalink v4 `LoadResult` JSON, the tracks' codes in the given format.
    pub fn json(&self, encoding: track::TrackEncoding) -> Value {
        let object = |p: &Track| track::load_object(p, encoding);
        match self {
            LoadResult::Track(p) => json!({"loadType": "track", "data": object(p)}),
            LoadResult::Search(v) => json!({
                "loadType": "search",
                "data": v.iter().map(object).collect::<Vec<_>>(),
            }),
            LoadResult::Playlist(l) => json!({
                "loadType": "playlist",
                "data": {
                    "info": {
                        "name": l.name,
                        "selectedTrack": l.selected.map_or(-1, |s| s as i64),
                    },
                    "pluginInfo": l.plugin_info,
                    "tracks": l.tracks.iter().map(object).collect::<Vec<_>>(),
                },
            }),
            LoadResult::Empty => json!({"loadType": "empty", "data": {}}),
            LoadResult::Error(m) => json!({
                "loadType": "error",
                "data": {"message": m, "severity": "common", "cause": m},
            }),
        }
    }
}

/// Loads the identifier: `ytsearch:`, `ytmsearch:`, a YouTube video/playlist/mix URL, a bare
/// 11-character video id; `spsearch:` and Spotify URLs (if `spotify` is given).
/// Unrecognized ones give `Empty`.
pub async fn load(source: &dyn Source, spotify: Option<&Spotify>, identifier: &str) -> LoadResult {
    let sources = Sources {
        spotify,
        ..Sources::default()
    };
    load_all(source, &sources, identifier).await
}

/// Source plugins (the `plugins` build): identifiers with their prefixes go to them first.
pub trait PluginSource: Send + Sync + 'static {
    /// The plugins' names (for `sourceManagers`).
    fn names(&self) -> Vec<String>;
    /// Whether a plugin answers `identifier`.
    fn claims(&self, identifier: &str) -> bool;
    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, PluginAnswer>;
    /// Whether a plugin finds lyrics (interface 1.1 `lyrics`).
    fn has_lyrics(&self) -> bool {
        false
    }
    /// Lyrics of `track` from the plugins that find lyrics, the first that has some; `skip`: a
    /// plugin not to ask (`skipTrackSource`).
    fn lyrics<'a>(
        &'a self,
        _track: &'a Track,
        _skip: Option<&'a str>,
    ) -> BoxFuture<'a, Option<crate::lyrics::Found>> {
        Box::pin(async { None })
    }
}

/// What a source plugin answered.
#[derive(Debug)]
pub enum PluginAnswer {
    Loaded(LoadResult),
    /// Load this identifier with RezaletLink's own sources (plugins are not asked again).
    Redirect(String),
}

impl std::fmt::Debug for dyn PluginSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PluginSource").field(&self.names()).finish()
    }
}

/// The optional sources a load may go to; `None`: that source is off.
#[derive(Default, Clone, Copy)]
pub struct Sources<'a> {
    pub spotify: Option<&'a Spotify>,
    pub soundcloud: Option<&'a SoundCloud>,
    pub bandcamp: Option<&'a Bandcamp>,
    pub twitch: Option<&'a Twitch>,
    pub deezer: Option<&'a rl_sources::Deezer>,
    pub apple_music: Option<&'a rl_sources::AppleMusic>,
    pub http: Option<&'a rl_youtube::download::Downloader>,
    /// Local files ([`rl_youtube::download::Downloader::local`]).
    pub local: Option<&'a rl_youtube::download::Downloader>,
    pub plugins: Option<&'a dyn PluginSource>,
}

/// [`load`], plus every switched-on source in `sources`. A link that loads nothing is tried once
/// more without the punctuation a copy from a message drags along at its end (`…v=id)`,
/// `…/track/id.`): the link as given always goes first, so one that really ends that way works.
pub async fn load_all(source: &dyn Source, sources: &Sources<'_>, identifier: &str) -> LoadResult {
    let identifier = identifier.trim();
    let r = load_exact(source, sources, identifier).await;
    if matches!(r, LoadResult::Empty | LoadResult::Error(_))
        && let Some(trimmed) = without_trailing_punctuation(identifier)
    {
        let second = load_exact(source, sources, trimmed).await;
        if !matches!(second, LoadResult::Empty | LoadResult::Error(_)) {
            debug!(trimmed, "loaded the link without its trailing punctuation");
            return second;
        }
    }
    r
}

/// An `http(s)://` link without the punctuation at its end (`)`, `]`, `>`, `,`, `.`, `!`, `?`,
/// quotes...); `None` if it has none or is not a link.
fn without_trailing_punctuation(identifier: &str) -> Option<&str> {
    let lower = identifier.get(..8)?.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return None;
    }
    let trimmed = identifier.trim_end_matches([
        ')', ']', '}', '>', ',', '.', ';', ':', '!', '?', '\'', '"', '`', '»', '”', '’', '*',
    ]);
    (trimmed.len() < identifier.len() && trimmed.len() > "https://".len()).then_some(trimmed)
}

/// [`load_all`] for exactly this identifier.
async fn load_exact(source: &dyn Source, sources: &Sources<'_>, identifier: &str) -> LoadResult {
    let Sources {
        spotify,
        soundcloud,
        bandcamp,
        twitch,
        deezer,
        apple_music,
        http,
        local,
        plugins,
    } = *sources;
    let identifier = identifier.trim();
    // A file path: Lavalink's `local` source, if a folder is configured (otherwise the
    // identifier goes where it went before).
    if let Some(d) = local.filter(|_| crate::track::is_local_path(identifier)) {
        let url = rl_youtube::download::file_url(std::path::Path::new(identifier));
        return match rl_youtube::direct::probe(d, &url).await {
            Ok(p) => LoadResult::Track(crate::track::Track::local(identifier, p)),
            Err(e) => LoadResult::Error(e),
        };
    }
    if let Some(p) = plugins.filter(|p| p.claims(identifier)) {
        return match p.load(identifier).await {
            PluginAnswer::Loaded(r) => r,
            PluginAnswer::Redirect(to) => {
                let without = Sources {
                    plugins: None,
                    ..*sources
                };
                Box::pin(load_all(source, &without, &to)).await
            }
        };
    }
    if let Some(u) = rl_sources::twitch::identify(identifier) {
        let Some(tw) = twitch else {
            return LoadResult::Empty;
        };
        return match tw.load(&u).await {
            Ok(s) => LoadResult::Track(s.into()),
            Err(TwitchError::NotFound) => LoadResult::Empty,
            Err(e) => {
                if !matches!(e, TwitchError::Offline(_)) {
                    warn!("Twitch failed to load: {e}");
                }
                LoadResult::Error(e.to_string())
            }
        };
    }
    if let Some(t) = bandcamp::identify(identifier) {
        return load_bandcamp(bandcamp, t).await;
    }
    if let Some(t) = soundcloud::identify(identifier) {
        return load_soundcloud(soundcloud, t).await;
    }
    if let Some(t) = rl_sources::deezer::identify(identifier) {
        return load_deezer(source, deezer, t).await;
    }
    if let Some(t) = rl_sources::applemusic::identify(identifier) {
        return load_apple_music(source, apple_music, t).await;
    }
    if let Some(t) = rl_sources::identify(identifier) {
        return load_spotify(source, spotify, t).await;
    }
    let search = |s: Result<Vec<YtTrack>, String>| match s {
        Ok(v) if v.is_empty() => LoadResult::Empty,
        Ok(v) => LoadResult::Search(v.into_iter().map(Track::from).collect()),
        Err(e) => LoadResult::Error(e),
    };
    if let Some(q) = identifier.strip_prefix("ytsearch:") {
        return if q.trim().is_empty() {
            LoadResult::Empty
        } else {
            search(source.search(q.trim()).await)
        };
    }
    if let Some(q) = identifier.strip_prefix("ytmsearch:") {
        return if q.trim().is_empty() {
            LoadResult::Empty
        } else {
            search(source.music_search(q.trim()).await)
        };
    }
    let video = |k: Result<YtTrack, String>| match k {
        Ok(p) => LoadResult::Track(p.into()),
        Err(e) => LoadResult::Error(e),
    };
    // Any other web link: plain HTTP audio, if enabled (YouTube links are matched above/below).
    if http_link(identifier) && identify(identifier).is_none() {
        let Some(d) = http else {
            return LoadResult::Empty;
        };
        return match rl_youtube::direct::probe(d, identifier).await {
            Ok(p) => LoadResult::Track(p.into()),
            Err(e) => LoadResult::Error(e),
        };
    }
    match identify(identifier) {
        Some(Target::Video(k)) => {
            // Started before the info request: both run in parallel. Not done for search
            // results: the bot searches on every autocomplete keystroke.
            source.prefetch(&k);
            video(source.video(&k).await)
        }
        Some(Target::Playlist { playlist, video: v }) => {
            match source.playlist(&playlist, v.as_deref()).await {
                Ok(l) => LoadResult::Playlist(l.into()),
                // If the playlist does not open, the video in the URL can still be played.
                Err(e) => match v {
                    Some(v) => {
                        tracing::info!(playlist, "playlist failed to load, video only: {e}");
                        video(source.video(&v).await)
                    }
                    None => LoadResult::Error(e),
                },
            }
        }
        None if track::is_valid_id(identifier) => {
            source.prefetch(identifier);
            video(source.video(identifier).await)
        }
        None => LoadResult::Empty,
    }
}

/// A metadata source's error: not found is no result, anything else is logged and returned.
fn provider_error(name: &str, not_found: bool, e: impl std::fmt::Display) -> LoadResult {
    if not_found {
        return LoadResult::Empty;
    }
    warn!("{name} failed to load: {e}");
    LoadResult::Error(e.to_string())
}

/// Search results; none is `Empty`.
fn search_result<T: Into<Track>, E>(
    r: Result<Vec<T>, E>,
    error: impl FnOnce(E) -> LoadResult,
) -> LoadResult {
    match r {
        Ok(v) if v.is_empty() => LoadResult::Empty,
        Ok(v) => LoadResult::Search(v.into_iter().map(Into::into).collect()),
        Err(e) => error(e),
    }
}

/// An album, playlist or artist; one with no tracks is `Empty`.
fn list_result<L: Into<Playlist>, E>(
    r: Result<L, E>,
    error: impl FnOnce(E) -> LoadResult,
) -> LoadResult {
    match r.map(Into::into) {
        Ok(l) if l.tracks.is_empty() => LoadResult::Empty,
        Ok(l) => LoadResult::Playlist(l),
        Err(e) => error(e),
    }
}

/// A single track from a metadata source: it is about to be played, so it is matched to YouTube
/// now (with the same query as when playing).
fn played_soon(source: &dyn Source, query: &SpotifyTrack, track: impl Into<Track>) -> LoadResult {
    source.prefetch_match(query);
    LoadResult::Track(track.into())
}

/// A Spotify identifier (LavaSrc behaviour; see the module docs).
async fn load_spotify(
    source: &dyn Source,
    spotify: Option<&Spotify>,
    t: rl_sources::Target,
) -> LoadResult {
    use rl_sources::Target as T;
    let Some(s) = spotify else {
        return if t.is_url() {
            LoadResult::Error(SPOTIFY_DISABLED.into())
        } else {
            LoadResult::Empty
        };
    };
    let error = |e: SpotifyError| provider_error("Spotify", matches!(e, SpotifyError::NotFound), e);
    let playlist = |r: Result<SpotifyPlaylist, SpotifyError>| match r {
        Ok(l) if l.tracks.is_empty() && l.total > 0 => {
            warn!(name = %l.name, total = l.total, "Spotify returned no tracks");
            LoadResult::Error(format!(
                "Spotify did not return the track list for this {} (it reported {} tracks)",
                l.kind.name(),
                l.total
            ))
        }
        r => list_result(r, error),
    };
    match t {
        T::Search(q) if q.is_empty() => LoadResult::Empty,
        T::Search(q) => search_result(s.search(&q).await, error),
        // Only single tracks (not albums, playlists or searches) are about to be played.
        T::Track(k) => match s.track(&k).await {
            Ok(p) => {
                source.prefetch_match(&p);
                LoadResult::Track(p.into())
            }
            Err(e) => error(e),
        },
        T::Album(k) => playlist(s.album(&k).await),
        T::Playlist(k) => playlist(s.playlist(&k).await),
        T::Artist(k) => playlist(s.artist(&k).await),
        T::Unsupported => LoadResult::Empty,
    }
}

/// A Deezer identifier: metadata from Deezer's public API, played through YouTube.
async fn load_deezer(
    source: &dyn Source,
    deezer: Option<&rl_sources::Deezer>,
    t: rl_sources::deezer::Target,
) -> LoadResult {
    use rl_sources::deezer::Target as T;
    use rl_sources::{DeezerError, DeezerPlaylist};
    let Some(d) = deezer else {
        return LoadResult::Empty;
    };
    let error = |e: DeezerError| provider_error("Deezer", matches!(e, DeezerError::NotFound), e);
    let playlist = |r: Result<DeezerPlaylist, DeezerError>| list_result(r, error);
    let single = |r: Result<rl_sources::DeezerTrack, DeezerError>| match r {
        Ok(p) => played_soon(source, &p.match_query(), p),
        Err(e) => error(e),
    };
    let t = match t {
        T::Short(u) => match d.resolve_short(&u).await {
            Ok(t) => t,
            Err(e) => return error(e),
        },
        t => t,
    };
    match t {
        T::Search(q) if q.is_empty() => LoadResult::Empty,
        T::Search(q) => search_result(d.search(&q).await, error),
        T::Isrc(i) => single(d.track_by_isrc(&i).await),
        T::Track(k) => single(d.track(&k).await),
        T::Album(k) => playlist(d.album(&k).await),
        T::Playlist(k) => playlist(d.playlist(&k).await),
        T::Artist(k) => playlist(d.artist(&k).await),
        T::Short(_) => LoadResult::Empty,
    }
}

/// An Apple Music identifier: metadata from the iTunes API, played through YouTube.
async fn load_apple_music(
    source: &dyn Source,
    apple: Option<&rl_sources::AppleMusic>,
    t: rl_sources::applemusic::Target,
) -> LoadResult {
    use rl_sources::applemusic::Target as T;
    use rl_sources::{AppleError, AppleList};
    let Some(a) = apple else {
        return LoadResult::Empty;
    };
    let error = |e: AppleError| match e {
        // Not a failure of the service: an answer for the user, not logged.
        AppleError::Playlist => LoadResult::Error(e.to_string()),
        e => provider_error("Apple Music", matches!(e, AppleError::NotFound), e),
    };
    let list = |r: Result<AppleList, AppleError>| list_result(r, error);
    match t {
        T::Search(q) if q.is_empty() => LoadResult::Empty,
        T::Search(q) => search_result(a.search(&q).await, error),
        T::Song { id, country } => match a.song(&id, &country).await {
            Ok(p) => played_soon(source, &p.match_query(), p),
            Err(e) => error(e),
        },
        T::Album { id, country } => list(a.album(&id, &country).await),
        T::Artist { id, country } => list(a.artist(&id, &country).await),
        T::Playlist => error(AppleError::Playlist),
    }
}

/// The source an identifier goes to (a `sourceName`; `youtube` for searches, YouTube links and
/// anything not recognized), for the per-source counters.
/// An `http(s)://` link that no other source claims.
fn http_link(identifier: &str) -> bool {
    identifier.starts_with("http://") || identifier.starts_with("https://")
}

pub fn source_of(identifier: &str) -> &'static str {
    let identifier = identifier.trim();
    if crate::track::is_local_path(identifier) {
        "local"
    } else if rl_sources::twitch::identify(identifier).is_some() {
        "twitch"
    } else if bandcamp::identify(identifier).is_some() {
        "bandcamp"
    } else if soundcloud::identify(identifier).is_some() {
        "soundcloud"
    } else if rl_sources::deezer::identify(identifier).is_some() {
        "deezer"
    } else if rl_sources::applemusic::identify(identifier).is_some() {
        "applemusic"
    } else if rl_sources::identify(identifier).is_some() {
        "spotify"
    } else if http_link(identifier) && identify(identifier).is_none() {
        "http"
    } else {
        "youtube"
    }
}

/// A Bandcamp identifier (see the module docs).
async fn load_bandcamp(bandcamp: Option<&Bandcamp>, t: bandcamp::Target) -> LoadResult {
    let (Some(b), bandcamp::Target::Url(u)) = (bandcamp, t) else {
        return LoadResult::Empty;
    };
    match b.load(&u).await {
        Ok(bandcamp::Loaded::Track(p)) => LoadResult::Track(p.into()),
        Ok(bandcamp::Loaded::Album(l)) if l.tracks.is_empty() && l.total > 0 => {
            LoadResult::Error(format!(
                "none of the {} tracks on this Bandcamp album can be streamed",
                l.total
            ))
        }
        Ok(bandcamp::Loaded::Album(l)) if l.tracks.is_empty() => LoadResult::Empty,
        Ok(bandcamp::Loaded::Album(l)) => LoadResult::Playlist(l.into()),
        Err(BandcampError::NotFound) => LoadResult::Empty,
        Err(e) => {
            warn!("Bandcamp failed to load: {e}");
            LoadResult::Error(e.to_string())
        }
    }
}

/// A SoundCloud identifier (see the module docs).
async fn load_soundcloud(soundcloud: Option<&SoundCloud>, t: soundcloud::Target) -> LoadResult {
    use soundcloud::Target as T;
    let Some(s) = soundcloud else {
        return LoadResult::Empty;
    };
    let error = |e: SoundCloudError| {
        provider_error("SoundCloud", matches!(e, SoundCloudError::NotFound), e)
    };
    match t {
        T::Search(q) if q.is_empty() => LoadResult::Empty,
        T::Search(q) => search_result(s.search(&q).await, error),
        T::Url(u) => match s.load(&u).await {
            Ok(Loaded::Track(p)) => LoadResult::Track(p.into()),
            Ok(Loaded::Playlist(l)) if l.tracks.is_empty() && l.total > 0 => {
                LoadResult::Error(format!(
                    "none of the {} tracks in this SoundCloud set can be played \
                     (Go+ previews or MP3 only)",
                    l.total
                ))
            }
            Ok(Loaded::Playlist(l)) if l.tracks.is_empty() => LoadResult::Empty,
            Ok(Loaded::Playlist(l)) => LoadResult::Playlist(l.into()),
            Err(e) => error(e),
        },
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;
    use crate::fake::FakeSource;

    #[test]
    fn recent_search_results_answer_plain_videos_only() {
        let r = Recent::default();
        let mut song = FakeSource::track("dQw4w9WgXcQ", "Song");
        song.duration_ms = 212_000;
        song.live = false;
        let mut live = FakeSource::track("aaaaaaaaaaa", "Live");
        live.live = true;
        let mut no_length = FakeSource::track("bbbbbbbbbbb", "?");
        no_length.duration_ms = 0;
        no_length.live = false;
        r.remember(&[song.clone(), live, no_length]);
        assert_eq!(r.get("dQw4w9WgXcQ"), Some(song));
        assert_eq!(r.get("aaaaaaaaaaa"), None);
        assert_eq!(r.get("bbbbbbbbbbb"), None);
        assert_eq!(r.get("ccccccccccc"), None);
    }

    #[test]
    fn recent_search_results_stay_bounded() {
        let r = Recent::default();
        let many: Vec<YtTrack> = (0..Recent::CAPACITY + 10)
            .map(|i| {
                let mut t = FakeSource::track(&format!("{i:011}"), "x");
                t.duration_ms = 1000;
                t.live = false;
                t
            })
            .collect();
        r.remember(&many);
        assert_eq!(r.tracks.lock().unwrap().len(), Recent::CAPACITY);
        assert!(r.get(&format!("{:011}", Recent::CAPACITY + 9)).is_some());
    }

    #[tokio::test]
    async fn only_single_track_loads_prefetch() {
        let s = FakeSource::new(vec![FakeSource::track("dQw4w9WgXcQ", "Song")]);
        load(&s, None, "ytsearch:song").await;
        load(&s, None, "ytmsearch:song").await;
        assert!(
            s.prefetched.lock().unwrap().is_empty(),
            "searches do not prefetch"
        );
        load(&s, None, "https://www.youtube.com/watch?v=dQw4w9WgXcQ").await;
        load(&s, None, "dQw4w9WgXcQ").await;
        assert_eq!(
            *s.prefetched.lock().unwrap(),
            vec!["dQw4w9WgXcQ".to_owned(), "dQw4w9WgXcQ".to_owned()]
        );
    }
    #[tokio::test]
    async fn only_single_spotify_tracks_prefetch() {
        use rl_sources::spotify::{API, TOKEN_URL};
        let t = std::sync::Arc::new(rl_sources::fake::FakeTransport::new());
        t.add(
            TOKEN_URL,
            200,
            include_str!("../../rl-sources/tests/data/token.json"),
        );
        t.add(
            &format!("{API}/tracks/4PTG3Z6ehGkBFwjybzWkR8"),
            200,
            include_str!("../../rl-sources/tests/data/track.json"),
        );
        t.add(
            &format!("{API}/albums/6eUW0wxWtzkFdaEFsTJto6"),
            200,
            include_str!("../../rl-sources/tests/data/album.json"),
        );
        t.add(
            &format!("{API}/search?"),
            200,
            include_str!("../../rl-sources/tests/data/search.json"),
        );
        let sp = Spotify::new(t, "client", "secret", "TR");
        let s = FakeSource::new(vec![]);
        load(&s, Some(&sp), "spsearch:never gonna").await;
        load(
            &s,
            Some(&sp),
            "https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6",
        )
        .await;
        assert!(s.prefetched.lock().unwrap().is_empty());
        let r = load(
            &s,
            Some(&sp),
            "https://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8",
        )
        .await;
        assert!(matches!(r, LoadResult::Track(_)));
        assert_eq!(
            *s.prefetched.lock().unwrap(),
            vec!["spotify:4PTG3Z6ehGkBFwjybzWkR8".to_owned()]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::without_trailing_punctuation as t;

    #[test]
    fn trailing_punctuation_of_links() {
        assert_eq!(
            t("https://youtu.be/abcdefghijk)"),
            Some("https://youtu.be/abcdefghijk")
        );
        assert_eq!(
            t("https://open.spotify.com/track/x\u{201d}."),
            Some("https://open.spotify.com/track/x")
        );
        assert_eq!(t("HTTP://example.com/a]"), Some("HTTP://example.com/a"));
        assert_eq!(t("https://youtu.be/abcdefghijk"), None);
        assert_eq!(t("ytsearch:hello!"), None);
        assert_eq!(t("https://)))"), None);
        assert_eq!(t("http:/"), None);
    }
}
