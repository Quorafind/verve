//! Unified cross-platform OS process sandbox for Verve child processes.
//!
//! Shared by webpage renderers (`--verve-renderer` via `verve-page`), Electron renderers
//! (`--verve-electron-renderer`), and Chrome extension worker/page processes (`verve-extensions`).
//!
//! Enforces real kernel-level isolation per platform:
//! - **macOS**: Apple Seatbelt (`sandbox_init`) SBPL profile enforcement + `setrlimit`
//!   (`RLIMIT_CORE`, `RLIMIT_NOFILE`) + dangerous environment variable scrubbing.
//! - **Linux**: `PR_SET_NO_NEW_PRIVS` + `PR_SET_DUMPABLE=0` + classic BPF **seccomp-bpf** filter
//!   blocking privileged syscalls and (optionally) `AF_INET`/`AF_INET6` sockets + `setrlimit`.
//! - **Windows**: Win32 Job Objects (nested pool + per-process commit/process caps +
//!   `KILL_ON_JOB_CLOSE` + `JOBOBJECT_BASIC_UI_RESTRICTIONS`) + Restricted/Low-Integrity process
//!   token hardening + dangerous environment variable scrubbing.

#[cfg(any(target_os = "linux", test))]
mod bpf;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(unix)]
pub mod memory;
pub mod shm;
pub mod surface;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub mod windows;

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};

use serde::{Deserialize, Serialize};

/// Default per-extension physical/committed memory ceiling (64 MiB).
pub const DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// Role preset selecting a conservative baseline OS sandbox policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxProfile {
    /// Untrusted web document renderer (`--verve-renderer`): zero host FS writes, system libs &
    /// fonts read-only, optional direct network denied when host network proxy is active.
    PageRenderer,
    /// Chrome extension background worker / extension page (`--verve-extension`): zero host FS
    /// writes, zero direct network (all fetches proxy through host), minimal OS surface.
    ExtensionWorker,
    /// Electron renderer child process (`--verve-electron-renderer`).
    ElectronRenderer,
}

/// Errors returned when OS sandbox initialization or enforcement fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsSandboxError {
    InvalidPolicy(String),
    EnforcementFailed(String),
}

impl fmt::Display for OsSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicy(msg) => write!(f, "invalid OS sandbox policy: {msg}"),
            Self::EnforcementFailed(msg) => write!(f, "OS sandbox enforcement failed: {msg}"),
        }
    }
}

impl std::error::Error for OsSandboxError {}

impl From<io::Error> for OsSandboxError {
    fn from(err: io::Error) -> Self {
        Self::EnforcementFailed(err.to_string())
    }
}

impl From<OsSandboxError> for io::Error {
    fn from(err: OsSandboxError) -> Self {
        io::Error::other(err.to_string())
    }
}

/// Declarative OS-level process sandbox policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsSandboxPolicy {
    pub profile: SandboxProfile,
    pub label: String,
    pub allow_outbound_network: bool,
    pub allow_system_fonts: bool,
    pub read_only_paths: Vec<PathBuf>,
    pub writable_paths: Vec<PathBuf>,
    pub max_open_files: Option<u64>,
    pub max_memory_bytes: Option<u64>,
    pub max_processes: Option<u32>,
    pub deny_core_dumps: bool,
    pub scrub_dangerous_env: bool,
    pub kill_on_job_close: bool,
    pub restrict_ui: bool,
    pub lower_token_integrity: bool,
    pub enforce_kernel_sandbox: bool,
    /// When true, fails if kernel sandboxing (e.g. macOS Seatbelt) cannot be nested inside an
    /// already-confined outer sandbox. When false, treats an existing outer Seatbelt confinement
    /// as acceptable while still reporting `seatbelt_already_confined = true`.
    pub strict_kernel_sandbox: bool,
}

impl OsSandboxPolicy {
    /// Conservative baseline policy for a web document renderer (`--verve-renderer`).
    pub fn for_page_renderer(max_memory_bytes: Option<u64>, allow_outbound_network: bool) -> Self {
        Self {
            profile: SandboxProfile::PageRenderer,
            label: "verve-page-renderer".to_owned(),
            allow_outbound_network,
            allow_system_fonts: true,
            read_only_paths: Vec::new(),
            writable_paths: Vec::new(),
            max_open_files: Some(512),
            max_memory_bytes,
            max_processes: Some(1),
            deny_core_dumps: true,
            scrub_dangerous_env: true,
            kill_on_job_close: false,
            restrict_ui: true,
            lower_token_integrity: true,
            enforce_kernel_sandbox: true,
            strict_kernel_sandbox: false,
        }
    }

