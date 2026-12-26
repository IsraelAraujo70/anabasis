//! `-Xmx<size>`: a limit on the memory of the process (ARCHITECTURE.md, "The memory limit"). A thread
//! asks the system what the process holds and ends it when that is too much, so the limit holds wherever
//! the memory goes, and neither the engine nor the allocator counts anything.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub struct Limit {
    /// The option as it was given: `-Xmx4g`
    pub option: String,
    pub bytes: u64,
}

impl Limit {
    /// The JVM's syntax: a positive whole number, decimal or after `0x`, then `k`, `m`, `g`, `t` or
    /// nothing (bytes), in either case.
    pub fn parse(option: &str) -> Option<Limit> {
        let size = option.strip_prefix("-Xmx")?.to_ascii_lowercase();
        let (size, radix) = size.strip_prefix("0x").map_or((size.as_str(), 10), |hex| (hex, 16));
        let (digits, unit) = size.split_at(size.find(|c: char| !c.is_digit(radix)).unwrap_or(size.len()));
        let power = ["", "k", "m", "g", "t"].iter().position(|u| *u == unit)?;
        let bytes = u64::from_str_radix(digits, radix).ok()?.checked_mul(1 << (10 * power))?;
        (bytes > 0).then(|| Limit { option: option.to_string(), bytes })
    }
}

static LIFTED: AtomicBool = AtomicBool::new(false);

/// The run has its result and is about to print it: from here on the limit does not end the process.
pub fn lift() {
    LIFTED.store(true, Ordering::SeqCst);
}

/// The limit does not end the process while this is held: for output that must not be cut short. It is
/// the lock of standard output (a thread may take it twice), so every `Host::print` holds it.
pub fn hold() -> std::io::StdoutLock<'static> {
    std::io::stdout().lock()
}

/// Starts the thread that, once the process holds more than `limit` bytes, calls `report` and ends the
/// process with the status it returns.
pub fn watch(limit: u64, report: impl FnOnce() -> i32 + Send + 'static) {
    // Faster than a process fills new memory: the next look comes before the room that is left is gone.
    const BYTES_PER_MS: u64 = 16 << 20;
    std::thread::spawn(move || {
        let mut bytes = 0;
        while bytes <= limit {
            std::thread::sleep(Duration::from_millis(((limit - bytes) / BYTES_PER_MS).clamp(1, 100)));
            bytes = used().unwrap_or(bytes);
        }
        // A result is printed after `lift`: either it has not begun and now never will, or it is left alone.
        let mut out = hold();
        if !LIFTED.load(Ordering::SeqCst) {
            let code = report();
            let _ = out.flush();
            crate::host::exit_now(code);
        }
    });
}

/// The bytes the process holds, None where the system does not say: resident or swapped out.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn used() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = |field| status.lines().find_map(|l| l.strip_prefix(field))?.split_whitespace().next()?.parse::<u64>().ok();
    Some((kb("VmRSS:")? + kb("VmSwap:").unwrap_or(0)) << 10)
}

/// The bytes the process holds: its footprint, which includes what is compressed or swapped out.
#[cfg(target_os = "macos")]
pub fn used() -> Option<u64> {
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, info: *mut [u64; 12]) -> i32;
    }
    let mut info = [0; 12];
    // SAFETY: flavor 0 fills a `rusage_info_v0`, twelve 64-bit words; `ri_phys_footprint` is the tenth
    (unsafe { proc_pid_rusage(std::process::id() as i32, 0, &mut info) } == 0).then_some(info[9])
}

/// The bytes the process holds: its working set.
#[cfg(windows)]
pub fn used() -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct Counters([u32; 2], [usize; 8]);
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
    }
    let mut c = Counters::default();
    // SAFETY: `Counters` is `PROCESS_MEMORY_COUNTERS`; `WorkingSetSize` is the second of its sizes
    (unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, std::mem::size_of::<Counters>() as u32) } != 0).then_some(c.1[1] as u64)
}

static RECLAIM_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// anabasis: registers a binary-level allocator reclaim hook (for example
/// `reclaim_mimalloc` when the binary installs `mimalloc` as global allocator).
pub fn set_reclaim(f: fn()) {
    let _ = RECLAIM_HOOK.set(f);
}

/// anabasis: synchronously purges abandoned mimalloc worker segments and arenas
/// back to the OS. Only call from a binary that links `mimalloc`.
#[cfg(target_env = "musl")]
pub fn reclaim_mimalloc() {
    extern "C" {
        fn mi_collect(force: bool);
    }
    // SAFETY: `mi_collect(true)` is thread-safe in mimalloc and purges
    // abandoned worker segments and arenas back to the OS.
    unsafe {
        mi_collect(true);
    }
}

/// anabasis: asks the allocator to return freed heap pages to the OS so
/// retained pages from a finished check do not count against the next check's
/// memory ceiling.
pub fn reclaim() {
    if let Some(f) = RECLAIM_HOOK.get() {
        f();
        return;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and releases free
        // pages from arenas back to the OS.
        unsafe {
            malloc_trim(0);
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut core::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: passing NULL relieves pressure across all default malloc zones.
        unsafe {
            malloc_zone_pressure_relief(core::ptr::null_mut(), 0);
        }
    }
    #[cfg(windows)]
    {
        extern "system" {
            fn GetProcessHeap() -> isize;
            fn HeapCompact(heap: isize, flags: u32) -> usize;
        }
        // SAFETY: `HeapCompact` coalesces and decommits free blocks in the
        // default process heap without evicting live pages from WorkingSetSize.
        unsafe {
            let heap = GetProcessHeap();
            if heap != 0 {
                HeapCompact(heap, 0);
            }
        }
    }
}
