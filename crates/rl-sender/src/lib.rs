//! 20 ms send scheduler, send thread and jitter measurement.
//!
//! Plan component: [F] (see `docs/rezaletlink-plan.md`). Three separate measurements are kept per
//! packet, so the source of a stutter can be told apart:
//! - **wakeup latency**: actual wakeup − target time (scheduler),
//! - **send duration**: duration of the `send_to` call (operating system / network stack),
//! - **send interval**: this send − previous send (what the listener hears; this is the "stutter").
//!
//! **Shared scheduler:** there is no thread per connection. Connections are distributed over the
//! scheduler threads of a pool that uses the same `interval`/`spin` (to the least loaded one; once
//! all of them reach [`PER_WORKER`] connections, a new one is started, up to the core count). Each
//! thread wakes up every 20 ms and sends the next packet of each of its connections in turn; the
//! fine wait (`spin`) is done once per thread, not once per connection. A thread without
//! connections sleeps without spinning (waits for a new registration).
//!
//! Targets are on an absolute schedule (`target += 20 ms`, never `now + 20 ms`): accumulated delay
//! stays visible instead of being lost. When late, packets are sent without waiting (catch-up);
//! since the RTP timestamp advances by +960 in the producer, no frame is skipped. If the queue is
//! empty, that tick counts as `nulled` (in the sense of Lavalink's `frameStats`:
//! `deficit = expected − (sent + nulled)`).
//!
//! Scheduler threads run at raised priority so that when the machine is saturated (e.g. many
//! re-encoding players) sending still wakes up on time: Windows `THREAD_PRIORITY_HIGHEST`, Linux
//! nice −10 for the thread (needs `CAP_SYS_NICE` or a matching `RLIMIT_NICE`; otherwise it stays
//! at normal priority), macOS QoS class `USER_INTERACTIVE`. Set `RL_SENDER_NORMAL_PRIORITY=1` to
//! disable (for measurements).

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Plan letters of the crate.
pub const COMPONENTS: &str = "[F]";

/// Waits until `target`: sleeps until `target − spin`, spins for the rest.
pub fn wait_until(target: Instant, spin: Duration) {
    let now = Instant::now();
    if target > now + spin {
        std::thread::sleep(target - now - spin);
    }
    while Instant::now() < target {
        std::hint::spin_loop();
    }
}

/// Histogram with bucket bounds in microseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Histogram {
    /// Upper bounds of the buckets (µs, ascending); the last bucket is unbounded.
    pub bounds: Vec<u64>,
    pub buckets: Vec<u64>,
    pub max_us: u64,
    pub count: u64,
}

impl Histogram {
    pub fn new(bounds: &[u64]) -> Self {
        Histogram {
            bounds: bounds.to_vec(),
            buckets: vec![0; bounds.len() + 1],
            max_us: 0,
            count: 0,
        }
    }

    pub fn record(&mut self, us: u64) {
        let i = self.bounds.partition_point(|&s| s <= us);
        self.buckets[i] += 1;
        self.max_us = self.max_us.max(us);
        self.count += 1;
    }

    /// Number of samples at or above `us` (rounded to a bucket bound: `us` should be a bound).
    pub fn at_or_above(&self, us: u64) -> u64 {
        let i = self.bounds.partition_point(|&s| s <= us);
        self.buckets[i..].iter().sum()
    }

    /// Readable summary: "<0.25ms:123 <0.5ms:4 ...".
    pub fn summary(&self) -> String {
        let mut v = Vec::new();
        for (i, &n) in self.buckets.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let label = match self.bounds.get(i) {
                Some(&s) => format!("<{}ms", s as f64 / 1000.0),
                None => format!(">={}ms", *self.bounds.last().unwrap() as f64 / 1000.0),
            };
            v.push(format!("{label}:{n}"));
        }
        v.join(" ")
    }
}

/// Buckets for wakeup latency and send duration (µs).
pub const LATENCY_BOUNDS: &[u64] = &[
    250, 500, 1_000, 2_000, 5_000, 10_000, 20_000, 50_000, 100_000,
];
/// Buckets for the send interval (µs); 20 ms expected.
pub const INTERVAL_BOUNDS: &[u64] = &[
    15_000, 19_000, 21_000, 25_000, 30_000, 40_000, 60_000, 100_000, 200_000, 400_000,
];

