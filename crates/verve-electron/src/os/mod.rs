//! What the system answers the main process without a window: one module per platform, the same
//! functions in each. The windows that dialogs and displays belong to are the shell's.

mod clipboard;
#[cfg(target_os = "macos")]
mod clipboard_macos;
mod clipboard_memory;
#[cfg(windows)]
mod clipboard_windows;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(windows, target_os = "macos")))]
mod other;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) use clipboard::{Clip, Clipboard};
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) use other::*;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

/// Whether the app's shell is a real one that may touch the user's desktop.
static DESKTOP: AtomicBool = AtomicBool::new(false);

/// The shell is a real one: from here on the main process may use the user's own clipboard, trash
/// and Dock. A headless shell never says so, and no test may reach any of them.
pub(crate) fn use_desktop() {
    DESKTOP.store(true, Ordering::Relaxed);
}

pub(crate) fn on_desktop() -> bool {
    DESKTOP.load(Ordering::Relaxed)
}

/// What a `powerSaveBlocker` keeps the machine from doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Block {
    /// `prevent-app-suspension`: the system keeps running.
    AppSuspension,
    /// `prevent-display-sleep`: the screen stays on as well.
    DisplaySleep,
}

/// A system colour `systemPreferences.getColor` knows by name; macOS has names of its own.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SystemColor(&'static str);

impl SystemColor {
    #[cfg(target_os = "macos")]
    const NAMES: [&'static str; 32] = [
        "control",
        "control-background",
        "control-text",
        "disabled-control-text",
        "find-highlight",
        "grid",
        "header-text",
        "highlight",
        "keyboard-focus-indicator",
        "label",
        "link",
        "placeholder-text",
        "quaternary-label",
        "scrubber-textured-background",
        "secondary-label",
        "selected-content-background",
        "selected-control",
        "selected-control-text",
        "selected-menu-item-text",
        "selected-text",
        "selected-text-background",
        "separator",
        "shadow",
        "tertiary-label",
        "text",
        "text-background",
        "under-page-background",
        "unemphasized-selected-content-background",
        "unemphasized-selected-text",
        "unemphasized-selected-text-background",
        "window-background",
        "window-frame-text",
    ];

    #[cfg(not(target_os = "macos"))]
    const NAMES: [&'static str; 30] = [
        "3d-dark-shadow",
        "3d-face",
        "3d-highlight",
        "3d-light",
        "3d-shadow",
        "active-border",
        "active-caption",
        "active-caption-gradient",
        "app-workspace",
        "button-text",
        "caption-text",
        "desktop",
        "disabled-text",
        "highlight",
        "highlight-text",
        "hotlight",
        "inactive-border",
        "inactive-caption",
        "inactive-caption-gradient",
        "inactive-caption-text",
        "info-background",
        "info-text",
        "menu",
        "menu-highlight",
        "menu-bar",
        "menu-text",
        "scrollbar",
        "window",
        "window-frame",
        "window-text",
    ];

    /// The colour called `name` in Electron's documentation.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::NAMES
            .iter()
            .find(|known| **known == name)
            .map(|known| Self(known))
    }

    /// The name Electron's documentation gives it.
    pub(crate) fn name(self) -> &'static str {
        self.0
    }
}
