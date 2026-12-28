//! Boa's **`boa_engine`** facade crate re-exporting [`boa_core`] and linking [`boa_builtins`]
//! plus optional execution tiers (`boa_jit`) without changing any embedder-facing types or APIs.

#![doc = include_str!("../ABOUT.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg",
    html_favicon_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg"
)]
#![allow(unused_crate_dependencies)]

extern crate boa_builtins as _;
#[cfg(feature = "jit")]
extern crate boa_jit as _;

pub use boa_core::*;
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub use boa_jit::set_background_jit_worker_limit;

/// Boa's ECMAScript built-in object implementations.
pub mod builtins {
    #[cfg(feature = "annex-b")]
    pub use boa_builtins::escape;
    #[cfg(feature = "temporal")]
    pub use boa_builtins::temporal;
    pub use boa_builtins::{atomics, bigint, boolean, json, math, reflect, symbol, weak};
    pub use boa_core::builtins::*;
}

/// Boa's representation of a JavaScript object and builtin object wrappers.
pub mod object {
    #[doc(hidden)]
    pub use boa_builtins::wrappers::*;
    pub use boa_core::object::*;

    /// All Rust API wrappers for Boa's ECMAScript objects.
    pub mod builtins {
        pub use boa_builtins::wrappers::*;
        pub use boa_core::object::builtins::*;
    }
}
