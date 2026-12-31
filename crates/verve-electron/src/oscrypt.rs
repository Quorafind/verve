//! Chromium's `OSCrypt` ciphertext as Electron 39's `safeStorage` makes it, so that what an app
//! encrypted under Electron still opens under Verve. Each system has its own cipher and its own
//! place for the key.
//!
//! Only the formats are here; keeping the key is the system's ([`crate::os`]).

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) mod dpapi;
#[cfg(any(test, target_os = "macos"))]
pub(crate) mod mac;

const VERSION: &[u8] = b"v10";

/// Why a ciphertext did not open.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OpenError {
    /// It does not start with `v10`: it was never made by `OSCrypt`.
    NotEncrypted,
    /// It is too short, or the key or tag is not its own.
    Failed,
}