/// Statistics of a connection on the send thread.
#[derive(Debug, Clone)]
pub struct Stats {
    pub started: Instant,
    /// When this snapshot was taken (the expected frame count is computed from it).
    pub taken_at: Instant,
    pub sent: u64,
    pub nulled: u64,
    /// Number of ticks (expected frames).
    pub ticks: u64,
    pub wakeup: Histogram,
    pub send: Histogram,
    pub interval: Histogram,
    /// Longest run of packets sent back to back (without waiting) after being late.
    pub longest_catchup: u64,
    /// Schedule rebuilds after falling behind by seconds.
    pub reschedules: u64,
    pub send_errors: u64,
}

impl Stats {
    fn new() -> Self {
        let now = Instant::now();
        Stats {
            started: now,
            taken_at: now,
            sent: 0,
            nulled: 0,
            ticks: 0,
            wakeup: Histogram::new(LATENCY_BOUNDS),
            send: Histogram::new(LATENCY_BOUNDS),
            interval: Histogram::new(INTERVAL_BOUNDS),
            longest_catchup: 0,
            reschedules: 0,
            send_errors: 0,
        }
    }

    /// Deficit in the Lavalink sense: expected from elapsed time − (sent + nulled).
    pub fn deficit(&self, interval: Duration) -> i64 {
        let expected = ((self.taken_at - self.started).as_micros() / interval.as_micros()) as i64;
        expected - (self.sent + self.nulled) as i64
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub interval: Duration,
    /// Final part of the wait that is spun.
    pub spin: Duration,
    /// Queue depth (number of frames prepared ahead).
    pub depth: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            interval: Duration::from_millis(20),
            spin: tuning().spin,
            depth: 3,
        }
    }
}

/// Maximum connections per scheduler thread (after that a new thread is started).
pub const PER_WORKER: usize = 100;
/// At most this many retries on `WouldBlock` (so one socket does not hold up the others).
const MAX_RETRIES: u32 = 64;

/// The packets of a connection waiting to be sent (at most `depth`). A lock instead of a channel:
/// [`Sender::flush`] knows exactly how many packets it took back, so the producer can rewind its
/// RTP sequence and timestamp by that many and the listener sees no gap.
struct Queue {
    packets: Mutex<VecDeque<Vec<u8>>>,
    depth: usize,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Vec<u8>>> {
        self.packets.lock().unwrap_or_else(|z| z.into_inner())
    }
}

/// A connection registered with the send scheduler.
pub struct Sender {
    queue: Arc<Queue>,
    stats: Arc<Mutex<Stats>>,
    stop_flag: Arc<AtomicBool>,
    /// Signalled once when the connection leaves the scheduler (after the last stats write).
    exited: Option<Receiver<()>>,
    pub config: Config,
}

