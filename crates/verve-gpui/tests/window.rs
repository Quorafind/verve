//! Consolidated GPUI real-window, tray/menu, inspector, frame pacing, and idle-CPU tests.

#[cfg(windows)]
mod support;

#[cfg(all(windows, feature = "browser-components"))]
#[path = "window/browser_components.rs"]
mod browser_components;
#[cfg(all(windows, feature = "renderer-process"))]
#[path = "window/hidden_surface.rs"]
mod hidden_surface;
#[cfg(windows)]
#[path = "window/idle_cpu.rs"]
mod idle_cpu;
#[cfg(windows)]
#[path = "window/inspector_window.rs"]
mod inspector_window;
#[cfg(any(windows, target_os = "macos"))]
#[path = "window/menu_tray.rs"]
mod menu_tray;
#[cfg(windows)]
#[path = "window/real_frames.rs"]
mod real_frames;
#[cfg(windows)]
#[path = "window/shell_windows.rs"]
mod shell_windows;
