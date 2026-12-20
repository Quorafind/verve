//! Rust API wrappers for built-in ECMAScript objects hosted in `boa_builtins`.

mod jsdate;
mod jsweakmap;
mod jsweakset;

pub use jsdate::JsDate;
pub use jsweakmap::JsWeakMap;
pub use jsweakset::JsWeakSet;
