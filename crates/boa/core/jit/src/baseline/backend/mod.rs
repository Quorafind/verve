//! Target-architecture backends for the T1 baseline compiler, trampoline, and `CacheIR` stubs.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "aarch64", test))]
pub(crate) mod aarch64;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x64;

#[cfg(target_arch = "x86_64")]
pub(crate) use x64::{
    T1_FRAME_BYTES, X64Backend as ActiveBaselineBackend, X64StubBackend as ActiveIcStubBackend,
    emit_trampoline_bytes,
};

#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64::{
    AARCH64_T1_FRAME_BYTES as T1_FRAME_BYTES, AArch64Backend as ActiveBaselineBackend,
    AArch64StubBackend as ActiveIcStubBackend, emit_trampoline_bytes,
};