impl Sender {
    /// Registers the connection with the shared scheduler. `socket` may be non-blocking:
    /// `WouldBlock` is retried.
    pub fn start(socket: Arc<UdpSocket>, target: SocketAddr, config: Config) -> Self {
        let queue = Arc::new(Queue {
            packets: Mutex::new(VecDeque::with_capacity(config.depth)),
            depth: config.depth,
        });
        let stats = Arc::new(Mutex::new(Stats::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (exited_tx, exited) = mpsc::channel();
        pool().register(
            config,
            Entry {
                socket,
                target,
                queue: queue.clone(),
                shared: stats.clone(),
                stop: stop_flag.clone(),
                exited: exited_tx,
                stats: Stats::new(),
                last_send: None,
            },
        );
        Sender {
            queue,
            stats,
            stop_flag,
            exited: Some(exited),
            config,
        }
    }

    /// Current number of scheduler threads (for diagnostics and testing).
    pub fn thread_count() -> usize {
        pool().count()
    }

    /// Pushes the packet if there is room in the queue; if full, gives the packet back.
    pub fn push(&self, packet: Vec<u8>) -> Result<(), Vec<u8>> {
        let mut q = self.queue.lock();
        if q.len() >= self.queue.depth {
            return Err(packet);
        }
        q.push_back(packet);
        Ok(())
    }

    /// Drops every packet not yet sent and returns how many (a packet the scheduler has already
    /// taken counts as sent). For seek / skip / stop: the queued audio would only delay the new.
    pub fn flush(&self) -> usize {
        let mut q = self.queue.lock();
        let n = q.len();
        q.clear();
        n
    }

    /// Takes every packet not yet sent out of the queue (oldest first); [`Sender::push`] them
    /// back in the same order to undo.
    pub fn take_queued(&self) -> Vec<Vec<u8>> {
        self.queue.lock().drain(..).collect()
    }

    /// Latest snapshot (the thread writes it once per second).
    pub fn stats(&self) -> Stats {
        self.stats.lock().unwrap().clone()
    }

    /// Removes the connection from the scheduler and returns the final stats (waits at most 1 s).
    pub fn stop(mut self) -> Stats {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(c) = self.exited.take() {
            let _ = c.recv_timeout(Duration::from_secs(1));
        }
        self.stats()
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

/// State of a connection in the scheduler.
struct Entry {
    socket: Arc<UdpSocket>,
    target: SocketAddr,
    queue: Arc<Queue>,
    shared: Arc<Mutex<Stats>>,
    stop: Arc<AtomicBool>,
    exited: mpsc::Sender<()>,
    stats: Stats,
    last_send: Option<Instant>,
}

impl Entry {
    fn publish(&mut self) {
        self.stats.taken_at = Instant::now();
        *self.shared.lock().unwrap_or_else(|z| z.into_inner()) = self.stats.clone();
    }

    /// One tick: send the next packet (or count `nulled`). `false`: the connection is done.
    fn tick(&mut self, late: Duration, catchup: u64) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let stats = &mut self.stats;
        stats.wakeup.record(late.as_micros() as u64);
        stats.longest_catchup = stats.longest_catchup.max(catchup);
        stats.ticks += 1;
        let next = self.queue.lock().pop_front();
        match next {
            Some(packet) => {
                let t0 = Instant::now();
                let mut retries = 0;
                loop {
                    match self.socket.send_to(&packet, self.target) {
                        Ok(_) => break,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && retries < MAX_RETRIES =>
                        {
                            retries += 1;
                            std::hint::spin_loop()
                        }
                        Err(_) => {
                            stats.send_errors += 1;
                            break;
                        }
                    }
                }
                let t1 = Instant::now();
                stats.send.record((t1 - t0).as_micros() as u64);
                if let Some(s) = self.last_send {
                    stats.interval.record((t1 - s).as_micros() as u64);
                }
                self.last_send = Some(t1);
                stats.sent += 1;
                true
            }
            None => {
                stats.nulled += 1;
                true
            }
        }
    }

    fn finish(mut self) {
        self.publish();
        let _ = self.exited.send(());
    }
}

/// Registration channel and load counter of a scheduler thread.
struct Worker {
    register: mpsc::Sender<Entry>,
    load: Arc<AtomicUsize>,
}

/// Scheduler threads per (`interval`, `spin`).
#[derive(Default)]
struct Pool {
    groups: Mutex<HashMap<(Duration, Duration), Vec<Worker>>>,
}

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(Pool::default)
}

impl Pool {
    fn count(&self) -> usize {
        self.groups
            .lock()
            .unwrap_or_else(|z| z.into_inner())
            .values()
            .map(Vec::len)
            .sum()
    }

    fn register(&self, config: Config, entry: Entry) {
        let mut g = self.groups.lock().unwrap_or_else(|z| z.into_inner());
        let workers = g.entry((config.interval, config.spin)).or_default();
        let max = std::thread::available_parallelism().map_or(4, |n| n.get());
        let chosen = workers
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| w.load.load(Ordering::Relaxed))
            .map(|(n, w)| (n, w.load.load(Ordering::Relaxed)));
        let n = match chosen {
            Some((n, load)) if load < tuning().per_worker || workers.len() >= max => n,
            _ => {
                let (tx, rx) = mpsc::channel();
                let load = Arc::new(AtomicUsize::new(0));
                let l2 = load.clone();
                let index = workers.len();
                std::thread::Builder::new()
                    .name(format!("rl-sender-{index}"))
                    .spawn(move || scheduler(config, rx, l2))
                    .expect("failed to start send thread");
                workers.push(Worker { register: tx, load });
                workers.len() - 1
            }
        };
        let w = &workers[n];
        w.load.fetch_add(1, Ordering::Relaxed);
        if let Err(mpsc::SendError(e)) = w.register.send(entry) {
            // The thread has died (should not happen): treat the connection as finished at once.
            w.load.fetch_sub(1, Ordering::Relaxed);
            e.finish();
        }
    }
}

/// How long before the target the scheduler stops sleeping and spins. Windows: `thread::sleep`
/// uses a high-resolution waitable timer (Rust ≥ 1.75) and wakes at most ~1.3 ms late; 250 µs of
/// spin keeps the send interval as tight as the old 1.5 ms did (load test, 1000 players: longest
/// interval 23.5 vs 23.8 ms) at a third of the CPU (0.26 vs 0.77 cores; with 10 scheduler threads
/// the 1.5 ms spin alone was ~0.75 cores). Linux sleeps precisely once the thread's timer slack is
/// lowered (done when the scheduler thread starts). Override: `RL_SENDER_SPIN_US`.
#[cfg(any(windows, target_os = "linux"))]
pub const DEFAULT_SPIN: Duration = Duration::from_micros(250);
#[cfg(not(any(windows, target_os = "linux")))]
pub const DEFAULT_SPIN: Duration = Duration::from_micros(500);

/// Defaults that can be overridden from the environment (for measurements on a given machine):
/// `RL_SENDER_SPIN_US` (spin before each send round) and `RL_SENDER_PER_WORKER` (connections per
/// scheduler thread before another one is started).
struct Tuning {
    spin: Duration,
    per_worker: usize,
}

fn tuning() -> &'static Tuning {
    static T: OnceLock<Tuning> = OnceLock::new();
    T.get_or_init(|| {
        let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Tuning {
            spin: env("RL_SENDER_SPIN_US").map_or(DEFAULT_SPIN, Duration::from_micros),
            per_worker: env("RL_SENDER_PER_WORKER").map_or(PER_WORKER, |n| (n as usize).max(1)),
        }
    })
}

