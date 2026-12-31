//! Real Linux kernel hardening:
//! - `PR_SET_NO_NEW_PRIVS` & `PR_SET_DUMPABLE=0`
//! - Unprivileged **Landlock LSM** filesystem confinement (ABI v1, Linux 5.13+) denying arbitrary
//!   host file reads & writes outside system libraries, optional fonts, and explicit allowlists
//! - Classic BPF **seccomp-bpf** syscall filter blocking privileged syscalls, `io_uring_*`,
//!   `AF_UNIX` (for isolated workers), and `AF_INET`/`AF_INET6` when outbound network is denied.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use crate::bpf::{SockFilter, build_seccomp_filter};
use crate::{OsSandboxError, OsSandboxPolicy, OsSandboxReport, SandboxProfile};

const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

// Linux io_uring & Landlock syscall numbers are identical on x86_64 and aarch64.
const SYS_IO_URING_SETUP: u32 = 425;
const SYS_IO_URING_ENTER: u32 = 426;
const SYS_IO_URING_REGISTER: u32 = 427;
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

const LANDLOCK_ALL_FS_V1: u64 = LANDLOCK_ACCESS_FS_EXECUTE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_READ_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_CHAR
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_BLOCK
    | LANDLOCK_ACCESS_FS_MAKE_SYM;

