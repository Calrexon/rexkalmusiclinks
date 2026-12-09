//! Source plugins as WebAssembly components (interface `wit/plugin.wit`, version 1.1). Built
//! only with the `plugins` feature of the `rezaletlink` binary; the default build has none of
//! this.
//!
//! A plugin names identifier prefixes and answers them with tracks whose audio RezaletLink plays
//! itself (an http(s) url or a YouTube id). Since 1.1 a plugin may also export `resolver` (its
//! url tracks get their audio from it when they start playing) and `lyrics` (it finds lyrics);
//! both are optional, and a 1.0 plugin loads unchanged. The plugin never sees audio, files, the
//! network or the environment directly:
//! - WASI is linked with an empty context: no directories, no environment variables, no
//!   arguments, sockets and name lookups refused; stdout and stderr are discarded.
//! - Its only way out is `host.http`, made by RezaletLink ([`rl_youtube::fetch`]): public
//!   addresses only (unless the operator allows private ones), at most [`MAX_REQUESTS`] per call,
//!   [`MAX_BODY`] bytes per answer and [`MAX_CALL_BYTES`] per call.
//! - Every call runs in a new instance (no state between calls) with [`MAX_MEMORY`] of memory.
//!   The whole call, its HTTP requests and sleeps included, has [`CALL_LIMIT`]: calls run as
//!   futures on the plugins' own small runtime, guest code yields every [`TICK`] (epoch
//!   interruption) and the call is dropped when its time is up. At most [`MAX_CONCURRENT`] loads,
//!   [`MAX_CONCURRENT_RESOLVES`] resolves and [`MAX_CONCURRENT`] lyrics lookups run at once (each
//!   kind waits only for its own: many tracks starting together do not starve loads), so plugins
//!   cannot take the server's threads.
//!
//! A plugin that traps, runs too long or misbehaves only fails its own call (an `error`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use rl_youtube::fetch::{FetchRequest, Fetcher};
use tokio::sync::Semaphore;
use tracing::{info, warn};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Config, Engine, ResourceLimiter, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

wasmtime::component::bindgen!({
    path: "wit",
    world: "plugin",
    imports: { default: async },
    exports: { default: async },
    require_store_data_send: true,
});

use rezaletlink::plugin::types as wit;

/// The optional `resolver` interface (1.1), bound on its own so a plugin without it still loads.
mod resolver {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "host-resolver",
        imports: { default: async },
        exports: { default: async },
        require_store_data_send: true,
        with: {
            "rezaletlink:plugin/types": crate::rezaletlink::plugin::types,
            "rezaletlink:plugin/host": crate::rezaletlink::plugin::host,
        },
    });
}

/// The optional `lyrics` interface (1.1).
mod lyrics {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "host-lyrics",
        imports: { default: async },
        exports: { default: async },
        require_store_data_send: true,
        with: {
            "rezaletlink:plugin/types": crate::rezaletlink::plugin::types,
            "rezaletlink:plugin/host": crate::rezaletlink::plugin::host,
        },
    });
}

use lyrics::exports::rezaletlink::plugin::lyrics as wit_lyrics;

/// The interface version this RezaletLink implements.
pub const INTERFACE: &str = "rezaletlink:plugin@1.1.0";
/// Most memory one plugin call may use, all its memories together.
pub const MAX_MEMORY: usize = 64 * 1024 * 1024;
/// Most table elements one call may have, all its tables together.
pub const MAX_TABLE_ELEMENTS: usize = 200_000;
/// Log lines one call may write.
pub const MAX_LOGS: u32 = 20;
/// Longest one plugin call may take, everything included.
pub const CALL_LIMIT: Duration = Duration::from_secs(10);
/// HTTP requests one call may make.
pub const MAX_REQUESTS: u32 = 20;
/// Largest HTTP answer body handed to a plugin.
pub const MAX_BODY: usize = 4 * 1024 * 1024;
/// Largest request body a plugin may send.
pub const MAX_REQUEST_BODY: usize = 1024 * 1024;
/// HTTP answer bytes one call may read in total.
pub const MAX_CALL_BYTES: usize = 16 * 1024 * 1024;
/// Loads (and lyrics lookups) running at once; more wait (within their own time limit).
pub const MAX_CONCURRENT: usize = 4;
/// Play-time resolves running at once; more wait (within their own time limit).
pub const MAX_CONCURRENT_RESOLVES: usize = 8;
/// Longest url (a track's audio, a resolver token).
pub const MAX_URL: usize = 2000;
/// Timed lyrics lines kept from one answer.
pub const MAX_LYRICS_LINES: usize = 5000;
/// Longest lyrics text (characters).
pub const MAX_LYRICS_TEXT: usize = 100_000;
/// Tracks kept from one answer.
pub const MAX_TRACKS: usize = 1000;
/// Guest code yields this often (epoch tick), so a time limit can stop it.
pub const TICK: Duration = Duration::from_millis(10);

