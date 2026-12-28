//! Full-runtime integration test suite exercising ECMAScript semantics, GC, prototypes,
//! CacheIR, and standard built-ins against the unified `boa_engine` facade (`boa_core` +
//! `boa_builtins`).

#![allow(
    unused_crate_dependencies,
    dead_code,
    unused_imports,
    clippy::all,
    clippy::pedantic,
    clippy::nursery
)]

pub(crate) use boa_engine::*;
pub(crate) use test_support::{TestAction, run_test_actions, run_test_actions_with};

mod test_support;

mod builtins_error;
mod builtins_function;
mod builtins_promise;
mod builtins_proxy;
mod call_frame_tests;
mod engine;
mod error_tests;
mod j3c_tests;
mod legacy_platform_tests;
mod misc_builtins_tests;
mod object_tests;
mod traced_tests;
mod value_tests;
mod vm_tests;
