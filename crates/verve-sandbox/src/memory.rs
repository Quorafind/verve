//! Unix process memory primitives: system page size, physical page reclamation (`madvise`),
//! and live physical memory footprint sampling (macOS `proc_pid_rusage` / Linux `/proc/self/statm`).

use std::ffi::c_void;
use std::sync::OnceLock;

/// Returns the host OS virtual memory page size in bytes (power of two, at least 4096).
pub fn page_size() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory preconditions and returns `-1` on error.
        let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(raw)
            .ok()
            .filter(|&n| n.is_power_of_two() && n >= 4096)
            .unwrap_or(4096)
    })
}

/// Advises the kernel that the physical pages backing `[addr, addr + len)` may be reclaimed
/// without releasing the virtual address range. Callers must re-initialize the pages before
/// reading them again.
///
/// # Safety
/// - `addr` must be page-aligned and point to exclusively owned, writable anonymous memory of at
///   least `len` bytes.
/// - `len` must be a multiple of [`page_size`].
/// - No live shared references or concurrent threads may read or write this range during the call.
pub unsafe fn discard_pages(addr: *mut c_void, len: usize) -> bool {
    if addr.is_null() || len == 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    let advice = libc::MADV_FREE;
    #[cfg(not(target_os = "macos"))]
    let advice = libc::MADV_DONTNEED;
    // SAFETY: Caller guarantees exclusive ownership and page alignment for `[addr, addr + len)`.
    unsafe { libc::madvise(addr, len, advice) == 0 }
}

#[cfg(target_os = "linux")]
static PROC_STATM: OnceLock<Option<std::fs::File>> = OnceLock::new();

/// Pre-opens any procfs descriptor needed by [`current_memory_usage`] so sampling continues to
/// work after Landlock / seccomp-bpf hardening restricts filesystem `open` calls.
pub fn prime_memory_monitor() {
    #[cfg(target_os = "linux")]
    let _ = PROC_STATM.get_or_init(|| std::fs::File::open("/proc/self/statm").ok());
}

/// Returns the live physical memory usage in bytes of the process identified by `pid`
/// (macOS `proc_pid_rusage` `ri_phys_footprint`; Linux resident set size from `/proc/<pid>/statm`),
/// or `None` if unavailable or permission is denied.
pub fn process_memory_usage(pid: u32) -> Option<usize> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let c_pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: `rusage_info_v4` is a plain C struct safe to zero-initialize.
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid writable `rusage_info_v4` matching `RUSAGE_INFO_V4`.
        let rc = unsafe {
            libc::proc_pid_rusage(
                c_pid,
                libc::RUSAGE_INFO_V4,
                std::ptr::from_mut(&mut info).cast::<libc::rusage_info_t>(),
            )
        };
        if rc != 0 {
            return None;
        }
        usize::try_from(info.ri_phys_footprint).ok()
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileExt;
        let text = if pid == std::process::id()
            && let Some(Some(file)) = PROC_STATM.get()
        {
            let mut buf = [0u8; 256];
            let n = file.read_at(&mut buf, 0).ok()?;
            std::str::from_utf8(&buf[..n]).ok()?.to_owned()
        } else {
            std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?
        };
        let resident_pages = text.split_whitespace().nth(1)?.parse::<usize>().ok()?;
        resident_pages.checked_mul(page_size())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Returns the current process's live physical memory usage in bytes (macOS `ri_phys_footprint`;
/// Linux resident set size from `/proc/self/statm`), or `None` if unavailable.
pub fn current_memory_usage() -> Option<usize> {
    process_memory_usage(std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_memory_primitives_report_page_size_and_live_footprint() {
        let page = page_size();
        assert!(page.is_power_of_two() && page >= 4096);
        prime_memory_monitor();
        let used = current_memory_usage().expect("live memory usage");
        assert!(used > page, "unexpectedly small footprint: {used}");
        let by_pid = process_memory_usage(std::process::id()).expect("pid memory usage");
        assert!(by_pid > page, "unexpectedly small pid footprint: {by_pid}");
        assert!(process_memory_usage(0).is_none());
    }
}
