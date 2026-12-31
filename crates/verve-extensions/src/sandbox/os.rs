//! OS-level process sandbox integration backed by the shared [`verve_sandbox`] crate.
//!
//! All kernel-enforced OS isolation (macOS Seatbelt `sandbox_init`, Linux `PR_SET_NO_NEW_PRIVS` +
//! seccomp-bpf + `setrlimit`, Windows Job Objects + UI restrictions + Low-Integrity token) lives
//! in `verve-sandbox` so page renderers (`verve-page`) and extension worker processes share a
//! single authoritative implementation.

pub use verve_sandbox::{
    ChildSandboxGuard, NoopOsSandbox, OsSandbox, OsSandboxError, OsSandboxPolicy, OsSandboxReport,
    PlatformOsSandbox, SandboxProfile, scrub_command_env,
};

use crate::id::ExtensionId;
use crate::sandbox::SandboxError;

/// Builds a conservative OS sandbox policy scoped to a single extension worker process.
pub fn extension_os_policy(id: &ExtensionId, allow_outbound_network: bool) -> OsSandboxPolicy {
    OsSandboxPolicy::for_extension_worker(format!("verve-ext-{id}"), allow_outbound_network)
}

impl From<OsSandboxError> for SandboxError {
    fn from(err: OsSandboxError) -> Self {
        Self::OsSandboxFailed(err.to_string())
    }
}
