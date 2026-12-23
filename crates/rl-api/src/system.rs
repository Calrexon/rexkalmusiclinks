//! Operating system measurements for `stats.cpu` and `stats.memory`.
//!
//! **CPU** (Lavalink meaning, both 0–1):
//! - `lavalinkLoad`: this process's CPU share = Δ(process kernel + user time) /
//!   (Δwall clock × core count);
//! - `systemLoad`: the whole system = 1 − Δidle / Δtotal.
//!
//! The difference between two `stats` is taken ([`CpuMeter`]); since `stats()` is called both on
//! every WS session's tick and on REST, the previous value is returned again if less than
//! [`MIN_WINDOW`] has passed since the last measurement (a very short window is noisy).
//!
//! **Memory** (the JVM heap in Lavalink; process memory for us, bytes):
//! - Windows: `used` = working set (WorkingSetSize), `allocated` = committed private memory
//!   (PagefileUsage; the working set if that is smaller), `free` = allocated − used,
//!   `reservable` = total physical memory.
//! - Linux: `used` = VmRSS, `allocated` = VmHWM (peak RSS), `reservable` = MemTotal.
//! - Elsewhere plausible constants (the client may look at the `used/allocated` ratio; avoid 0).
//!
//! Windows system calls via `windows-sys` (GetProcessTimes, GetSystemTimes,
//! K32GetProcessMemoryInfo, GlobalMemoryStatusEx); Linux reads `/proc`.

use std::time::{Duration, Instant};

/// No new CPU measurement is taken within a shorter interval than this.
pub const MIN_WINDOW: Duration = Duration::from_secs(1);

/// Raw CPU counters (the units are only compared with each other).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawCpu {
    /// Total (kernel + user) CPU time of the process, 100 ns.
    pub process_100ns: u64,
    /// Idle time of the system (all cores; system unit).
    pub system_idle: u64,
    /// Total time of the system (idle included; same unit).
    pub system_total: u64,
}

/// Load between two samples: `(lavalinkLoad, systemLoad)`, 0–1.
pub fn load(previous: &RawCpu, now: &RawCpu, elapsed: Duration, cores: usize) -> (f64, f64) {
    let wall_100ns = elapsed.as_nanos() as f64 / 100.0 * cores.max(1) as f64;
    let process = if wall_100ns > 0.0 {
        now.process_100ns.saturating_sub(previous.process_100ns) as f64 / wall_100ns
    } else {
        0.0
    };
    let total = now.system_total.saturating_sub(previous.system_total) as f64;
    let idle = now.system_idle.saturating_sub(previous.system_idle) as f64;
    let system = if total > 0.0 { 1.0 - idle / total } else { 0.0 };
    (process.clamp(0.0, 1.0), system.clamp(0.0, 1.0))
}

/// CPU load between consecutive `stats`.
pub struct CpuMeter {
    last: Option<(Instant, RawCpu)>,
    value: (f64, f64),
}

impl Default for CpuMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuMeter {
    /// The initial sample is taken at once: the first `stats` also gives the average since the
    /// server started.
    pub fn new() -> Self {
        CpuMeter {
            last: raw_cpu().map(|h| (Instant::now(), h)),
            value: (0.0, 0.0),
        }
    }

    /// `(lavalinkLoad, systemLoad)`.
    pub fn measure(&mut self, cores: usize) -> (f64, f64) {
        let now = Instant::now();
        if let Some((t, _)) = self.last
            && now.duration_since(t) < MIN_WINDOW
        {
            return self.value;
        }
        let Some(h) = raw_cpu() else {
            return self.value;
        };
        if let Some((t, previous)) = self.last {
            self.value = load(&previous, &h, now.duration_since(t), cores);
        }
        self.last = Some((now, h));
        self.value
    }
}

/// `(free, used, allocated, reservable)` bytes.
/// Raises the soft open-file limit to the hard limit (Unix; on macOS at most 10 240). Every player
/// holds a few sockets (UDP, voice gateway, download); the usual soft limit of 1024 ran out at
/// ~250 players on Linux (load test), while the JVM raises it on its own for Lavalink. Returns
/// `(old, new)` when it changed something; `None` on Windows or if the limit is already enough.
pub fn raise_open_file_limit() -> Option<(u64, u64)> {
    open_files::raise()
}