/// Raises the calling thread's priority (see the module docs). Returns whether it did.
fn raise_priority() -> bool {
    if std::env::var_os("RL_SENDER_NORMAL_PRIORITY").is_some_and(|v| v == "1") {
        return false;
    }
    os::raise_current_thread_priority()
}

#[cfg(windows)]
#[allow(unsafe_code)] // One Win32 call on the current thread's pseudo handle.
mod os {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };

    pub fn raise_current_thread_priority() -> bool {
        // SAFETY: GetCurrentThread returns a pseudo handle for this thread (never closed).
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) != 0 }
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // libc calls on the calling thread.
mod os {
    pub fn raise_current_thread_priority() -> bool {
        // Timer slack 1 ns for this thread: sleeps end on time instead of up to 50 µs late (no
        // privilege needed), which makes the short `DEFAULT_SPIN` safe.
        // SAFETY: plain system calls with integer arguments; both apply to the calling thread.
        unsafe {
            libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong, 0, 0, 0);
            // On Linux `setpriority(PRIO_PROCESS, 0, …)` applies to the calling thread only.
            libc::setpriority(libc::PRIO_PROCESS, 0, -10) == 0
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // One libc call on the calling thread.
mod os {
    pub fn raise_current_thread_priority() -> bool {
        // SAFETY: sets the QoS class of the calling thread; no pointers involved.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
                == 0
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod os {
    pub fn raise_current_thread_priority() -> bool {
        false
    }
}

/// Scheduler thread: drives its connections on the same 20 ms schedule.
fn scheduler(config: Config, entries: Receiver<Entry>, load: Arc<AtomicUsize>) {
    let _ = raise_priority();
    let mut connections: Vec<Entry> = Vec::new();
    let mut target = Instant::now() + config.interval;
    let mut catchup = 0u64;
    let mut last_publish = Instant::now();
    loop {
        if connections.is_empty() {
            // Wait without spinning; the schedule restarts with the first registration.
            match entries.recv() {
                Ok(e) => connections.push(e),
                Err(_) => return,
            }
            target = Instant::now() + config.interval;
            catchup = 0;
        }
        while let Ok(e) = entries.try_recv() {
            connections.push(e);
        }
        wait_until(target, config.spin);
        let woke = Instant::now();
        let late = woke.saturating_duration_since(target);
        if late >= config.interval {
            catchup += 1;
        } else {
            catchup = 0;
        }
        let mut i = 0;
        while i < connections.len() {
            if connections[i].tick(late, catchup) {
                i += 1;
            } else {
                load.fetch_sub(1, Ordering::Relaxed);
                connections.swap_remove(i).finish();
            }
        }
        target += config.interval;
        // If we fell behind by seconds (e.g. the computer slept), rebuild the schedule.
        if woke > target + Duration::from_secs(2) {
            target = woke + config.interval;
            for c in &mut connections {
                c.stats.reschedules += 1;
            }
        }
        if last_publish.elapsed() >= Duration::from_secs(1) {
            for c in &mut connections {
                c.publish();
            }
            last_publish = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram() {
        let mut h = Histogram::new(&[1_000, 10_000]);
        for us in [10, 999, 1_000, 5_000, 20_000] {
            h.record(us);
        }
        assert_eq!(h.buckets, vec![2, 2, 1]);
        assert_eq!(h.at_or_above(10_000), 1);
        assert_eq!(h.max_us, 20_000);
        assert_eq!(h.summary(), "<1ms:2 <10ms:2 >=10ms:1");
    }

    #[test]
    fn send_over_local_udp() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = receiver.local_addr().unwrap();
        let sending = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let s = Sender::start(sending, addr, Config::default());
        let mut pushed = 0;
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(500) {
            if s.push(vec![pushed as u8; 10]).is_ok() {
                pushed += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let stats = s.stop();
        assert!(stats.sent >= 20, "{stats:?}");
        assert!(stats.sent as i64 >= pushed - 3);
        let mut b = [0u8; 16];
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(receiver.recv(&mut b).unwrap(), 10);
    }

    #[test]
    fn flush_returns_what_was_not_sent() {
        // A long interval (own group): the scheduler takes at most the first packet meanwhile.
        let config = Config {
            interval: Duration::from_millis(500),
            spin: Duration::from_micros(1498),
            depth: 5,
        };
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let s = Sender::start(
            Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            receiver.local_addr().unwrap(),
            config,
        );
        for i in 0..5u8 {
            s.push(vec![i]).unwrap();
        }
        assert!(s.push(vec![9]).is_err(), "queue is full at depth");
        std::thread::sleep(Duration::from_millis(50));
        let flushed = s.flush();
        assert!((4..=5).contains(&flushed), "{flushed}");
        assert_eq!(s.flush(), 0);
        assert!(s.push(vec![7]).is_ok(), "room again after a flush");
        let stats = s.stop();
        assert_eq!(stats.sent as usize + flushed, 5);
    }

    #[test]
    fn many_connections_shared_scheduler() {
        // Tests share the same pool: a separate `spin` gives us our own group.
        let config = Config {
            spin: Duration::from_micros(1499),
            ..Config::default()
        };
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = receiver.local_addr().unwrap();
        let n = PER_WORKER + 50;
        let s: Vec<_> = (0..n)
            .map(|_| {
                Sender::start(
                    Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    addr,
                    config,
                )
            })
            .collect();
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(400) {
            for x in &s {
                let _ = x.push(vec![1; 10]);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // 150 connections land on two threads (100 + 50).
        let group = pool().groups.lock().unwrap()[&(config.interval, config.spin)].len();
        assert_eq!(group, 2);
        let all_stats: Vec<_> = s.into_iter().map(Sender::stop).collect();
        for stats in &all_stats {
            assert!(stats.sent >= 15, "{stats:?}");
            assert_eq!(stats.send_errors, 0);
        }
        // All have exited: load counters are zero.
        let groups = pool().groups.lock().unwrap();
        assert!(
            groups[&(config.interval, config.spin)]
                .iter()
                .all(|w| w.load.load(Ordering::Relaxed) == 0)
        );
    }
}
