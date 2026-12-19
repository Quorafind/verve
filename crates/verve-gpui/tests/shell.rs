//! Consolidated GPUI headless shell, keymap, CLI binary, and welcome-drop tests.

mod support;

#[cfg(any(windows, target_os = "macos"))]
#[path = "shell/electron_bin.rs"]
mod electron_bin;
#[path = "shell/electron_debug.rs"]
mod electron_debug;
#[path = "shell/electron_headless.rs"]
mod electron_headless;
#[path = "shell/keymap.rs"]
mod keymap;
#[path = "shell/welcome_drop.rs"]
mod welcome_drop;