#[cfg(unix)]
#[allow(unsafe_code)] // getrlimit / setrlimit on a local struct.
mod open_files {
    // `rlim_t` is `u64` on 64-bit targets but not everywhere.
    #[allow(clippy::unnecessary_cast)]
    pub fn raise() -> Option<(u64, u64)> {
        // SAFETY: `rlimit` is plain data; both calls only read/write it.
        unsafe {
            let mut l: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) != 0 {
                return None;
            }
            let old = l.rlim_cur;
            // macOS refuses more than OPEN_MAX (10 240) even when the hard limit is unlimited.
            let target = if cfg!(target_os = "macos") {
                l.rlim_max.min(10_240)
            } else {
                l.rlim_max
            };
            if target <= old {
                return None;
            }
            l.rlim_cur = target;
            (libc::setrlimit(libc::RLIMIT_NOFILE, &l) == 0).then_some((old as u64, target as u64))
        }
    }
}

#[cfg(not(unix))]
mod open_files {
    pub fn raise() -> Option<(u64, u64)> {
        None
    }
}

/// CPU time (kernel + user) of this process since it started, in seconds; `None` if unknown.
pub fn process_cpu_seconds() -> Option<f64> {
    raw_cpu().map(|c| c.process_100ns as f64 / 10_000_000.0)
}

pub fn memory() -> (u64, u64, u64, u64) {
    const MB: u64 = 1024 * 1024;
    let (used, allocated, reservable) = raw_memory().unwrap_or((64 * MB, 256 * MB, 1024 * MB));
    let used = used.max(1);
    let allocated = allocated.max(used);
    let reservable = reservable.max(allocated);
    (allocated - used, used, allocated, reservable)
}

/// This process's committed private memory (PrivateUsage) and working set, bytes; `None` if the
/// call fails. Windows only.
#[cfg(windows)]
pub fn process_private_and_working_set() -> Option<(u64, u64)> {
    windows::private_and_working_set()
}

#[cfg(windows)]
#[allow(unsafe_code)] // Win32 calls; each one only fills local structures.
mod windows {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, GetSystemTimes,
    };

    use super::RawCpu;

    fn to_u64(f: &FILETIME) -> u64 {
        (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
    }

    const ZERO: FILETIME = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };

    pub fn raw_cpu() -> Option<RawCpu> {
        let (mut creation, mut exit, mut p_kernel, mut p_user) = (ZERO, ZERO, ZERO, ZERO);
        let (mut idle, mut kernel, mut user) = (ZERO, ZERO, ZERO);
        // SAFETY: GetCurrentProcess returns a pseudo handle (not closed); the pointers are to the
        // FILETIMEs in this frame.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut p_kernel,
                &mut p_user,
            ) != 0
                && GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0
        };
        ok.then(|| RawCpu {
            process_100ns: to_u64(&p_kernel) + to_u64(&p_user),
            system_idle: to_u64(&idle),
            // GetSystemTimes: kernel time includes idle time.
            system_total: to_u64(&kernel) + to_u64(&user),
        })
    }

    /// `(working set, committed private memory, physical total)`.
    pub fn raw_memory() -> Option<(u64, u64, u64)> {
        // SAFETY: the structures are zero-initialized and passed with their `cb`/`dwLength` sizes.
        unsafe {
            let mut s: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            s.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut s, s.cb) == 0 {
                return None;
            }
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            let total = if GlobalMemoryStatusEx(&mut m) != 0 {
                m.ullTotalPhys
            } else {
                0
            };
            Some((s.WorkingSetSize as u64, s.PagefileUsage as u64, total))
        }
    }

    pub fn private_and_working_set() -> Option<(u64, u64)> {
        // SAFETY: the structure is zero-initialized and passed with its `cb` size; the EX layout
        // starts with the plain one.
        unsafe {
            let mut s: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            s.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let p = &mut s as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), p, s.cb) == 0 {
                return None;
            }
            Some((s.PrivateUsage as u64, s.WorkingSetSize as u64))
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::RawCpu;

    /// `/proc` clock tick (USER_HZ; practically always 100 on Linux).
    const TICK_100NS: u64 = 10_000_000 / 100;

    pub fn raw_cpu() -> Option<RawCpu> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        // After `(name)`: 0 = state (field 3) … 11 = utime (14th), 12 = stime (15th).
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        let system = std::fs::read_to_string("/proc/stat").ok()?;
        let cpu: Vec<u64> = system
            .lines()
            .next()?
            .strip_prefix("cpu ")?
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        // user nice system idle iowait irq softirq steal (guests are included in user).
        let total: u64 = cpu.iter().take(8).sum();
        let idle = cpu.get(3)? + cpu.get(4).copied().unwrap_or(0);
        Some(RawCpu {
            process_100ns: (utime + stime) * TICK_100NS,
            system_idle: idle,
            system_total: total,
        })
    }

    fn kb(text: &str, key: &str) -> Option<u64> {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    }

    pub fn raw_memory() -> Option<(u64, u64, u64)> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let rss = kb(&status, "VmRSS:")?;
        let peak = kb(&status, "VmHWM:").unwrap_or(rss);
        let total = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| kb(&m, "MemTotal:"))
            .unwrap_or(0);
        Some((rss, peak, total))
    }
}