/// Prefixes no plugin may take: RezaletLink's own and url schemes.
pub const RESERVED_PREFIXES: [&str; 16] = [
    "ytsearch:",
    "ytmsearch:",
    "spsearch:",
    "sprec:",
    "dzsearch:",
    "dzisrc:",
    "scsearch:",
    "bcsearch:",
    "amsearch:",
    "http:",
    "https:",
    "file:",
    "ftp:",
    "data:",
    "ws:",
    "wss:",
];

/// Names no plugin may take: RezaletLink's own sources.
pub const RESERVED_NAMES: [&str; 11] = [
    "youtube",
    "youtubemusic",
    "spotify",
    "deezer",
    "soundcloud",
    "bandcamp",
    "twitch",
    "http",
    "local",
    "applemusic",
    "rezaletlink",
];

/// Where a plugin track's audio is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginAudio {
    /// An http(s) url.
    Url(String),
    /// A YouTube video id.
    YouTube(String),
}

/// A track as a plugin gives it (checked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTrack {
    pub title: String,
    pub author: String,
    pub length_ms: u64,
    pub is_stream: bool,
    pub audio: PluginAudio,
    pub page_url: Option<String>,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
}

/// What a plugin's `load` gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLoad {
    Track(PluginTrack),
    Playlist {
        name: String,
        tracks: Vec<PluginTrack>,
        selected: Option<usize>,
    },
    Search(Vec<PluginTrack>),
    /// Load this identifier with RezaletLink's own sources.
    Redirect(String),
    Empty,
    Error(String),
}

/// How [`Plugins::load_dir`] sets plugins up.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Whether plugin HTTP requests may reach private and local addresses.
    pub allow_private: bool,
    /// The User-Agent of plugin HTTP requests (a plugin may set its own).
    pub user_agent: String,
    /// `plugin.<name>.<key>` settings: plugin name → key → value. Never logged.
    pub settings: HashMap<String, HashMap<String, String>>,
}

/// A loaded plugin, for reports (`doctor`, the startup log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    pub name: String,
    /// Empty for a plugin that only finds lyrics.
    pub prefixes: Vec<String>,
    pub file: PathBuf,
    /// It exports `resolver`: its url tracks are resolved when they play.
    pub resolves: bool,
    /// It exports `lyrics`.
    pub lyrics: bool,
}

/// What a track is, for a lyrics lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LyricsQuery {
    pub title: String,
    pub author: String,
    pub length_ms: u64,
    pub source_name: String,
    pub identifier: String,
    pub page_url: Option<String>,
    pub isrc: Option<String>,
}

/// One timed line of lyrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsLine {
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    pub text: String,
}

/// Lyrics a plugin found (checked: lines in order, texts and counts cut).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLyrics {
    /// The plugin that found them.
    pub plugin: String,
    /// Who they come from, as the plugin says (its name when it says nothing).
    pub provider: String,
    pub text: Option<String>,
    pub lines: Vec<LyricsLine>,
}

struct Loaded {
    info: PluginInfo,
    pre: PluginPre<State>,
    resolver: Option<resolver::HostResolverPre<State>>,
    lyrics: Option<lyrics::HostLyricsPre<State>>,
    settings: Arc<HashMap<String, String>>,
}

/// The loaded plugins.
pub struct Plugins {
    engine: Engine,
    plugins: Vec<Loaded>,
    /// Files that did not load, with the reason.
    failed: Vec<(PathBuf, String)>,
    fetcher: Fetcher,
    runtime: Option<tokio::runtime::Runtime>,
    /// Loads (and name/prefix questions).
    slots: Arc<Semaphore>,
    /// Play-time resolves.
    resolve_slots: Arc<Semaphore>,
    /// Lyrics lookups.
    lyrics_slots: Arc<Semaphore>,
    stop: Arc<AtomicBool>,
}