const LANDLOCK_READ_ONLY: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
const LANDLOCK_READ_WRITE: u64 = LANDLOCK_READ_ONLY
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_DIR;

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[cfg(target_arch = "x86_64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xC000_00B7;

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// Applies Linux `PR_SET_NO_NEW_PRIVS`, disables `PR_SET_DUMPABLE`, restricts filesystem via
/// Landlock LSM, and installs seccomp-bpf.
pub(crate) fn apply_hardening(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    if policy.deny_core_dumps {
        // SAFETY: `PR_SET_DUMPABLE` takes integer arguments with no pointers.
        let _ = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    }
    // SAFETY: `PR_SET_NO_NEW_PRIVS` takes constant integer flags with no pointers.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0 {
        report.no_new_privs = true;
    } else if policy.strict_kernel_sandbox {
        return Err(OsSandboxError::EnforcementFailed(format!(
            "PR_SET_NO_NEW_PRIVS failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    if policy.enforce_kernel_sandbox && report.no_new_privs {
        apply_landlock(policy, report)?;
        install_seccomp_filter(policy, report)?;
    }
    Ok(())
}

fn apply_landlock(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    let attr = LandlockRulesetAttr {
        handled_access_fs: LANDLOCK_ALL_FS_V1,
    };
    // SAFETY: `attr` matches kernel `landlock_ruleset_attr` layout for ABI v1.
    let raw_fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &raw const attr,
            size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        let unsupported = matches!(
            err.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP)
        );
        if unsupported && !policy.strict_kernel_sandbox {
            return Ok(());
        }
        return Err(OsSandboxError::EnforcementFailed(format!(
            "landlock_create_ruleset failed: {err}"
        )));
    }
    // SAFETY: `raw_fd` is a freshly created valid ruleset file descriptor.
    let ruleset = unsafe { OwnedFd::from_raw_fd(raw_fd as i32) };

    const BASE_RO: &[&str] = &[
        "/usr/lib",
        "/usr/lib64",
        "/lib",
        "/lib64",
        "/usr/share",
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf.d",
        "/proc/self",
        "/dev/urandom",
        "/dev/random",
    ];
    for p in BASE_RO {
        add_landlock_path(&ruleset, Path::new(p), LANDLOCK_READ_ONLY);
    }
    if policy.allow_system_fonts {
        for p in ["/etc/fonts", "/usr/share/fonts", "/usr/local/share/fonts"] {
            add_landlock_path(&ruleset, Path::new(p), LANDLOCK_READ_ONLY);
        }
    }
    for p in &policy.read_only_paths {
        add_landlock_path(&ruleset, p, LANDLOCK_READ_ONLY);
    }
    add_landlock_path(
        &ruleset,
        Path::new("/dev/null"),
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE,
    );
    for p in &policy.writable_paths {
        add_landlock_path(&ruleset, p, LANDLOCK_READ_WRITE);
    }

    // SAFETY: `ruleset` is valid and `PR_SET_NO_NEW_PRIVS` is already active.
    let rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) };
    if rc == 0 {
        report.landlock_applied = true;
        return Ok(());
    }
    if policy.strict_kernel_sandbox {
        return Err(OsSandboxError::EnforcementFailed(format!(
            "landlock_restrict_self failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn add_landlock_path(ruleset: &OwnedFd, path: &Path, access: u64) {
    let Ok(cpath) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    // SAFETY: Opens `path` with `O_PATH | O_CLOEXEC` solely as a Landlock rule anchor.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return;
    }
    // SAFETY: `fd` is a valid freshly opened path descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let allowed = if path.is_dir() {
        access
    } else {
        access
            & (LANDLOCK_ACCESS_FS_EXECUTE
                | LANDLOCK_ACCESS_FS_READ_FILE
                | LANDLOCK_ACCESS_FS_WRITE_FILE)
    };
    let rule = LandlockPathBeneathAttr {
        allowed_access: allowed,
        parent_fd: owned.as_raw_fd(),
    };
    // SAFETY: `ruleset` and `rule.parent_fd` are valid descriptors for this syscall.
    let _ = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const rule,
            0u32,
        )
    };
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn blocked_syscalls() -> &'static [u32] {
    &[
        libc::SYS_ptrace as u32,
        libc::SYS_mount as u32,
        libc::SYS_umount2 as u32,
        libc::SYS_kexec_load as u32,
        libc::SYS_reboot as u32,
        libc::SYS_init_module as u32,
        libc::SYS_finit_module as u32,
        libc::SYS_delete_module as u32,
        libc::SYS_bpf as u32,
        libc::SYS_userfaultfd as u32,
        libc::SYS_process_vm_readv as u32,
        libc::SYS_process_vm_writev as u32,
        libc::SYS_execve as u32,
        libc::SYS_execveat as u32,
        libc::SYS_chroot as u32,
        libc::SYS_pivot_root as u32,
        libc::SYS_swapon as u32,
        libc::SYS_swapoff as u32,
        libc::SYS_setns as u32,
        libc::SYS_unshare as u32,
        SYS_IO_URING_SETUP,
        SYS_IO_URING_ENTER,
        SYS_IO_URING_REGISTER,
    ]
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn build_seccomp_program(allow_outbound_network: bool, block_af_unix: bool) -> Vec<SockFilter> {
    let mut blocked_families = Vec::new();
    if !allow_outbound_network {
        blocked_families.push(libc::AF_INET as u32);
        blocked_families.push(libc::AF_INET6 as u32);
    }
    if block_af_unix {
        blocked_families.push(libc::AF_UNIX as u32);
    }
    build_seccomp_filter(
        EXPECTED_AUDIT_ARCH,
        blocked_syscalls(),
        libc::SYS_socket as u32,
        &blocked_families,
        libc::EPERM as u32,
    )
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn install_seccomp_filter(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    let block_af_unix = matches!(
        policy.profile,
        SandboxProfile::ExtensionWorker | SandboxProfile::PageRenderer
    );
    let filter = build_seccomp_program(policy.allow_outbound_network, block_af_unix);
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    // SAFETY: `prog` points to a valid BPF instruction slice for the duration of the `prctl` call
    // and `PR_SET_NO_NEW_PRIVS` was already set.
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            (&raw const prog) as libc::c_ulong,
            0,
            0,
        )
    };
    if rc == 0 {
        report.seccomp_applied = true;
        return Ok(());
    }
    if policy.strict_kernel_sandbox {
        return Err(OsSandboxError::EnforcementFailed(format!(
            "PR_SET_SECCOMP failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn install_seccomp_filter(
    _policy: &OsSandboxPolicy,
    _report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    Ok(())
}
