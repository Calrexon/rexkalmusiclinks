//! Solver pool (counterpart of yt-cipher `workerPool` + `preprocessedCache` + `solverCache`).
//!
//! QuickJS contexts are not `Send`; so each pool slot keeps its own engines **on its own thread**.
//! Jobs are taken from a shared channel, and the answer comes back through
//! `tokio::sync::oneshot` (for both `async` and blocking calls). Each slot builds one `Engine`
//! per player and keeps the last few players; an engine that hits a time/memory limit is dropped
//! and rebuilt if needed. Preprocessed code is kept in memory by player key; the raw script
//! optionally on disk.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::engine::{Engine, Kind, Limits};
use crate::preprocess::preprocess;

/// Pool settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// Number of threads (QuickJS engines).
    pub workers: usize,
    pub limits: Limits,
    /// On-disk cache of raw player scripts (`<key>.js`).
    pub disk: Option<PathBuf>,
    /// Maximum number of players kept in memory (and in each slot).
    pub max_players: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            workers: 2,
            limits: Limits::default(),
            disk: None,
            max_players: 3,
        }
    }
}

/// Result of `prepare`.
#[derive(Debug, Clone)]
pub struct Info {
    pub sts: Option<u64>,
    /// Names of the candidate functions found.
    pub candidates: Vec<String>,
    /// Preprocessing time (oxc parsing + appending).
    pub preprocess_time: Duration,
    pub code_len: usize,
}

struct Entry {
    key: String,
    /// So that slots do not reuse an old engine if the same key is prepared again.
    id: u64,
    code: Arc<str>,
    info: Info,
    /// If setup failed once (for a reason other than time/memory), it is not retried on every
    /// call.
    setup_error: OnceLock<String>,
}

struct Job {
    entry: Arc<Entry>,
    kind: Kind,
    input: String,
    reply: oneshot::Sender<Result<String, String>>,
}

struct Inner {
    config: Config,
    entries: Mutex<Vec<Arc<Entry>>>,
    queue: Mutex<mpsc::Sender<Job>>,
    counter: AtomicU64,
}

/// YouTube signature solver. Cheap to clone; threads shut down when the last clone is dropped.
#[derive(Clone)]
pub struct Solver {
    inner: Arc<Inner>,
}

impl Solver {
    pub fn new(config: Config) -> Solver {
        let (send, recv) = mpsc::channel::<Job>();
        let recv = Arc::new(Mutex::new(recv));
        for i in 0..config.workers.max(1) {
            let recv = recv.clone();
            let s = config.limits.clone();
            let max = config.max_players.max(1);
            // The QuickJS compiler recurses deeply on long expression chains; keep the stack wide.
            let stack = (s.stack * 4).max(WIDE_STACK);
            std::thread::Builder::new()
                .name(format!("signature-{i}"))
                .stack_size(stack)
                .spawn(move || worker(recv, s, max))
                .expect("could not start signature thread");
        }
        if let Some(d) = &config.disk
            && let Err(e) = std::fs::create_dir_all(d)
        {
            warn!(path = %d.display(), "could not create player cache folder: {e}");
        }
        Solver {
            inner: Arc::new(Inner {
                config,
                entries: Mutex::new(Vec::new()),
                queue: Mutex::new(send),
                counter: AtomicU64::new(1),
            }),
        }
    }

    /// Is the player ready in memory?
    pub fn is_ready(&self, key: &str) -> bool {
        self.entry(key).is_some()
    }

    /// Info of a prepared player.
    pub fn info(&self, key: &str) -> Option<Info> {
        self.entry(key).map(|g| g.info.clone())
    }

    /// signatureTimestamp of a prepared player.
    pub fn sts(&self, key: &str) -> Option<u64> {
        self.entry(key).and_then(|g| g.info.sts)
    }

    /// The raw script on disk (if the cache is enabled and the file exists).
    pub fn from_disk(&self, key: &str) -> Option<String> {
        let path = self.disk_path(key)?;
        std::fs::read_to_string(path).ok()
    }