impl Drop for Plugins {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(rt) = self.runtime.take() {
            // Dropped from async code too (tests): do not wait for running calls.
            rt.shutdown_background();
        }
    }
}

/// The store data of one call.
struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: CallLimits,
    fetcher: Fetcher,
    settings: Arc<HashMap<String, String>>,
    requests: u32,
    bytes: usize,
    logs: u32,
    plugin: String,
}

/// Memory and tables of one call, counted together (a component has several core instances,
/// each with its own memories and tables: a per-memory limit would not bound the call).
#[derive(Default)]
struct CallLimits {
    memory: usize,
    table_elements: usize,
}

impl ResourceLimiter for CallLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let total = self.memory - current.min(self.memory) + desired;
        if total > MAX_MEMORY {
            return Ok(false);
        }
        self.memory = total;
        Ok(true)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let total = self.table_elements - current.min(self.table_elements) + desired;
        if total > MAX_TABLE_ELEMENTS {
            return Ok(false);
        }
        self.table_elements = total;
        Ok(true)
    }

    fn instances(&self) -> usize {
        16
    }

    fn tables(&self) -> usize {
        16
    }

    fn memories(&self) -> usize {
        16
    }
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl wit::Host for State {}

impl rezaletlink::plugin::host::Host for State {
    async fn http(&mut self, request: wit::Request) -> Result<wit::Response, String> {
        self.requests += 1;
        if self.requests > MAX_REQUESTS {
            return Err(format!("more than {MAX_REQUESTS} requests in one call"));
        }
        if request.body.len() > MAX_REQUEST_BODY {
            return Err(format!(
                "the request body is larger than {MAX_REQUEST_BODY} bytes"
            ));
        }
        let method = match request.method {
            wit::Method::Get => hyper::Method::GET,
            wit::Method::Head => hyper::Method::HEAD,
            wit::Method::Post => hyper::Method::POST,
            wit::Method::Put => hyper::Method::PUT,
            wit::Method::Patch => hyper::Method::PATCH,
            wit::Method::Delete => hyper::Method::DELETE,
        };
        let r = self
            .fetcher
            .send(FetchRequest {
                method,
                url: request.url,
                headers: request.headers,
                body: request.body,
            })
            .await?;
        self.bytes += r.body.len();
        if self.bytes > MAX_CALL_BYTES {
            return Err(format!("more than {MAX_CALL_BYTES} bytes read in one call"));
        }
        Ok(wit::Response {
            status: r.status,
            headers: r.headers,
            body: r.body,
        })
    }

    async fn config(&mut self, key: String) -> Option<String> {
        self.settings.get(&key).cloned()
    }

    async fn log(&mut self, message: String) {
        self.logs += 1;
        if self.logs > MAX_LOGS {
            return;
        }
        let message: String = message.chars().take(500).collect();
        info!(plugin = %self.plugin, "{message}");
    }
}

