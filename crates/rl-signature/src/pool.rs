//! Solver pool (counterpart of yt-cipher `workerPool` + `preprocessedCache` + `solverCache`).
//!
//! QuickJS contexts are not `Send`; so each pool slot keeps its own engines **on its own thread**.
//! Jobs wait in a shared queue (mutex + condvar), and the answer comes back through
//! `tokio::sync::oneshot` (for both `async` and blocking calls). Each slot builds one `Engine`
//! per player and keeps the last few players; an engine that hits a time/memory limit is dropped
//! and rebuilt if needed. Preprocessed code is kept in memory by player key; the raw script
//! optionally on disk.
//!
//! Idle engines: YouTube ships a new player every 1–3 days and never goes back to an old one,
//! while each engine holds ~15 MB per slot. A slot therefore drops an engine that has not been used
//! for `Config::engine_idle` (30 min) unless it belongs to the newest player (the one prepared
//! last); that one is kept however long it idles, so a quiet node does not pay a ~0.5 s rebuild on
//! its first track after a pause. Only the engine goes: the preprocessed code stays in memory and
//! the engine is rebuilt on demand if the player is asked for again. A slot checks its engines
//! after a job and, while it waits for one, every `engine_idle / 4` (at most 10 s). Waiting on the
//! condvar releases the queue lock, so each slot wakes on its own timer and none can keep another
//! from its check.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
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
    /// A slot drops the engine of any player but the newest once it has not been used for this
    /// long (the preprocessed code stays; the engine is rebuilt on demand).
    pub engine_idle: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            workers: 2,
            limits: Limits::default(),
            disk: None,
            max_players: 3,
            engine_idle: Duration::from_secs(30 * 60),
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

struct Queue {
    jobs: VecDeque<Job>,
    /// No more jobs are accepted: the solver was dropped or every slot has exited.
    closed: bool,
}

/// State shared by the solver and its slots (the slots do not hold `Inner`, so dropping the last
/// `Solver` shuts them down).
struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when a job is queued or the queue is closed.
    ready: Condvar,
    /// Id of the entry prepared last; its engines are never dropped for idleness.
    newest: AtomicU64,
    /// Live engines across all slots.
    engines: AtomicUsize,
    /// Slots still running.
    workers: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Inner {
    config: Config,
    entries: Mutex<Vec<Arc<Entry>>>,
    shared: Arc<Shared>,
    counter: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Slots finish what is queued, then exit.
        self.shared.lock().closed = true;
        self.shared.ready.notify_all();
    }
}

/// YouTube signature solver. Cheap to clone; threads shut down when the last clone is dropped.
#[derive(Clone)]
pub struct Solver {
    inner: Arc<Inner>,
}