    /// Conservative baseline policy for a Chrome extension worker or extension page process,
    /// enforcing [`DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES`] (64 MiB).
    pub fn for_extension_worker(label: impl Into<String>, allow_outbound_network: bool) -> Self {
        Self::for_extension_worker_with_limit(
            label,
            allow_outbound_network,
            DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES,
        )
    }

    /// Conservative baseline policy for a Chrome extension worker with an explicit per-extension
    /// memory ceiling in bytes.
    pub fn for_extension_worker_with_limit(
        label: impl Into<String>,
        allow_outbound_network: bool,
        max_memory_bytes: u64,
    ) -> Self {
        Self {
            profile: SandboxProfile::ExtensionWorker,
            label: label.into(),
            allow_outbound_network,
            allow_system_fonts: false,
            read_only_paths: Vec::new(),
            writable_paths: Vec::new(),
            max_open_files: Some(256),
            max_memory_bytes: Some(max_memory_bytes),
            max_processes: Some(1),
            deny_core_dumps: true,
            scrub_dangerous_env: true,
            kill_on_job_close: true,
            restrict_ui: true,
            lower_token_integrity: true,
            enforce_kernel_sandbox: true,
            strict_kernel_sandbox: false,
        }
    }

    /// Conservative baseline policy for an Electron renderer process.
    pub fn for_electron_renderer(label: impl Into<String>, allow_outbound_network: bool) -> Self {
        Self {
            profile: SandboxProfile::ElectronRenderer,
            label: label.into(),
            allow_outbound_network,
            allow_system_fonts: true,
            read_only_paths: Vec::new(),
            writable_paths: Vec::new(),
            max_open_files: Some(512),
            max_memory_bytes: None,
            max_processes: Some(1),
            deny_core_dumps: true,
            scrub_dangerous_env: true,
            kill_on_job_close: false,
            restrict_ui: true,
            lower_token_integrity: false,
            enforce_kernel_sandbox: true,
            strict_kernel_sandbox: false,
        }
    }

    /// Generates an Apple Seatbelt SBPL profile matching this policy, scoping `mach-lookup`
    /// strictly to the minimum system services required by `self.profile`.
    pub fn macos_seatbelt_profile(&self) -> String {
        let mut sbpl = String::from("(version 1)\n(deny default)\n");
        sbpl.push_str("(allow process-info* (target self))\n");
        sbpl.push_str("(allow sysctl-read)\n");
        sbpl.push_str(
            "(allow mach-lookup \
                (global-name \"com.apple.system.logger\") \
                (global-name \"com.apple.system.notification_center\") \
                (global-name \"com.apple.cfprefsd.daemon\") \
                (global-name \"com.apple.cfprefsd.agent\"))\n",
        );
        if self.allow_system_fonts {
            sbpl.push_str(
                "(allow mach-lookup \
                    (global-name \"com.apple.fonts\") \
                    (global-name \"com.apple.FontObjectsServer\") \
                    (global-name \"com.apple.CoreServices.coreservicesd\") \
                    (global-name \"com.apple.lsd.mapdb\") \
                    (global-name \"com.apple.windowserver.active\"))\n",
            );
        }
        if matches!(
            self.profile,
            SandboxProfile::PageRenderer | SandboxProfile::ElectronRenderer
        ) {
            sbpl.push_str(
                "(allow iokit-open (iokit-user-client-class \"IOSurfaceRootUserClient\"))\n",
            );
        }
        sbpl.push_str("(allow file-read-metadata)\n");
        sbpl.push_str(
            "(allow file-read* \
                (subpath \"/usr/lib\") \
                (subpath \"/usr/share\") \
                (subpath \"/System/Library\") \
                (subpath \"/private/var/db/timezone\") \
                (literal \"/dev/null\") \
                (literal \"/dev/urandom\") \
                (literal \"/dev/random\"))\n",
        );
        sbpl.push_str("(allow file-write* (literal \"/dev/null\"))\n");
        sbpl.push_str("(allow file-ioctl (literal \"/dev/null\") (literal \"/dev/urandom\"))\n");
        if self.allow_system_fonts {
            sbpl.push_str(
                "(allow file-read* \
                    (subpath \"/Library/Fonts\") \
                    (subpath \"/System/Library/Fonts\") \
                    (subpath \"/System/Library/AssetsV2\"))\n",
            );
        }
        for path in &self.read_only_paths {
            let escaped = escape_sbpl(&path.to_string_lossy());
            sbpl.push_str(&format!("(allow file-read* (subpath \"{escaped}\"))\n"));
        }
        for path in &self.writable_paths {
            let escaped = escape_sbpl(&path.to_string_lossy());
            sbpl.push_str(&format!(
                "(allow file-read* file-write* (subpath \"{escaped}\"))\n"
            ));
        }
        if self.allow_outbound_network {
            sbpl.push_str("(allow network-outbound)\n");
        } else {
            sbpl.push_str("(deny network*)\n");
        }
        sbpl
    }
}

