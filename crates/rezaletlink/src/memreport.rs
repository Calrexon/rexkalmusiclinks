//! `mem-report` feature: a `memory` log line 60 s after start and then every 10 minutes, so that
//! on a server real accumulation (live heap bytes rising) can be told apart from heap retention
//! (live bytes flat while private bytes rise), with how full the lazily purged caches are.
//!
//! A counting global allocator keeps the live heap bytes and allocation count. The heap is never
//! walked: that would lock it and stall the audio threads. Only numbers are logged.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use tracing::info;

/// The first line, after start-up has settled.
const FIRST: Duration = Duration::from_secs(60);
/// Then one line every this often.
const EVERY: Duration = Duration::from_secs(600);

static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static LIVE_ALLOCS: AtomicI64 = AtomicI64::new(0);

mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::Ordering;

    use super::{LIVE_ALLOCS, LIVE_BYTES};

    /// Wraps the system allocator (the one the program uses without the feature) and counts.
    pub struct Counting;

    #[allow(unsafe_code)] // Forwards to `System`; only adds counting.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller's contract for `alloc` is passed on unchanged.
            let p = unsafe { System.alloc(layout) };
            if !p.is_null() {
                LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
                LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            // SAFETY: as `alloc`.
            let p = unsafe { System.alloc_zeroed(layout) };
            if !p.is_null() {
                LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
                LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: `ptr` was allocated by `System` through this allocator with `layout`.
            unsafe { System.dealloc(ptr, layout) };
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
            LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: as `dealloc`; `new_size` is valid per the caller's contract.
            let p = unsafe { System.realloc(ptr, layout, new_size) };
            // On failure the old block stays allocated and unchanged.
            if !p.is_null() {
                LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
            }
            p
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;
}

/// Bytes as MB with one decimal.
fn mb(bytes: u64) -> f64 {
    (bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0
}

/// `(private, working set)` in MB; `None` where it is not measured (not Windows) or the call fails.
#[cfg(windows)]
fn os_memory() -> Option<(f64, f64)> {
    rl_api::system::process_private_and_working_set().map(|(p, w)| (mb(p), mb(w)))
}

#[cfg(not(windows))]
fn os_memory() -> Option<(f64, f64)> {
    None
}

/// Logs one `memory` line now.
fn line(youtube: &rl_youtube::youtube::YouTube, observer: &rl_api::Observer) {
    let live = LIVE_BYTES.load(Ordering::Relaxed).max(0) as u64;
    let allocs = LIVE_ALLOCS.load(Ordering::Relaxed).max(0);
    let os = os_memory();
    let (heads, head_bytes) = rl_youtube::download::head_cache_usage();
    let (players, playing) = observer.player_counts();
    info!(
        rust_live_mb = mb(live),
        rust_live_allocs = allocs,
        private_mb = os.map(|o| o.0),
        working_set_mb = os.map(|o| o.1),
        engines = youtube.signature_engines().unwrap_or(0),
        head_cache_entries = heads,
        head_cache_mb = mb(head_bytes as u64),
        source_cache_entries = rl_sources::cache_entries(),
        players,
        playing,
        "memory"
    );
}

/// Starts the reporter: the first line after [`FIRST`], then every [`EVERY`].
pub fn spawn(youtube: rl_youtube::youtube::YouTube, observer: rl_api::Observer) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + FIRST, EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            line(&youtube, &observer);
        }
    });
}
