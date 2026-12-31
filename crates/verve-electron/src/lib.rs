//! Electron on Verve: the browser process, one isolate per page, and the messages between them.
//!
//! By default an app runs in one process. With the optional `renderer-process` feature the
//! packaged executable can run a child process for each document. The OS thread runs the shell
//! (`crates/verve-gpui`) and only draws. [`MainGuest`] runs the app's own script in an isolate of
//! its own; every page a window shows is a [`RendererGuest`] in another. They never call each
//! other: the [`Hub`] carries what they say — `docs/electron/packages/P02-skeleton-and-contracts.md`
//! defines every message and the rule that makes them safe (only a page may wait for the main
//! process, never the other way round).
//!
//! Every API a script calls is a native Rust function on Boa: nothing in this crate is
//! JavaScript standing in for Electron.

pub mod accelerator;
#[cfg(feature = "alloc-trace")]
pub mod alloc_trace;
pub use verve_page::allocator;
pub mod api;
mod beat;
mod files;
pub mod fuses;
pub mod headless;
pub mod hub;
pub mod ids;
mod inspector;
mod integrity;
mod ipc;
pub mod keyed;
pub mod launcher;
mod loader;
pub mod log;
pub mod main_guest;
mod media_host;
pub mod memtrace;
#[cfg(feature = "diagnostics")]
mod memtrace_os;
pub mod menu;
pub mod msg;
mod net_watch;
mod os;
mod oscrypt;
mod page_script;
mod pixels;
mod preload;
mod probe;
pub mod renderer_guest;
mod renderer_net;
mod renderer_permissions;
mod single_instance;
#[cfg(all(test, windows))]
mod test_util;
pub mod trace;
mod window_state;

use std::path::PathBuf;

pub use headless::{HeadlessOptions, HeadlessShell, HeadlessWindow};
pub use hub::{ConsoleLine, Hub, RendererHandle, ShellPort};
pub use main_guest::MainGuest;
pub use pixels::{NativeImage, Representation};
pub use renderer_guest::RendererGuest;
pub use verve::{ELECTRON_VERSION, MODULES_VERSION};
pub use window_state::{Extents, centred, opening_bounds, use_macos_windows};

/// Whether a mouse wheel eases in, as Chromium's does: not on macOS, and not when the system turns
/// animations off (what `systemPreferences.getAnimationSettings()` says as
/// `scrollAnimationsEnabledBySystem`).
pub fn scrolls_smoothly() -> bool {
    verve_page::scrolls_smoothly()
}

/// What the app is before its first script runs.
pub struct ElectronOptions {
    /// The app's directory — `electron <dir>`. A relative entry is resolved against it, and P10
    /// makes it `app.getAppPath()`.
    pub app_path: PathBuf,
    /// `nativeTheme.shouldUseDarkColors` at start: what a page's `prefers-color-scheme` says.
    pub dark: bool,
}