impl Plugins {
    /// Loads every `*.wasm` in `dir` (sorted by file name). A plugin that does not load is
    /// skipped with a warning and listed in [`Plugins::failed`].
    pub async fn load_dir(dir: &Path, options: Options) -> anyhow::Result<Self> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "wasm"))
            .collect();
        files.sort();
        Self::load_files(&files, options).await
    }

    /// Loads the given component files, in order.
    pub async fn load_files(files: &[PathBuf], options: Options) -> anyhow::Result<Self> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let mut linker: Linker<State> = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
        Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s)?;
        let user_agent = if options.user_agent.is_empty() {
            "RezaletLink"
        } else {
            &options.user_agent
        };
        let fetcher = Fetcher::new(!options.allow_private, user_agent, MAX_BODY)
            .map_err(|e| anyhow::anyhow!("plugin HTTP client: {e}"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("plugin")
            .enable_all()
            .build()?;
        let mut me = Plugins {
            engine,
            plugins: Vec::new(),
            failed: Vec::new(),
            fetcher,
            runtime: Some(runtime),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            resolve_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_RESOLVES)),
            lyrics_slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            stop: Arc::new(AtomicBool::new(false)),
        };
        // The clock behind yielding and the call limit.
        let (engine, stop) = (me.engine.clone(), me.stop.clone());
        std::thread::Builder::new()
            .name("plugin-epoch".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(TICK);
                    engine.increment_epoch();
                }
            })?;
        for path in files {
            match me.load_one(&linker, path, &options.settings).await {
                Ok(p) => {
                    info!(plugin = %p.info.name, prefixes = ?p.info.prefixes, resolves = p.info.resolves, lyrics = p.info.lyrics, file = %path.display(), "plugin loaded");
                    me.plugins.push(p);
                }
                Err(e) => {
                    warn!(file = %path.display(), "plugin not loaded: {e:#}");
                    me.failed.push((path.clone(), format!("{e:#}")));
                }
            }
        }
        Ok(me)
    }

    async fn load_one(
        &self,
        linker: &Linker<State>,
        path: &Path,
        settings: &HashMap<String, HashMap<String, String>>,
    ) -> anyhow::Result<Loaded> {
        let component = Component::from_file(&self.engine, path)?;
        let ty = component.component_type();
        let exports: Vec<String> = ty
            .exports(&self.engine)
            .map(|(n, _)| n.to_owned())
            .collect();
        if !exports
            .iter()
            .any(|n| n.starts_with("rezaletlink:plugin/source@1."))
        {
            if exports.iter().any(|n| n == "load") {
                anyhow::bail!(
                    "it was built for the experimental interface 0.1; rebuild it for {INTERFACE}"
                );
            }
            anyhow::bail!("it is not a RezaletLink source plugin (it does not export {INTERFACE})");
        }
        let exports_of = |interface: &str| {
            let want = format!("rezaletlink:plugin/{interface}@1.");
            exports.iter().any(|n| n.starts_with(&want))
        };
        let instance = linker.instantiate_pre(&component)?;
        let pre = PluginPre::new(instance.clone())?;
        let resolver = if exports_of("resolver") {
            Some(resolver::HostResolverPre::new(instance.clone())?)
        } else {
            None
        };
        let lyrics = if exports_of("lyrics") {
            Some(lyrics::HostLyricsPre::new(instance)?)
        } else {
            None
        };
        // Name and prefixes: under the same limits as a load, without settings.
        let describe = pre.clone();
        let (name, prefixes) = self
            .run(&self.slots, "?".into(), Arc::default(), move |store| {
                Box::pin(async move {
                    let p = describe.instantiate_async(&mut *store).await?;
                    let s = p.rezaletlink_plugin_source();
                    let name = s.call_name(&mut *store).await?;
                    let prefixes = s.call_prefixes(&mut *store).await?;
                    Ok((name, prefixes))
                })
            })
            .await?;
        anyhow::ensure!(
            !name.is_empty()
                && name.len() <= 32
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "its name {name:?} is not 1-32 lowercase letters, digits or '-'"
        );
        anyhow::ensure!(
            !RESERVED_NAMES.contains(&name.as_str()),
            "its name {name:?} is one of RezaletLink's own sources"
        );
        if self.plugins.iter().any(|p| p.info.name == name) {
            anyhow::bail!("a plugin named {name:?} is already loaded");
        }
        let mut mine: Vec<String> = Vec::new();
        for p in prefixes {
            let p = p.trim().to_ascii_lowercase();
            anyhow::ensure!(
                p.len() > 1
                    && p.len() <= 32
                    && p.ends_with(':')
                    && p[..p.len() - 1]
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "its prefix {p:?} is not 1-31 lowercase letters, digits or '-' and a ':'"
            );
            anyhow::ensure!(
                !RESERVED_PREFIXES.contains(&p.as_str()),
                "its prefix {p:?} is RezaletLink's own"
            );
            if let Some(o) = self.plugins.iter().find(|o| o.info.prefixes.contains(&p)) {
                anyhow::bail!(
                    "its prefix {p:?} is already taken by plugin {}",
                    o.info.name
                );
            }
            if !mine.contains(&p) {
                mine.push(p);
            }
        }
        // A plugin that only finds lyrics needs no prefix.
        anyhow::ensure!(!mine.is_empty() || lyrics.is_some(), "it names no prefix");
        Ok(Loaded {
            settings: Arc::new(settings.get(&name).cloned().unwrap_or_default()),
            info: PluginInfo {
                name,
                prefixes: mine,
                file: path.to_owned(),
                resolves: resolver.is_some(),
                lyrics: lyrics.is_some(),
            },
            pre,
            resolver,
            lyrics,
        })
    }

    /// Runs `f` (which instantiates the plugin in the store it gets and calls it) in a new
    /// store, on the plugins' runtime, within [`CALL_LIMIT`] (waiting for one of `slots`
    /// included).
    async fn run<R, F>(
        &self,
        slots: &Arc<Semaphore>,
        plugin: String,
        settings: Arc<HashMap<String, String>>,
        f: F,
    ) -> anyhow::Result<R>
    where
        R: Send + 'static,
        F: for<'a> FnOnce(
                &'a mut Store<State>,
            ) -> std::pin::Pin<
                Box<dyn Future<Output = wasmtime::Result<R>> + Send + 'a>,
            > + Send
            + 'static,
    {
        let runtime = self.runtime.as_ref().context("plugins are stopped")?;
        let (engine, fetcher, slots) = (self.engine.clone(), self.fetcher.clone(), slots.clone());
        let call = async move {
            let _slot = slots.acquire_owned().await?;
            let state = State {
                wasi: WasiCtxBuilder::new()
                    .allow_tcp(false)
                    .allow_udp(false)
                    .allow_ip_name_lookup(false)
                    .socket_addr_check(|_, _| Box::pin(async { false }))
                    .build(),
                table: ResourceTable::new(),
                limits: CallLimits::default(),
                fetcher,
                settings,
                requests: 0,
                bytes: 0,
                logs: 0,
                plugin,
            };
            let mut store = Store::new(&engine, state);
            store.limiter(|s| &mut s.limits);
            store.epoch_deadline_async_yield_and_update(1);
            let r: wasmtime::Result<R> = f(&mut store).await;
            Ok::<R, anyhow::Error>(r?)
        };
        match runtime.spawn(tokio::time::timeout(CALL_LIMIT, call)).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => anyhow::bail!("it took longer than {} s", CALL_LIMIT.as_secs()),
            Err(e) => anyhow::bail!("it stopped: {e}"),
        }
    }

    /// The loaded plugins.
    pub fn list(&self) -> Vec<PluginInfo> {
        self.plugins.iter().map(|p| p.info.clone()).collect()
    }

    /// Files that did not load, with the reason.
    pub fn failed(&self) -> &[(PathBuf, String)] {
        &self.failed
    }

    /// The plugins' names (for `sourceManagers`).
    pub fn names(&self) -> Vec<String> {
        self.plugins.iter().map(|p| p.info.name.clone()).collect()
    }

    /// The plugin at `index` (from [`Plugins::claims`]).
    pub fn info(&self, index: usize) -> &PluginInfo {
        &self.plugins[index].info
    }

    /// Whether plugin `name` resolves its url tracks when they play.
    pub fn resolves(&self, name: &str) -> bool {
        self.plugins
            .iter()
            .any(|p| p.info.name == name && p.resolver.is_some())
    }

    /// Whether any plugin finds lyrics.
    pub fn has_lyrics(&self) -> bool {
        self.plugins.iter().any(|p| p.lyrics.is_some())
    }

    /// The plugin that answers `identifier`, if any.
    pub fn claims(&self, identifier: &str) -> Option<usize> {
        let lower = identifier.trim_start().to_ascii_lowercase();
        self.plugins.iter().position(|p| {
            p.info
                .prefixes
                .iter()
                .any(|x| lower.starts_with(x.as_str()))
        })
    }

    /// Loads `identifier` with plugin `index` (from [`Plugins::claims`]). The plugin gets it
    /// trimmed, with its prefix in lowercase (`Radio:x` → `radio:x`).
    pub async fn load(&self, index: usize, identifier: &str) -> PluginLoad {
        let p = &self.plugins[index];
        let name = p.info.name.clone();
        let identifier = identifier.trim();
        let identifier = match p
            .info
            .prefixes
            .iter()
            .find(|x| identifier.to_ascii_lowercase().starts_with(x.as_str()))
        {
            Some(x) => format!("{x}{}", &identifier[x.len()..]),
            None => identifier.to_owned(),
        };
        let pre = p.pre.clone();
        let r = self
            .run(
                &self.slots,
                name.clone(),
                p.settings.clone(),
                move |store| {
                    Box::pin(async move {
                        let i = pre.instantiate_async(&mut *store).await?;
                        i.rezaletlink_plugin_source()
                            .call_load(&mut *store, &identifier)
                            .await
                    })
                },
            )
            .await;
        match r {
            Ok(r) => check(r),
            Err(e) => {
                warn!(plugin = %name, "plugin failed: {e:#}");
                PluginLoad::Error(format!("plugin {name} failed"))
            }
        }
    }

    /// The audio of plugin `plugin`'s track whose token is `url` (when it starts playing, or
    /// again when its audio expired). The token comes from a track code, so from the client:
    /// it is checked before the plugin sees it, and the answer is checked like a loaded track's.
    pub async fn resolve(&self, plugin: &str, url: &str) -> Result<PluginAudio, String> {
        let Some(p) = self.plugins.iter().find(|p| p.info.name == plugin) else {
            return Err(format!("plugin {plugin} is not loaded"));
        };
        let Some(pre) = p.resolver.clone() else {
            return Err(format!("plugin {plugin} does not resolve tracks"));
        };
        let url = url.trim().to_owned();
        if !web_url(&url) {
            return Err("unusable track url".into());
        }
        let r = self
            .run(
                &self.resolve_slots,
                p.info.name.clone(),
                p.settings.clone(),
                move |store| {
                    Box::pin(async move {
                        let i = pre.instantiate_async(&mut *store).await?;
                        i.rezaletlink_plugin_resolver()
                            .call_resolve(&mut *store, &url)
                            .await
                    })
                },
            )
            .await;
        match r {
            Ok(Ok(a)) => audio(a).ok_or_else(|| format!("plugin {plugin} gave unusable audio")),
            Ok(Err(e)) => Err(cut(e, 300)),
            Err(e) => {
                warn!(plugin = %plugin, "plugin failed to resolve: {e:#}");
                Err(format!("plugin {plugin} failed"))
            }
        }
    }

    /// Lyrics from the plugins that find lyrics, asked in load order; the first that finds some
    /// wins. `skip`: a plugin not to ask (LavaLyrics' `skipTrackSource`: the track's own source).
    /// A plugin that fails is passed over (logged).
    pub async fn lyrics(&self, query: &LyricsQuery, skip: Option<&str>) -> Option<PluginLyrics> {
        for p in &self.plugins {
            let Some(pre) = p.lyrics.clone() else {
                continue;
            };
            if skip == Some(p.info.name.as_str()) {
                continue;
            }
            let q = wit_lyrics::Query {
                title: cut(query.title.clone(), 300),
                author: cut(query.author.clone(), 200),
                length_ms: query.length_ms,
                source_name: cut(query.source_name.clone(), 64),
                identifier: cut(query.identifier.clone(), MAX_URL),
                page_url: query.page_url.clone().filter(|u| u.len() <= MAX_URL),
                isrc: query.isrc.clone().map(|i| cut(i, 32)),
            };
            let r = self
                .run(
                    &self.lyrics_slots,
                    p.info.name.clone(),
                    p.settings.clone(),
                    move |store| {
                        Box::pin(async move {
                            let i = pre.instantiate_async(&mut *store).await?;
                            i.rezaletlink_plugin_lyrics()
                                .call_find(&mut *store, &q)
                                .await
                        })
                    },
                )
                .await;
            match r {
                Ok(Ok(Some(found))) => {
                    if let Some(l) = check_lyrics(&p.info.name, found) {
                        return Some(l);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    tracing::debug!(plugin = %p.info.name, "plugin found no lyrics: {}", cut(e, 300));
                }
                Err(e) => warn!(plugin = %p.info.name, "plugin failed to find lyrics: {e:#}"),
            }
        }
        None
    }
}