    /// Preprocesses and stores the script (CPU work, tens of ms; call it with `spawn_blocking`
    /// from `async` code). If the disk cache is enabled, the raw script is written as
    /// `<key>.js`. Engines are built on the first `n`/`sig` call (once per slot).
    pub fn prepare(&self, key: &str, script: &str) -> Result<Info, String> {
        let t = Instant::now();
        let o = on_wide_stack(|| preprocess(script))?;
        let info = Info {
            sts: crate::find_sts(script),
            candidates: o.candidates,
            preprocess_time: t.elapsed(),
            code_len: o.code.len(),
        };
        if let Some(path) = self.disk_path(key)
            && !path.exists()
            && let Err(e) = std::fs::write(&path, script)
        {
            warn!(path = %path.display(), "could not write player to disk: {e}");
        }
        let entry = Arc::new(Entry {
            key: key.to_owned(),
            id: self.inner.counter.fetch_add(1, Ordering::Relaxed),
            code: o.code.into(),
            info: info.clone(),
            setup_error: OnceLock::new(),
        });
        let mut g = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|x| x.key != key);
        g.push(entry);
        let excess = g.len().saturating_sub(self.inner.config.max_players.max(1));
        g.drain(..excess);
        info!(
            key,
            sts = ?info.sts,
            candidates = info.candidates.len(),
            ms = info.preprocess_time.as_millis() as u64,
            "player preprocessed"
        );
        Ok(info)
    }

    pub async fn n(&self, key: &str, input: &str) -> Result<String, String> {
        self.solve(key, Kind::N, input).await
    }

    pub async fn sig(&self, key: &str, input: &str) -> Result<String, String> {
        self.solve(key, Kind::Sig, input).await
    }

    pub async fn solve(&self, key: &str, kind: Kind, input: &str) -> Result<String, String> {
        self.send(key, kind, input)?
            .await
            .map_err(|_| "signature thread did not reply".to_owned())?
    }

    /// Blocking version of `solve` (for non-async code and tests; do not call it on a tokio
    /// thread).
    pub fn solve_blocking(&self, key: &str, kind: Kind, input: &str) -> Result<String, String> {
        self.send(key, kind, input)?
            .blocking_recv()
            .map_err(|_| "signature thread did not reply".to_owned())?
    }

    fn send(
        &self,
        key: &str,
        kind: Kind,
        input: &str,
    ) -> Result<oneshot::Receiver<Result<String, String>>, String> {
        let entry = self
            .entry(key)
            .ok_or_else(|| format!("player not prepared: {key}"))?;
        if let Some(h) = entry.setup_error.get() {
            return Err(h.clone());
        }
        let (reply, recv) = oneshot::channel();
        self.inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(Job {
                entry,
                kind,
                input: input.to_owned(),
                reply,
            })
            .map_err(|_| "signature threads are closed".to_owned())?;
        Ok(recv)
    }

    fn entry(&self, key: &str) -> Option<Arc<Entry>> {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|g| g.key == key)
            .cloned()
    }

    fn disk_path(&self, key: &str) -> Option<PathBuf> {
        let d = self.inner.config.disk.as_ref()?;
        let safe = !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        safe.then(|| d.join(format!("{key}.js")))
    }
}

/// oxc's recursive parser can exceed the 2 MB default stack (tokio `spawn_blocking`, test threads)
/// on a ~3 MB script (especially in debug builds).
pub(crate) fn on_wide_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|k| {
        std::thread::Builder::new()
            .name("signature-preprocess".into())
            .stack_size(WIDE_STACK)
            .spawn_scoped(k, f)
            .expect("could not start preprocessing thread")
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    })
}

/// Stack of the preprocessing and QuickJS threads.
const WIDE_STACK: usize = 64 * 1024 * 1024;

/// Pool slot: takes jobs, builds the engine per player (if needed) and solves.
fn worker(recv: Arc<Mutex<mpsc::Receiver<Job>>>, s: Limits, max: usize) {
    let mut engines: Vec<(u64, Engine)> = Vec::new();
    loop {
        let job = {
            let a = recv.lock().unwrap_or_else(|e| e.into_inner());
            match a.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        if let Some(h) = job.entry.setup_error.get() {
            let _ = job.reply.send(Err(h.clone()));
            continue;
        }
        let mut engine = match engines.iter().position(|(k, _)| *k == job.entry.id) {
            Some(i) => engines.remove(i).1,
            None => {
                let t = Instant::now();
                match Engine::build(&job.entry.code, &s) {
                    Ok(m) => {
                        info!(
                            key = %job.entry.key,
                            ms = t.elapsed().as_millis() as u64,
                            memory_mb = m.memory() / (1024 * 1024),
                            thread = std::thread::current().name().unwrap_or(""),
                            "signature engine built"
                        );
                        m
                    }
                    Err(h) => {
                        let h = format!("{}: {h}", job.entry.key);
                        warn!("could not build signature engine: {h}");
                        // A time/memory limit may be temporary; other errors count as permanent.
                        if !h.contains("limit exceeded") {
                            let _ = job.entry.setup_error.set(h.clone());
                        }
                        let _ = job.reply.send(Err(h));
                        continue;
                    }
                }
            }
        };
        let t = Instant::now();
        let result = engine.solve(job.kind, &job.input);
        debug!(
            key = %job.entry.key,
            kind = job.kind.name(),
            us = t.elapsed().as_micros() as u64,
            ok = result.is_ok(),
            "signature solved"
        );
        if engine.is_broken() {
            warn!(key = %job.entry.key, "signature engine exceeded a limit, dropped");
        } else {
            engines.push((job.entry.id, engine));
            if engines.len() > max {
                engines.remove(0);
            }
        }
        let _ = job.reply.send(result);
    }
}
