//! POSIX `setrlimit` resource caps shared across macOS and Linux child processes.

use crate::{OsSandboxError, OsSandboxPolicy, OsSandboxReport};

pub(crate) fn apply_rlimits(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    if policy.deny_core_dumps {
        let lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid stack-allocated `rlimit` struct for `RLIMIT_CORE`.
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) } == 0 {
            report.core_dumps_disabled = true;
        }
    }
    if let Some(max_files) = policy.max_open_files {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `current` is a valid writable `rlimit` struct.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) } == 0 {
            let capped = (max_files as libc::rlim_t).min(current.rlim_max);
            let next = libc::rlimit {
                rlim_cur: capped,
                rlim_max: current.rlim_max,
            };
            // SAFETY: `next` lowers the soft limit within the process's existing hard limit.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &next) } == 0 {
                report.open_files_capped = true;
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(max_mem) = policy.max_memory_bytes {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // `RLIMIT_AS` constrains virtual address space (shared libs, thread stacks, JIT arenas)
        // rather than physical RSS, so scale it conservatively above the physical memory budget.
        let virtual_ceiling = max_mem.saturating_mul(4).max(256 * 1024 * 1024);
        // SAFETY: `current` is a valid writable `rlimit` struct.
        if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut current) } == 0 {
            let capped = (virtual_ceiling as libc::rlim_t).min(current.rlim_max);
            let next = libc::rlimit {
                rlim_cur: capped,
                rlim_max: current.rlim_max,
            };
            // SAFETY: `next` lowers `RLIMIT_AS` within the existing hard limit.
            if unsafe { libc::setrlimit(libc::RLIMIT_AS, &next) } == 0 {
                report.memory_capped = true;
            }
        }
    }
    Ok(())
}