/// Lyrics a plugin found, checked: lines sorted by time and cut to [`MAX_LYRICS_LINES`], texts
/// cut; `None` when nothing is left.
fn check_lyrics(plugin: &str, f: wit_lyrics::Found) -> Option<PluginLyrics> {
    let provider = cut(f.provider.trim().to_owned(), 64);
    let text = f
        .text
        .map(|t| cut(t, MAX_LYRICS_TEXT))
        .filter(|t| !t.trim().is_empty());
    let mut lines: Vec<LyricsLine> = f
        .lines
        .into_iter()
        .take(MAX_LYRICS_LINES)
        .map(|l| LyricsLine {
            timestamp_ms: l.timestamp_ms,
            duration_ms: l.duration_ms,
            text: cut(l.text, 500),
        })
        .collect();
    // Followed by position (a binary search): they must be in order.
    lines.sort_by_key(|l| l.timestamp_ms);
    if text.is_none() && lines.is_empty() {
        return None;
    }
    Some(PluginLyrics {
        plugin: plugin.to_owned(),
        provider: if provider.is_empty() {
            plugin.to_owned()
        } else {
            provider
        },
        text,
        lines,
    })
}

/// The plugin's answer, checked: tracks with unusable audio are dropped, lists are cut to
/// [`MAX_TRACKS`], texts to a sane length.
fn check(r: wit::LoadResult) -> PluginLoad {
    match r {
        wit::LoadResult::Track(t) => track(t).map_or(PluginLoad::Empty, PluginLoad::Track),
        wit::LoadResult::Playlist(l) => {
            let total = l.tracks.len();
            let selected = l.selected.map(|s| s as usize);
            let mut kept = Vec::new();
            let mut new_selected = None;
            for (i, t) in l.tracks.into_iter().enumerate().take(MAX_TRACKS) {
                if let Some(t) = track(t) {
                    if selected == Some(i) {
                        new_selected = Some(kept.len());
                    }
                    kept.push(t);
                }
            }
            if kept.is_empty() {
                return PluginLoad::Empty;
            }
            if total > kept.len() {
                tracing::debug!(total, kept = kept.len(), "plugin playlist cut");
            }
            PluginLoad::Playlist {
                name: cut(l.name, 200),
                tracks: kept,
                selected: new_selected,
            }
        }
        wit::LoadResult::Search(v) => {
            let v: Vec<_> = v.into_iter().take(MAX_TRACKS).filter_map(track).collect();
            if v.is_empty() {
                PluginLoad::Empty
            } else {
                PluginLoad::Search(v)
            }
        }
        wit::LoadResult::Redirect(s) => {
            let s = s.trim().to_owned();
            if s.is_empty() || s.len() > 2000 {
                PluginLoad::Error("the plugin answered an unusable redirect".into())
            } else {
                PluginLoad::Redirect(s)
            }
        }
        wit::LoadResult::Empty => PluginLoad::Empty,
        wit::LoadResult::Error(e) => PluginLoad::Error(cut(e, 300)),
    }
}

