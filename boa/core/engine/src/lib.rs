//! Boa's **`boa_engine`** facade crate re-exporting [`boa_core`] and linking optional execution
//! tiers (`boa_jit`) without changing any embedder-facing types or APIs.

#![doc = include_str!("../ABOUT.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg",
    html_favicon_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg"
)]
#![allow(unused_crate_dependencies)]

#[cfg(feature = "jit")]
extern crate boa_jit as _;

pub use boa_core::*;
