//! T1 single-pass baseline JIT and T2 SSA optimizing compiler for Boa.
//!
//! Exports the static `__boa_jit_hooks` symbol consumed by `boa_core` when compiled with
//! `feature = "jit-extern"`, keeping `boa_mir` and Cranelift completely decoupled from the core
//! engine crate.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(
    unused_crate_dependencies,
    clippy::module_name_repetitions,
    clippy::redundant_pub_crate,
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    clippy::missing_errors_doc,
    clippy::let_unit_value,
    clippy::option_if_let_else,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::missing_panics_doc
)]

extern crate boa_core as boa_engine;

pub(crate) mod baseline;
pub(crate) mod opt;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub use opt::bg::set_background_jit_worker_limit;

#[cfg(test)]
mod tests;

/// Static link-time hook entry point resolved by `boa_core::vm::jit::hooks`.
#[doc(hidden)]
#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub extern "Rust" fn __boa_jit_hooks() -> boa_core::vm::jit::JitHooks {
    baseline::state::boa_jit_hooks()
}
