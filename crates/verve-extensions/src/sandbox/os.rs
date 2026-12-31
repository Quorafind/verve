//! OS-level process sandbox integration backed by the shared [`verve_sandbox`] crate.
//!
//! All kernel-enforced OS isolation (macOS Seatbelt `sandbox_init`, Linux `PR_SET_NO_NEW_PRIVS` +
//! seccomp-bpf + `setrlimit`, Windows Job Objects + UI restrictions + Low-Integrity token) lives
//! in `verve-sandbox` so page renderers (`verve-page`) and extension worker processes share a
//! single authoritative implementation.

pub use verve_sandbox::{
    ChildSandboxGuard, DEFAULT_EXTENSION_MEMORY_LIMIT_BYTES, NoopOsSandbox, OsSandbox,
    OsSandboxError, OsSandboxPolicy, OsSandboxReport, PlatformOsSandbox, SandboxProfile,
    current_process_memory_bytes, process_memory_bytes, scrub_command_env,
};

use crate::id::ExtensionId;
use crate::sandbox::SandboxError;

/// Builds a conservative OS sandbox policy scoped to a single extension worker process.
pub fn extension_os_policy(id: &ExtensionId, allow_outbound_network: bool) -> OsSandboxPolicy {
    OsSandboxPolicy::for_extension_worker(format!("verve-ext-{id}"), allow_outbound_network)
}

/// Builds a conservative OS sandbox policy scoped to a single extension worker process with an
/// explicit per-extension memory ceiling in bytes.
pub fn extension_os_policy_with_limit(
    id: &ExtensionId,
    allow_outbound_network: bool,
    max_memory_bytes: u64,
) -> OsSandboxPolicy {
    OsSandboxPolicy::for_extension_worker_with_limit(
        format!("verve-ext-{id}"),
        allow_outbound_network,
        max_memory_bytes,
    )
}

impl From<OsSandboxError> for SandboxError {
    fn from(err: OsSandboxError) -> Self {
        Self::OsSandboxFailed(err.to_string())
    }
}