/// RAII handle holding host-side OS sandbox resources attached to a spawned child process (such
/// as a Win32 Job Object configured with `KILL_ON_JOB_CLOSE`). Keep this guard alive for the
/// lifetime of the child process.
#[derive(Debug, Default)]
pub struct ChildSandboxGuard {
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl ChildSandboxGuard {
    /// Samples live OS physical/committed memory usage in bytes for the attached child process.
    ///
    /// - **Windows**: queries the attached Win32 Job Object's exact committed memory.
    /// - **macOS**: queries `proc_pid_rusage(pid, RUSAGE_INFO_V4)` (`ri_phys_footprint`).
    /// - **Linux**: queries resident set size from `/proc/<pid>/statm`.
    pub fn memory_bytes(&self, pid: u32) -> Option<u64> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if let Some(job) = self.job.as_ref()
                && let Some(bytes) = windows::query_job_memory_usage(job.as_raw_handle())
            {
                return Some(bytes as u64);
            }
            let _ = pid;
            None
        }
        #[cfg(unix)]
        {
            memory::process_memory_usage(pid).map(|b| b as u64)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            None
        }
    }
}

/// Queries live OS physical memory usage in bytes for an arbitrary process ID when supported.
pub fn process_memory_bytes(pid: u32) -> Option<u64> {
    #[cfg(unix)]
    {
        memory::process_memory_usage(pid).map(|b| b as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Queries live OS physical memory usage in bytes for the current process when supported.
pub fn current_process_memory_bytes() -> Option<u64> {
    #[cfg(unix)]
    {
        memory::current_memory_usage().map(|b| b as u64)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Summary of OS sandbox constraints enforced by [`OsSandbox`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsSandboxReport {
    pub backend: String,
    pub env_scrubbed: bool,
    pub core_dumps_disabled: bool,
    pub open_files_capped: bool,
    pub memory_capped: bool,
    pub no_new_privs: bool,
    pub seccomp_applied: bool,
    pub landlock_applied: bool,
    pub seatbelt_applied: bool,
    pub seatbelt_already_confined: bool,
    pub seatbelt_profile: Option<String>,
    pub windows_job_applied: bool,
    pub windows_ui_restricted: bool,
    pub windows_restricted_token: bool,
}

/// Abstract OS-level process sandbox provider.
pub trait OsSandbox: Send + Sync {
    /// Returns the policy configured on this sandbox.
    fn policy(&self) -> &OsSandboxPolicy;

    /// Applies pre-spawn hardening (e.g. environment scrubbing) to `command`.
    fn prepare_command(&self, command: &mut Command) -> Result<OsSandboxReport, OsSandboxError>;

    /// Attaches post-spawn OS constraints (e.g. Windows Job Objects with `KILL_ON_JOB_CLOSE`) to
    /// `child`. The caller MUST retain the returned [`ChildSandboxGuard`] for the lifetime of
    /// `child`.
    fn attach_child(&self, child: &Child) -> Result<ChildSandboxGuard, OsSandboxError>;

    /// Hardens the current child process immediately after startup (`sandbox_init`,
    /// `PR_SET_NO_NEW_PRIVS` + Landlock + seccomp-bpf, `setrlimit`, Windows Job UI limits + Low
    /// Integrity token). Must only be called inside dedicated child processes.
    fn harden_current_process(&self) -> Result<OsSandboxReport, OsSandboxError>;
}

/// No-op OS sandbox for unit tests and in-process execution.
#[derive(Clone, Debug)]
pub struct NoopOsSandbox {
    policy: OsSandboxPolicy,
}

impl NoopOsSandbox {
    /// Creates a no-op OS sandbox retaining `policy` for inspection.
    pub fn new(policy: OsSandboxPolicy) -> Self {
        Self { policy }
    }
}

impl OsSandbox for NoopOsSandbox {
    fn policy(&self) -> &OsSandboxPolicy {
        &self.policy
    }

    fn prepare_command(&self, _command: &mut Command) -> Result<OsSandboxReport, OsSandboxError> {
        Ok(OsSandboxReport {
            backend: "noop".to_owned(),
            ..Default::default()
        })
    }

    fn attach_child(&self, _child: &Child) -> Result<ChildSandboxGuard, OsSandboxError> {
        Ok(ChildSandboxGuard::default())
    }

    fn harden_current_process(&self) -> Result<OsSandboxReport, OsSandboxError> {
        Ok(OsSandboxReport {
            backend: "noop".to_owned(),
            ..Default::default()
        })
    }
}

/// Host-platform native OS sandbox implementation.
#[derive(Clone, Debug)]
pub struct PlatformOsSandbox {
    policy: OsSandboxPolicy,
}

impl PlatformOsSandbox {
    /// Creates a platform-native OS sandbox enforcing `policy`.
    pub fn new(policy: OsSandboxPolicy) -> Self {
        Self { policy }
    }
}

const SCRUBBED_ENV_VARS: &[&str] = &[
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "NODE_OPTIONS",
    "RUST_BACKTRACE",
];

/// Removes dynamic-loader injection and debugger environment variables from `command`.
pub fn scrub_command_env(command: &mut Command) {
    for var in SCRUBBED_ENV_VARS {
        command.env_remove(var);
    }
}

impl OsSandbox for PlatformOsSandbox {
    fn policy(&self) -> &OsSandboxPolicy {
        &self.policy
    }

    fn prepare_command(&self, command: &mut Command) -> Result<OsSandboxReport, OsSandboxError> {
        let mut report = OsSandboxReport {
            backend: platform_backend_name().to_owned(),
            ..Default::default()
        };
        if self.policy.scrub_dangerous_env {
            scrub_command_env(command);
            report.env_scrubbed = true;
        }
        #[cfg(target_os = "macos")]
        {
            report.seatbelt_profile = Some(self.policy.macos_seatbelt_profile());
        }
        Ok(report)
    }

    fn attach_child(&self, child: &Child) -> Result<ChildSandboxGuard, OsSandboxError> {
        #[cfg(windows)]
        {
            let job = windows::attach_child_job_owned(&self.policy, child)?;
            Ok(ChildSandboxGuard { job: Some(job) })
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(ChildSandboxGuard::default())
        }
    }

    fn harden_current_process(&self) -> Result<OsSandboxReport, OsSandboxError> {
        let mut report = OsSandboxReport {
            backend: platform_backend_name().to_owned(),
            ..Default::default()
        };
        #[cfg(unix)]
        {
            unix::apply_rlimits(&self.policy, &mut report)?;
        }
        #[cfg(target_os = "macos")]
        {
            macos::apply_seatbelt(&self.policy, &mut report)?;
        }
        #[cfg(target_os = "linux")]
        {
            linux::apply_hardening(&self.policy, &mut report)?;
        }
        #[cfg(windows)]
        {
            windows::harden_current_process(&self.policy, &mut report)?;
        }
        Ok(report)
    }
}

fn platform_backend_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos-seatbelt-rlimit"
    } else if cfg!(target_os = "linux") {
        "linux-seccomp-prctl-rlimit"
    } else if cfg!(windows) {
        "windows-job-restricted-token"
    } else {
        "generic"
    }
}

fn escape_sbpl(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}
