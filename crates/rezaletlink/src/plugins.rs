//! `plugins_dir`: source plugins (WebAssembly components, `crates/rl-plugins`). Only the build
//! with the `plugins` feature runs them; the default build says so and ignores the key.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// `plugin.<name>.<key>` settings: plugin name → key → value.
pub type PluginSettings = HashMap<String, HashMap<String, String>>;

/// Whether this build runs plugins.
pub const BUILT_IN: bool = cfg!(feature = "plugins");

/// The `plugin.<name>.<key>` entries of the config file (other keys are left out); an error
/// for a `plugin.` key that is not of that form.
pub fn settings(h: &HashMap<String, String>) -> Result<PluginSettings, String> {
    let mut out = PluginSettings::new();
    for (k, v) in h {
        let Some(rest) = k.strip_prefix("plugin.") else {
            continue;
        };
        match rest.split_once('.') {
            Some((name, key)) if !name.is_empty() && !key.is_empty() => {
                out.entry(name.to_owned())
                    .or_default()
                    .insert(key.to_owned(), v.clone());
            }
            _ => {
                return Err(format!(
                    "{k}: plugin settings are written plugin.<name>.<key>"
                ));
            }
        }
    }
    Ok(out)
}

/// What `doctor` reports: the loaded plugins (name, what they do) and the files that failed.
pub struct Inspection {
    pub loaded: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
}

/// The loaded plugins, for the API (loads, lyrics) and for the players (play-time resolving).
#[derive(Default)]
pub struct Started {
    pub source: Option<Arc<dyn rl_api::PluginSource>>,
    pub resolver: Option<Arc<dyn rl_player::PluginResolver>>,
}

/// The plugins in `dir`. `allow_private`: whether their HTTP requests may reach private
/// addresses (`http_allow_private`).
#[cfg(feature = "plugins")]
pub async fn start(
    dir: &Path,
    allow_private: bool,
    settings: PluginSettings,
) -> anyhow::Result<Started> {
    let configured: Vec<String> = settings.keys().cloned().collect();
    let plugins = open(dir, allow_private, settings).await?;
    let names = plugins.names();
    // A misspelt plugin name in the settings would be silently unused.
    for name in configured.iter().filter(|n| !names.contains(n)) {
        tracing::warn!(plugin = %name, "plugin.{name}.* is set, but no plugin of that name was loaded");
    }
    if names.is_empty() {
        tracing::warn!(dir = %dir.display(), "no plugin was loaded");
        return Ok(Started::default());
    }
    let adapter = Arc::new(Adapter(plugins));
    Ok(Started {
        resolver: adapter
            .0
            .list()
            .iter()
            .any(|p| p.resolves)
            .then(|| adapter.clone() as Arc<dyn rl_player::PluginResolver>),
        source: Some(adapter),
    })
}

#[cfg(feature = "plugins")]
async fn open(
    dir: &Path,
    allow_private: bool,
    settings: PluginSettings,
) -> anyhow::Result<rl_plugins::Plugins> {
    rl_plugins::Plugins::load_dir(
        dir,
        rl_plugins::Options {
            allow_private,
            user_agent: concat!("RezaletLink/", env!("CARGO_PKG_VERSION")).into(),
            settings,
        },
    )
    .await
}

/// Loads the plugins in `dir` only to report on them.
#[cfg(feature = "plugins")]
pub async fn inspect(
    dir: &Path,
    allow_private: bool,
    settings: PluginSettings,
) -> anyhow::Result<Inspection> {
    let p = open(dir, allow_private, settings).await?;
    Ok(Inspection {
        loaded: p
            .list()
            .into_iter()
            .map(|i| {
                let mut what = Vec::new();
                if !i.prefixes.is_empty() {
                    what.push(i.prefixes.join(" "));
                }
                if i.resolves {
                    what.push("resolves tracks when they play".to_owned());
                }
                if i.lyrics {
                    what.push("lyrics".to_owned());
                }
                (i.name, what.join("; "))
            })
            .collect(),
        failed: p
            .failed()
            .iter()
            .map(|(f, e)| (f.display().to_string(), e.clone()))
            .collect(),
    })
}

#[cfg(not(feature = "plugins"))]
pub async fn start(
    dir: &Path,
    _allow_private: bool,
    _settings: PluginSettings,
) -> anyhow::Result<Started> {
    tracing::warn!(
        dir = %dir.display(),
        "plugins_dir is set, but this build has no plugin support (use the release with \"plugins\" in its name, or build with --features plugins); ignored"
    );
    Ok(Started::default())
}

#[cfg(not(feature = "plugins"))]
pub async fn inspect(
    _dir: &Path,
    _allow_private: bool,
    _settings: PluginSettings,
) -> anyhow::Result<Inspection> {
    anyhow::bail!("this build has no plugin support")
}

#[cfg(feature = "plugins")]
struct Adapter(rl_plugins::Plugins);

#[cfg(feature = "plugins")]
impl rl_api::PluginSource for Adapter {
    /// For `sourceManagers`: plugins with prefixes (a lyrics-only plugin is not a source).
    fn names(&self) -> Vec<String> {
        self.0
            .list()
            .into_iter()
            .filter(|p| !p.prefixes.is_empty())
            .map(|p| p.name)
            .collect()
    }

