//! Shared page engine glue for Verve embedders (both Electron and standalone web browsers).
//!
//! This crate sits between `verve-dom` / `verve-layout` and UI/host shells (`verve-webview`,
//! `verve-electron`, `verve-browser`). It deliberately carries zero GPUI and zero Electron
//! dependencies so that any pure web host can drive a live DOM + incremental layout + async image
//! decoder + input pipeline directly.

pub mod allocator;
mod context_menu;
pub mod find;
pub mod frames;
mod idle;
pub mod images;
pub mod input;
pub mod languages;
pub mod layout;
pub mod media;
pub mod memory;
pub use memory::FrameCredit;
pub use verve_sandbox::shm;
pub use verve_sandbox::surface;

pub use context_menu::{ContextMenuParams, context_menu_params};
pub use find::{Find, FindReport, FindRequest, FindStep};
pub use idle::IdleSweep;
pub use images::PageImages;
pub use input::{
    CompositionEvent, DragInput, HoverNotice, PageInput, PageView, PersonOutcome, PointerKind,
    dispatch_person_input, live_node,
};
pub use layout::{PageLayout, split_scrolls};
pub use media::{
    AutoplayPolicy, CanPlay, LiveVideoFrames, MediaBackend, MediaByteSource, MediaFetchBroker,
    MockMediaBackend, MockSource, StreamMeta, UnsupportedMedia, VideoFrame, VideoFrameTable,
    default_media_backend, pump_media,
};

/// Key-value telemetry fields reported by page subsystems (`PageLayout::memory`, `PageImages::memory`).
pub type MemoryFields = Vec<(&'static str, u64)>;

/// Whether the operating system draws client-area window animations.
pub fn animations_enabled() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
        };
        let mut on = 1i32;
        // SAFETY: `SystemParametersInfoW` with `SPI_GETCLIENTAREAANIMATION` writes a Win32 `BOOL`
        // (`i32`) to the valid, aligned pointer `&mut on`.
        let asked = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut on as *mut i32).cast(),
                0,
            )
        };
        asked == 0 || on != 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Whether a mouse wheel eases in, as Chromium's does: not on macOS, and not when the system turns
/// client-area animations off.
pub fn scrolls_smoothly() -> bool {
    !cfg!(target_os = "macos") && animations_enabled()
}