/// An http(s) url with a host, at most [`MAX_URL`] long.
fn web_url(u: &str) -> bool {
    (u.starts_with("http://") || u.starts_with("https://"))
        && u.len() <= MAX_URL
        && u.parse::<hyper::Uri>().is_ok_and(|x| x.host().is_some())
}

/// Audio a plugin gave, checked; `None` when unusable.
fn audio(a: wit::Audio) -> Option<PluginAudio> {
    match a {
        wit::Audio::Url(u) => {
            let u = u.trim().to_owned();
            web_url(&u).then_some(PluginAudio::Url(u))
        }
        wit::Audio::Youtube(id) => {
            let ok = id.len() == 11
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            ok.then_some(PluginAudio::YouTube(id))
        }
    }
}

fn track(t: wit::Track) -> Option<PluginTrack> {
    let audio = audio(t.audio)?;
    let web = |u: Option<String>| {
        u.map(|u| u.trim().to_owned()).filter(|u| {
            (u.starts_with("https://") || u.starts_with("http://")) && u.len() <= MAX_URL
        })
    };
    Some(PluginTrack {
        title: cut(t.title, 300),
        author: cut(t.author, 200),
        length_ms: if t.is_stream { 0 } else { t.length_ms },
        is_stream: t.is_stream,
        audio,
        page_url: web(t.page_url),
        artwork_url: web(t.artwork_url),
        isrc: t
            .isrc
            .map(|i| i.trim().to_ascii_uppercase())
            .filter(|i| i.len() == 12 && i.bytes().all(|b| b.is_ascii_alphanumeric())),
    })
}

fn cut(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        s
    } else {
        s.chars().take(max).collect()
    }
}
