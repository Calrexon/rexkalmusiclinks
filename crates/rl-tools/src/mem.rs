//! Memory measurement for `rl-tools load`: every 10 s one `"type": "mem"` JSON line with the
//! process's OS counters (private bytes, working set, handles, threads) and the cumulative number
//! of track starts. With the `alloc-count` feature a counting global allocator also reports the
//! live heap bytes and live allocation count, which separates a leak (live bytes rise) from heap
//! fragmentation (live bytes flat, private bytes rise).

#[cfg(feature = "alloc-count")]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;

#[cfg(feature = "alloc-count")]
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicI64, Ordering};

    pub static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
    pub static LIVE_ALLOCS: AtomicI64 = AtomicI64::new(0);

    /// Wraps the system allocator (the default Windows heap, as in production) and counts.
    pub struct Counting;

    #[allow(unsafe_code)] // Forwards to `System`; only adds counting.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(layout) };
            if !p.is_null() {
                LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
                LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { System.alloc_zeroed(layout) };
            if !p.is_null() {
                LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
                LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
            LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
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

/// OS counters of this process: `(private_bytes, working_set, handles, threads)`.
#[cfg(windows)]
#[allow(unsafe_code)] // Win32 calls on the own process; each only fills local structs.
fn os_counters() -> (u64, u64, u64, u64) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount,
    };

    unsafe {
        let process = GetCurrentProcess();
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let (private, working_set) = if K32GetProcessMemoryInfo(
            process,
            &mut m as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            m.cb,
        ) != 0
        {
            (m.PrivateUsage as u64, m.WorkingSetSize as u64)
        } else {
            (0, 0)
        };
        let mut handles = 0u32;
        if GetProcessHandleCount(process, &mut handles) == 0 {
            handles = 0;
        }
        let pid = GetCurrentProcessId();
        let mut threads = 0u64;
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap != INVALID_HANDLE_VALUE {
            let mut e: THREADENTRY32 = std::mem::zeroed();
            e.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut ok = Thread32First(snap, &mut e);
            while ok != 0 {
                if e.th32OwnerProcessID == pid {
                    threads += 1;
                }
                ok = Thread32Next(snap, &mut e);
            }
            CloseHandle(snap);
        }
        (private, working_set, handles as u64, threads)
    }
}

#[cfg(not(windows))]
fn os_counters() -> (u64, u64, u64, u64) {
    let (_, working_set, private, _) = rl_api::system::memory();
    (private, working_set, 0, 0)
}

/// Prints one `mem` line.
fn line(t_s: u64, tracks_started: u64) {
    let (private, working_set, handles, threads) = os_counters();
    #[cfg_attr(not(feature = "alloc-count"), allow(unused_mut))]
    let mut v = json!({
        "type": "mem", "t_s": t_s,
        "private_bytes": private, "working_set": working_set,
        "handles": handles, "threads": threads, "tracks_started": tracks_started,
    });
    #[cfg(feature = "alloc-count")]
    {
        v["live_bytes"] = json!(counting::LIVE_BYTES.load(Ordering::Relaxed));
        v["live_allocs"] = json!(counting::LIVE_ALLOCS.load(Ordering::Relaxed));
    }
    println!("{v}");
}

/// Prints a `mem` line now and then every 10 s until the process exits.
/// `tracks_started` returns the cumulative number of track starts across all players.
pub fn spawn_reporter(tracks_started: impl Fn() -> u64 + Send + 'static) {
    let start = Instant::now();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tick.tick().await;
            line(start.elapsed().as_secs(), tracks_started());
        }
    });
}
