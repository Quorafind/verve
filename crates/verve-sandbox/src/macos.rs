//! Real macOS Apple Seatbelt enforcement via `sandbox_init`.

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr;

use crate::{OsSandboxError, OsSandboxPolicy, OsSandboxReport};

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

/// Applies the generated SBPL profile to the current process via `sandbox_init`.
pub(crate) fn apply_seatbelt(
    policy: &OsSandboxPolicy,
    report: &mut OsSandboxReport,
) -> Result<(), OsSandboxError> {
    let profile = policy.macos_seatbelt_profile();
    report.seatbelt_profile = Some(profile.clone());
    if !policy.enforce_kernel_sandbox {
        return Ok(());
    }
    let c_profile = CString::new(profile)
        .map_err(|_| OsSandboxError::InvalidPolicy("SBPL profile contains interior NUL".into()))?;
    let mut err_ptr: *mut c_char = ptr::null_mut();
    // SAFETY: `c_profile` is NUL-terminated; `err_ptr` is a valid out-pointer that we free with
    // `sandbox_free_error` when non-null.
    let rc = unsafe { sandbox_init(c_profile.as_ptr(), 0, &mut err_ptr) };
    if rc == 0 {
        report.seatbelt_applied = true;
        return Ok(());
    }
    let message = if !err_ptr.is_null() {
        // SAFETY: `sandbox_init` populates `err_ptr` with a NUL-terminated C string on error.
        let text = unsafe { CStr::from_ptr(err_ptr) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `err_ptr` was allocated by `sandbox_init` and must be freed once.
        unsafe { sandbox_free_error(err_ptr) };
        text
    } else {
        std::io::Error::last_os_error().to_string()
    };

    // macOS Seatbelt prohibits nested `sandbox_init` calls when the process is already running
    // inside an outer Seatbelt profile (e.g. App Sandbox or an external container).
    let already_confined = message.contains("Operation not permitted")
        || message.to_ascii_lowercase().contains("already");
    if already_confined && !policy.strict_kernel_sandbox {
        report.seatbelt_already_confined = true;
        return Ok(());
    }
    Err(OsSandboxError::EnforcementFailed(format!(
        "macOS sandbox_init failed: {message}"
    )))
}