    fn claims(&self, identifier: &str) -> bool {
        self.0.claims(identifier).is_some()
    }

    fn load<'a>(
        &'a self,
        identifier: &'a str,
    ) -> rl_api::loader::BoxFuture<'a, rl_api::PluginAnswer> {
        Box::pin(async move {
            use rl_api::{LoadResult, PluginAnswer};
            use rl_plugins::PluginLoad;
            let Some(i) = self.0.claims(identifier) else {
                return PluginAnswer::Loaded(LoadResult::Empty);
            };
            // A plugin that resolves at play time: its url tracks are its own.
            let info = self.0.info(i);
            let resolver = info.resolves.then(|| info.name.clone());
            let track = |t| track(t, resolver.as_deref());
            PluginAnswer::Loaded(match self.0.load(i, identifier).await {
                PluginLoad::Track(t) => LoadResult::Track(track(t)),
                PluginLoad::Playlist {
                    name,
                    tracks,
                    selected,
                } => LoadResult::Playlist(rl_api::Playlist {
                    name,
                    tracks: tracks.into_iter().map(track).collect(),
                    selected,
                    plugin_info: serde_json::json!({}),
                }),
                PluginLoad::Search(v) => LoadResult::Search(v.into_iter().map(track).collect()),
                PluginLoad::Redirect(to) => return PluginAnswer::Redirect(to),
                PluginLoad::Empty => LoadResult::Empty,
                PluginLoad::Error(e) => LoadResult::Error(e),
            })
        })
    }

    fn has_lyrics(&self) -> bool {
        self.0.has_lyrics()
    }

    fn lyrics<'a>(
        &'a self,
        track: &'a rl_api::track::Track,
        skip: Option<&'a str>,
    ) -> rl_api::loader::BoxFuture<'a, Option<rl_api::lyrics::Found>> {
        Box::pin(async move {
            let query = rl_plugins::LyricsQuery {
                title: track.title.clone(),
                author: track.author.clone(),
                length_ms: track.duration_ms,
                source_name: track.source_name().to_owned(),
                identifier: track.id.clone(),
                page_url: Some(track.url()).filter(|u| !u.is_empty()),
                isrc: track.isrc.clone(),
            };
            let l = self.0.lyrics(&query, skip).await?;
            Some(rl_api::lyrics::Found {
                source_name: l.plugin,
                provider: l.provider,
                lyrics: rl_sources::Lyrics {
                    text: l.text,
                    lines: l
                        .lines
                        .into_iter()
                        .map(|x| rl_sources::LyricsLine {
                            timestamp_ms: x.timestamp_ms,
                            duration_ms: (x.duration_ms > 0).then_some(x.duration_ms),
                            line: x.text,
                        })
                        .collect(),
                },
            })
        })
    }
}

#[cfg(feature = "plugins")]
impl rl_player::PluginResolver for Adapter {
    fn resolve<'a>(
        &'a self,
        plugin: &'a str,
        url: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<rl_player::PluginAudio, String>> + Send + 'a>>
    {
        Box::pin(async move {
            Ok(match self.0.resolve(plugin, url).await? {
                rl_plugins::PluginAudio::Url(u) => rl_player::PluginAudio::Url(u),
                rl_plugins::PluginAudio::YouTube(id) => rl_player::PluginAudio::YouTube(id),
            })
        })
    }
}

/// A plugin track as a RezaletLink track: an url is an HTTP track (played by the HTTP source),
/// or, from a plugin that resolves at play time (`resolver`), that plugin's own track (the url
/// is its token); a YouTube id is a YouTube track.
#[cfg(feature = "plugins")]
fn track(t: rl_plugins::PluginTrack, resolver: Option<&str>) -> rl_api::track::Track {
    use rl_api::track::SourceName;
    let (source, id, link) = match t.audio {
        rl_plugins::PluginAudio::Url(u) => match resolver {
            Some(plugin) => (SourceName::Plugin, format!("{plugin}:{u}"), u),
            None => (SourceName::Http, u.clone(), u),
        },
        rl_plugins::PluginAudio::YouTube(id) => (
            SourceName::YouTube,
            id.clone(),
            format!("https://www.youtube.com/watch?v={id}"),
        ),
    };
    rl_api::track::Track {
        source,
        id,
        title: t.title,
        author: t.author,
        duration_ms: t.length_ms,
        live: t.is_stream,
        artwork_url: t.artwork_url,
        isrc: t.isrc,
        uri: Some(t.page_url.unwrap_or(link)),
        container: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_settings() {
        let mut h = HashMap::new();
        h.insert("password".to_owned(), "x".to_owned());
        h.insert("plugin.radio.mirror".to_owned(), "de1".to_owned());
        h.insert("plugin.radio.limit".to_owned(), "5".to_owned());
        let s = settings(&h).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s["radio"]["mirror"], "de1");
        assert_eq!(s["radio"]["limit"], "5");
        h.insert("plugin.radio".to_owned(), "x".to_owned());
        assert!(settings(&h).is_err());
    }
}
