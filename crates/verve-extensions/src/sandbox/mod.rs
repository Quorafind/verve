//! Multi-layer extension sandbox architecture.
//!
//! Isolation is composed from three orthogonal layers so embedders can reason about, test, and
//! enforce security boundaries independently:
//!
//! 1. **Execution sandbox** (`runtime`, `world`, `background`, `csp`): zero Node globals, web-only
//!    module resolution, isolated JS realms (`WorldId`) for content scripts, dedicated `Isolate`
//!    threads for background workers, MV3 CSP enforcement (blocking `eval`/`new Function` and
//!    remote code), heap/JIT budgets, and watchdog interruption.
//! 2. **Capability & storage sandbox** (`capability`, `vfs`): default-deny API permissions,
//!    host-permission + `activeTab` gating, `web_accessible_resources` and `externally_connectable`
//!    checks, and a read-only extension VFS that prevents path traversal and symlink escapes.
//! 3. **OS process sandbox** (`os`): cross-platform `OsSandbox` trait abstracting macOS Seatbelt
//!    SBPL / `setrlimit`, Linux `PR_SET_NO_NEW_PRIVS` / `setrlimit`, and Windows Job Objects.

pub mod background;
pub mod capability;
pub mod csp;
pub mod os;
pub mod runtime;
pub mod vfs;
pub mod worker_process;
#[cfg(feature = "dom")]
pub mod world;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::ExtensionId;
use crate::manifest::Manifest;

pub use background::BackgroundEvent;
pub use capability::{ApiPermission, CapabilityGate};
pub use csp::ExtensionCsp;
pub use os::{
    ChildSandboxGuard, DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES, NoopOsSandbox, OsSandbox,
    OsSandboxError, OsSandboxPolicy, OsSandboxReport, PlatformOsSandbox, SandboxProfile,
    current_process_memory_bytes, extension_os_policy, extension_os_policy_with_limit,
    process_memory_bytes,
};
pub use vfs::{ExtensionVfs, RemoteVfsClient, ServedResource};
pub use worker_process::{
    EXTENSION_WORKER_ROLE, ExtensionWorkerProcess, WorkerRpcReply, WorkerToHost,
    dispatch_worker_rpc, run_extension_worker, worker_entry_from_args,
};

/// Execution context kind inside an extension sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxContextKind {
    /// MV3 service worker or MV2 background script running in a dedicated isolate thread.
    BackgroundWorker,
    /// Content script running in an isolated JS world over a web page's DOM.
    ContentScript,
    /// Extension-origin HTML page (`popup.html`, `options.html`, side panel).
    ExtensionPage,
    /// Sandboxed extension page declared under `manifest.sandbox.pages` (opaque origin, no Chrome APIs).
    SandboxedPage,
}

/// Resource and execution quotas enforced on every sandboxed extension runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceQuota {
    /// Initial GC heap budget in bytes.
    pub initial_heap_bytes: usize,
    /// Heap growth percentage passed to Boa's Immix collector.
    pub heap_growth_percent: usize,
    /// External off-heap allocation budget in bytes.
    pub external_heap_bytes: usize,
    /// Maximum live JIT machine-code bytes (when `jit` feature is enabled).
    pub jit_max_live_bytes: usize,
    /// Maximum cumulative JIT machine-code bytes.
    pub jit_max_total_bytes: usize,
    /// Maximum JIT-compiled functions over the isolate's lifetime.
    pub jit_max_compiled_funcs: u64,
    /// Soft maximum single-turn JS execution time before the watchdog interrupts the isolate.
    pub max_turn_duration: Duration,
    /// Maximum single file size readable through [`ExtensionVfs`].
    pub max_vfs_file_bytes: usize,
    /// Maximum message payload size in bytes for `runtime.sendMessage` / `Port.postMessage`.
    pub max_message_bytes: usize,
    /// Maximum concurrently registered alarms per extension.
    pub max_alarms: usize,
    /// Hard per-extension memory ceiling in bytes across worker RSS/JS heap + host DNR + storage.
    #[serde(default = "default_max_extension_memory_bytes")]
    pub max_extension_memory_bytes: u64,
    /// Percentage (1..=99) of `max_extension_memory_bytes` that triggers proactive GC compaction.
    #[serde(default = "default_compact_threshold_percent")]
    pub compact_threshold_percent: u8,
    /// Inactivity window after which MV3 service workers suspend to 0 worker RAM (`ZERO` disables).
    #[serde(default = "default_idle_suspend_after")]
    pub idle_suspend_after: Duration,
}

fn default_max_extension_memory_bytes() -> u64 {
    DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES
}

fn default_compact_threshold_percent() -> u8 {
    70
}

fn default_idle_suspend_after() -> Duration {
    Duration::from_secs(30)
}

impl Default for ResourceQuota {
    fn default() -> Self {
        Self {
            initial_heap_bytes: 2 * 1024 * 1024,
            heap_growth_percent: 120,
            external_heap_bytes: 2 * 1024 * 1024,
            jit_max_live_bytes: 4 * 1024 * 1024,
            jit_max_total_bytes: 16 * 1024 * 1024,
            jit_max_compiled_funcs: 4_000,
            max_turn_duration: Duration::from_secs(5),
            max_vfs_file_bytes: 16 * 1024 * 1024,
            max_message_bytes: 4 * 1024 * 1024,
            max_alarms: 500,
            max_extension_memory_bytes: DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES,
            compact_threshold_percent: default_compact_threshold_percent(),
            idle_suspend_after: default_idle_suspend_after(),
        }
    }
}