/// macOS: process CPU time and peak resident size from `getrusage`, physical memory from
/// `sysctl hw.memsize`. The system-wide load is not read (reported as 0).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // libc calls; each only fills local structs.
mod macos {
    use super::RawCpu;

    fn usage() -> Option<libc::rusage> {
        // SAFETY: `rusage` is plain data; getrusage fills it.
        unsafe {
            let mut u: libc::rusage = std::mem::zeroed();
            (libc::getrusage(libc::RUSAGE_SELF, &mut u) == 0).then_some(u)
        }
    }

    pub fn raw_cpu() -> Option<RawCpu> {
        let u = usage()?;
        let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        Some(RawCpu {
            process_100ns: (micros(u.ru_utime) + micros(u.ru_stime)) * 10,
            system_idle: 0,
            system_total: 0,
        })
    }

    pub fn raw_memory() -> Option<(u64, u64, u64)> {
        // On macOS `ru_maxrss` is in bytes (peak resident size).
        let rss = usage()?.ru_maxrss as u64;
        let mut total: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: the name is a NUL-terminated literal; `total`/`len` are valid for writing.
        let ok = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut total).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) == 0
        };
        Some((rss, rss, if ok { total } else { rss }))
    }
}

#[cfg(windows)]
use windows::{raw_cpu, raw_memory};

#[cfg(target_os = "linux")]
use linux::{raw_cpu, raw_memory};

#[cfg(target_os = "macos")]
use macos::{raw_cpu, raw_memory};

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn raw_cpu() -> Option<RawCpu> {
    None
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn raw_memory() -> Option<(u64, u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_calculation() {
        let a = RawCpu {
            process_100ns: 0,
            system_idle: 1000,
            system_total: 2000,
        };
        // 4 cores, 1 s: the process used 0.5 s of CPU = 12.5%; 250 of the system's 1000 units idle.
        let b = RawCpu {
            process_100ns: 5_000_000,
            system_idle: 1250,
            system_total: 3000,
        };
        let (l, s) = load(&a, &b, Duration::from_secs(1), 4);
        assert!((l - 0.125).abs() < 1e-9, "{l}");
        assert!((s - 0.75).abs() < 1e-9, "{s}");
        // If the counter goes back / the window is zero: 0, at most 1.
        assert_eq!(load(&b, &a, Duration::ZERO, 4), (0.0, 0.0));
        let c = RawCpu {
            process_100ns: u64::MAX / 2,
            ..b
        };
        assert_eq!(load(&a, &c, Duration::from_millis(1), 1).0, 1.0);
    }

    #[test]
    fn meter_and_memory_plausible_on_real_system() {
        let mut m = CpuMeter::new();
        // Some work so the process time grows.
        let mut x = 0u64;
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(1100) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
        std::hint::black_box(x);
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let (l, s) = m.measure(cores);
        assert!((0.0..=1.0).contains(&l) && (0.0..=1.0).contains(&s));
        #[cfg(any(windows, target_os = "linux"))]
        {
            assert!(raw_cpu().is_some());
            // One core was busy for ~1 s.
            assert!(l > 0.0, "lavalinkLoad {l}");
            assert!(s > 0.0, "systemLoad {s}");
        }
        // Same value if the window is short.
        assert_eq!(m.measure(cores), (l, s));

        let (free, used, allocated, reservable) = memory();
        assert!(used > 0 && allocated >= used && reservable >= allocated);
        assert_eq!(free + used, allocated);
        #[cfg(any(windows, target_os = "linux"))]
        {
            let (working, _, total) = raw_memory().unwrap();
            assert!(working > 1024 * 1024, "working set {working}");
            assert!(total > working);
        }
    }
}
