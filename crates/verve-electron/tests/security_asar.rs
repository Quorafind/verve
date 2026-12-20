//! Consolidated Electron preload, contextBridge, realm modules, code cache, and JIT tests.

mod support;

#[path = "security_asar/code_cache_isolates.rs"]
mod code_cache_isolates;
#[path = "security_asar/code_cache_scripts.rs"]
mod code_cache_scripts;
#[cfg(feature = "jit")]
#[path = "security_asar/jit.rs"]
mod jit;
#[path = "security_asar/page_require.rs"]
mod page_require;
#[path = "security_asar/preload.rs"]
mod preload;
#[path = "security_asar/preload_session_cache.rs"]
mod preload_session_cache;
#[path = "security_asar/realm_modules.rs"]
mod realm_modules;