/// Complete declarative security policy derived from a validated [`Manifest`].
#[derive(Clone, Debug)]
pub struct SandboxPolicy {
    pub extension_id: ExtensionId,
    pub context_kind: SandboxContextKind,
    pub capabilities: CapabilityGate,
    pub csp: ExtensionCsp,
    pub quota: ResourceQuota,
    pub os_policy: OsSandboxPolicy,
    /// When `true` (set inside the OS-sandboxed `--verve-extension` subprocess with no direct
    /// network socket), outbound `http`/`https` requests fail fast in the JS filter instead of
    /// hanging inside OS-blocked DNS resolution.
    pub block_direct_network: bool,
}

impl SandboxPolicy {
    /// Builds a least-privilege sandbox policy from `manifest` for `context_kind`.
    pub fn from_manifest(
        extension_id: ExtensionId,
        manifest: &Manifest,
        context_kind: SandboxContextKind,
        quota: ResourceQuota,
    ) -> Result<Self, String> {
        let capabilities = CapabilityGate::from_manifest(extension_id.clone(), manifest);
        let csp = ExtensionCsp::from_manifest(manifest, context_kind)?;
        let os_policy =
            extension_os_policy_with_limit(&extension_id, false, quota.max_extension_memory_bytes);
        Ok(Self {
            extension_id,
            context_kind,
            capabilities,
            csp,
            quota,
            os_policy,
            block_direct_network: false,
        })
    }

    /// Clones this policy targeting a different [`SandboxContextKind`] while sharing the same live
    /// [`CapabilityGate`] so runtime `chrome.permissions` updates apply everywhere immediately.
    pub fn for_context(
        &self,
        kind: SandboxContextKind,
        manifest: &Manifest,
    ) -> Result<Self, String> {
        let csp = ExtensionCsp::from_manifest(manifest, kind)?;
        Ok(Self {
            extension_id: self.extension_id.clone(),
            context_kind: kind,
            capabilities: self.capabilities.clone(),
            csp,
            quota: self.quota.clone(),
            os_policy: self.os_policy.clone(),
            block_direct_network: self.block_direct_network,
        })
    }
}

/// Lock-free runtime security and execution telemetry for a sandbox instance.
#[derive(Default)]
pub struct SandboxMetrics {
    pub scripts_evaluated: AtomicU64,
    pub api_calls_allowed: AtomicU64,
    pub api_calls_denied: AtomicU64,
    pub host_checks_denied: AtomicU64,
    pub vfs_reads_denied: AtomicU64,
    pub watchdog_interrupts: AtomicU64,
}

/// Immutable point-in-time snapshot of [`SandboxMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxMetricsSnapshot {
    pub scripts_evaluated: u64,
    pub api_calls_allowed: u64,
    pub api_calls_denied: u64,
    pub host_checks_denied: u64,
    pub vfs_reads_denied: u64,
    pub watchdog_interrupts: u64,
}

impl SandboxMetrics {
    /// Captures a consistent snapshot of counters.
    pub fn snapshot(&self) -> SandboxMetricsSnapshot {
        SandboxMetricsSnapshot {
            scripts_evaluated: self.scripts_evaluated.load(Ordering::Relaxed),
            api_calls_allowed: self.api_calls_allowed.load(Ordering::Relaxed),
            api_calls_denied: self.api_calls_denied.load(Ordering::Relaxed),
            host_checks_denied: self.host_checks_denied.load(Ordering::Relaxed),
            vfs_reads_denied: self.vfs_reads_denied.load(Ordering::Relaxed),
            watchdog_interrupts: self.watchdog_interrupts.load(Ordering::Relaxed),
        }
    }
}

/// Structured error returned by extension sandbox enforcement layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxError {
    PermissionDenied {
        extension_id: ExtensionId,
        permission: String,
    },
    HostPermissionDenied {
        extension_id: ExtensionId,
        url: String,
    },
    CspViolation(String),
    VfsViolation(String),
    QuotaExceeded(String),
    ExecutionFailed(String),
    Terminated(String),
    OsSandboxFailed(String),
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied {
                extension_id,
                permission,
            } => write!(
                f,
                "Extension '{extension_id}' lacks required permission '{permission}'."
            ),
            Self::HostPermissionDenied { extension_id, url } => write!(
                f,
                "Extension '{extension_id}' lacks host permission for '{url}'."
            ),
            Self::CspViolation(msg) => write!(f, "CSP violation: {msg}"),
            Self::VfsViolation(msg) => write!(f, "Sandbox VFS violation: {msg}"),
            Self::QuotaExceeded(msg) => write!(f, "Sandbox quota exceeded: {msg}"),
            Self::ExecutionFailed(msg) => write!(f, "Sandbox script error: {msg}"),
            Self::Terminated(msg) => write!(f, "Sandbox terminated: {msg}"),
            Self::OsSandboxFailed(msg) => write!(f, "OS sandbox error: {msg}"),
        }
    }
}

impl std::error::Error for SandboxError {}

/// Abstract extension execution sandbox contract implemented by both isolated-world sandboxes
/// and background isolate sandboxes.
pub trait ExtensionSandbox {
    /// Owning extension identifier.
    fn extension_id(&self) -> &ExtensionId;
    /// Active security policy governing this sandbox.
    fn policy(&self) -> &SandboxPolicy;
    /// Telemetry counters for auditing and monitoring.
    fn metrics(&self) -> Arc<SandboxMetrics>;
    /// Evaluates UTF-8 JavaScript source inside this sandbox and returns a JSON-serialized result.
    fn eval_script(&mut self, label: &str, source: &str)
    -> Result<serde_json::Value, SandboxError>;
    /// Requests asynchronous interruption of a long-running script (returns `true` if supported).
    fn interrupt(&self) -> bool;
    /// Returns whether the sandbox is still healthy and accepting work.
    fn is_alive(&self) -> bool;
    /// Permanently tears down the sandbox and releases its resources.
    fn terminate(&mut self);
}