impl Solver {
    pub fn new(config: Config) -> Solver {
        let workers = config.workers.max(1);
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            newest: AtomicU64::new(0),
            engines: AtomicUsize::new(0),
            workers: AtomicUsize::new(workers),
        });
        for i in 0..workers {
            let shared = shared.clone();
            let s = config.limits.clone();
            let max = config.max_players.max(1);
            let idle = config.engine_idle;
            // The QuickJS compiler recurses deeply on long expression chains; keep the stack wide.
            let stack = (s.stack * 4).max(WIDE_STACK);
            std::thread::Builder::new()
                .name(format!("signature-{i}"))
                .stack_size(stack)
                .spawn(move || worker(shared, s, max, idle))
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
                shared,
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

    /// Number of QuickJS engines currently alive across all slots.
    pub fn engines(&self) -> usize {
        self.inner.shared.engines.load(Ordering::Relaxed)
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
        self.store(key, o.code.into(), info.clone());
        info!(
            key,
            sts = ?info.sts,
            candidates = info.candidates.len(),
            ms = info.preprocess_time.as_millis() as u64,
            "player preprocessed"
        );
        Ok(info)
    }

    /// Stores preprocessed code under `key` as the newest player.
    fn store(&self, key: &str, code: Arc<str>, info: Info) {
        let entry = Arc::new(Entry {
            key: key.to_owned(),
            id: self.inner.counter.fetch_add(1, Ordering::Relaxed),
            code,
            info,
            setup_error: OnceLock::new(),
        });
        let mut g = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|x| x.key != key);
        self.inner.shared.newest.store(entry.id, Ordering::Relaxed);
        g.push(entry);
        let excess = g.len().saturating_sub(self.inner.config.max_players.max(1));
        g.drain(..excess);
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
        {
            let mut q = self.inner.shared.lock();
            if q.closed {
                return Err("signature threads are closed".to_owned());
            }
            q.jobs.push_back(Job {
                entry,
                kind,
                input: input.to_owned(),
                reply,
            });
        }
        self.inner.shared.ready.notify_one();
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

/// Bounds of the period at which a waiting slot checks its engines for idleness.
const MIN_SWEEP: Duration = Duration::from_millis(10);
const MAX_SWEEP: Duration = Duration::from_secs(10);

/// An engine held by a slot. The live-engine count follows the slots: +1 when built, −1 whenever
/// it is dropped (broken, evicted, idle, slot exit).
struct Slot {
    /// `Entry::id` (not the entry itself, which would keep its code alive after eviction).
    id: u64,
    key: String,
    last_used: Instant,
    engine: Engine,
    shared: Arc<Shared>,
}

impl Slot {
    fn new(shared: &Arc<Shared>, entry: &Entry, engine: Engine) -> Slot {
        shared.engines.fetch_add(1, Ordering::Relaxed);
        Slot {
            id: entry.id,
            key: entry.key.clone(),
            last_used: Instant::now(),
            engine,
            shared: shared.clone(),
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.shared.engines.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counts a slot out when its thread ends (also on panic). When the last one goes, the queue is
/// closed and emptied so callers get an error instead of waiting forever.
struct WorkerGuard<'a>(&'a Shared);

impl Drop for WorkerGuard<'_> {
    fn drop(&mut self) {
        if self.0.workers.fetch_sub(1, Ordering::AcqRel) == 1 {
            let jobs = {
                let mut q = self.0.lock();
                q.closed = true;
                std::mem::take(&mut q.jobs)
            };
            drop(jobs);
        }
    }
}

enum Next {
    Job(Job),
    /// Time to check the engines.
    Sweep,
    Exit,
}

/// Takes the next job; waits at most until `sweep_at` (forever if `None`).
fn next(shared: &Shared, sweep_at: Option<Instant>) -> Next {
    let mut q = shared.lock();
    loop {
        if let Some(job) = q.jobs.pop_front() {
            return Next::Job(job);
        }
        if q.closed {
            return Next::Exit;
        }
        q = match sweep_at {
            None => shared.ready.wait(q).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Next::Sweep;
                }
                shared
                    .ready
                    .wait_timeout(q, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
        };
    }
}

/// Drops engines idle for `idle` or longer, except those of the newest player.
fn sweep(engines: &mut Vec<Slot>, shared: &Shared, idle: Duration) {
    let newest = shared.newest.load(Ordering::Relaxed);
    engines.retain(|m| {
        let unused = m.last_used.elapsed();
        if m.id == newest || unused < idle {
            return true;
        }
        info!(
            key = %m.key,
            idle_s = unused.as_secs(),
            thread = std::thread::current().name().unwrap_or(""),
            "idle signature engine dropped"
        );
        false
    });
}

/// Pool slot: takes jobs, builds the engine per player (if needed) and solves; drops idle engines
/// of older players.
fn worker(shared: Arc<Shared>, s: Limits, max: usize, idle: Duration) {
    let _guard = WorkerGuard(&shared);
    let period = (idle / 4).clamp(MIN_SWEEP, MAX_SWEEP);
    let mut engines: Vec<Slot> = Vec::new();
    let mut sweep_at = Instant::now() + period;
    loop {
        if Instant::now() >= sweep_at {
            sweep(&mut engines, &shared, idle);
            sweep_at = Instant::now() + period;
        }
        // With no engine there is nothing to check: wait for a job only.
        let job = match next(&shared, (!engines.is_empty()).then_some(sweep_at)) {
            Next::Job(job) => job,
            Next::Sweep => continue,
            Next::Exit => return,
        };
        if let Some(h) = job.entry.setup_error.get() {
            let _ = job.reply.send(Err(h.clone()));
            continue;
        }
        let mut slot = match engines.iter().position(|m| m.id == job.entry.id) {
            Some(i) => engines.remove(i),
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
                        Slot::new(&shared, &job.entry, m)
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
        let result = slot.engine.solve(job.kind, &job.input);
        slot.last_used = Instant::now();
        debug!(
            key = %job.entry.key,
            kind = job.kind.name(),
            us = t.elapsed().as_micros() as u64,
            ok = result.is_ok(),
            "signature solved"
        );
        if slot.engine.is_broken() {
            warn!(key = %job.entry.key, "signature engine exceeded a limit, dropped");
            drop(slot);
        } else {
            engines.push(slot);
            if engines.len() > max {
                engines.remove(0);
            }
        }
        let _ = job.reply.send(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` takes ~30 ms, so two calls sent together land on both slots.
    const CODE: &str = "_result.n = function(x){ var t = Date.now(); while (Date.now() - t < 30) {} return x + '!'; };\n\
        _result.sig = function(x){ if (x === 'forever') { for(;;){} } return x; };";

    fn solver(workers: usize, idle: Duration) -> Solver {
        Solver::new(Config {
            workers,
            engine_idle: idle,
            limits: Limits {
                call: Duration::from_millis(300),
                ..Limits::default()
            },
            ..Config::default()
        })
    }

    fn add(c: &Solver, key: &str) {
        let info = Info {
            sts: None,
            candidates: Vec::new(),
            preprocess_time: Duration::ZERO,
            code_len: CODE.len(),
        };
        c.store(key, CODE.into(), info);
    }

    /// Polls until `engines() == n` (true) or `within` passes (false).
    fn reaches(c: &Solver, n: usize, within: Duration) -> bool {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if c.engines() == n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        c.engines() == n
    }

    /// Solves on `key` two calls at a time until `engines() == n` (both slots built one).
    fn on_both(c: &Solver, key: &str, n: usize) {
        for _ in 0..50 {
            let a = c.send(key, Kind::N, "a").unwrap();
            let b = c.send(key, Kind::N, "b").unwrap();
            assert_eq!(a.blocking_recv().unwrap().unwrap(), "a!");
            assert_eq!(b.blocking_recv().unwrap().unwrap(), "b!");
            if c.engines() == n {
                return;
            }
        }
        panic!("engines {} ≠ {n} after 50 rounds on {key}", c.engines());
    }

    #[test]
    fn idle_engines_of_older_players_are_dropped() {
        // Long enough that A's engines are not dropped while B's are still being built.
        let c = solver(2, Duration::from_secs(1));
        add(&c, "A");
        on_both(&c, "A", 2);
        add(&c, "B");
        on_both(&c, "B", 4);
        // No more jobs: both slots must drop A on their own.
        assert!(
            reaches(&c, 2, Duration::from_secs(5)),
            "engines {} (A's not dropped)",
            c.engines()
        );
        // B (newest) stays however long it idles.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(c.engines(), 2);
        assert_eq!(c.solve_blocking("B", Kind::N, "x").unwrap(), "x!");
        assert_eq!(c.engines(), 2, "B was rebuilt");
        // A is still prepared: its engine is rebuilt on demand.
        assert_eq!(c.solve_blocking("A", Kind::N, "y").unwrap(), "y!");
        assert_eq!(c.engines(), 3);
    }

    #[test]
    fn newest_player_survives_idle_and_a_reprepare_releases_it() {
        let c = solver(2, Duration::from_millis(50));
        add(&c, "A");
        on_both(&c, "A", 2);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(c.engines(), 2);
        // Prepared again: a new entry, the old engines are no longer the newest player's.
        add(&c, "A");
        assert!(reaches(&c, 0, Duration::from_secs(5)), "{}", c.engines());
        assert_eq!(c.solve_blocking("A", Kind::N, "z").unwrap(), "z!");
        assert_eq!(c.engines(), 1);
    }

    #[test]
    fn engine_count_follows_every_drop() {
        // Broken engine.
        let c = solver(1, Duration::from_secs(3600));
        add(&c, "A");
        assert_eq!(c.solve_blocking("A", Kind::N, "x").unwrap(), "x!");
        assert_eq!(c.engines(), 1);
        let h = c.solve_blocking("A", Kind::Sig, "forever").unwrap_err();
        assert!(h.contains("time limit"), "{h}");
        assert_eq!(c.engines(), 0);

        // Evicted by the per-slot cap.
        let c = Solver::new(Config {
            workers: 1,
            max_players: 1,
            ..Config::default()
        });
        add(&c, "A");
        c.solve_blocking("A", Kind::N, "x").unwrap();
        add(&c, "B");
        c.solve_blocking("B", Kind::N, "x").unwrap();
        assert_eq!(c.engines(), 1);

        // Slot threads exit with the last solver clone.
        let c = solver(2, Duration::from_secs(3600));
        add(&c, "A");
        on_both(&c, "A", 2);
        let shared = c.inner.shared.clone();
        drop(c);
        let end = Instant::now() + Duration::from_secs(5);
        while shared.workers.load(Ordering::Relaxed) > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.workers.load(Ordering::Relaxed), 0);
        assert_eq!(shared.engines.load(Ordering::Relaxed), 0);
    }
}
