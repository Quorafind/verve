//! Consolidated module loaders (CJS/ESM/TS), code cache, npm installer, CLI, permission, and Wasm tests.

mod common;

#[path = "modules_cli/cli.rs"]
mod cli;
#[path = "modules_cli/code_cache.rs"]
mod code_cache;
#[path = "modules_cli/esm.rs"]
mod esm;
#[path = "modules_cli/js_profile.rs"]
mod js_profile;
#[path = "modules_cli/module_hooks.rs"]
mod module_hooks;
#[path = "modules_cli/module_source.rs"]
mod module_source;
#[path = "modules_cli/modules.rs"]
mod modules;
#[cfg(feature = "npm")]
#[path = "modules_cli/npm/mod.rs"]
mod npm;
#[path = "modules_cli/permission.rs"]
mod permission;
#[path = "modules_cli/rebon.rs"]
mod rebon;
#[cfg(feature = "typescript")]
#[path = "modules_cli/typescript.rs"]
mod typescript;
#[cfg(feature = "wasm")]
#[path = "modules_cli/wasm.rs"]
mod wasm;
