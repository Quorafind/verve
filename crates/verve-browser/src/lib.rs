//! Verve 浏览器。关闭默认特性即可在其他 GUI 中复用 [`shell`]、[`workspace`] 和
//! [`page_guest::TabSession`]。默认的 `gpui` 前端负责窗口、控件和平台事件。

pub mod address_bar;
#[cfg(all(
    feature = "alloc-trace",
    any(target_os = "windows", target_os = "macos")
))]
pub mod alloc_trace;
#[cfg(feature = "gpui")]
pub mod app;
pub mod boosts;
#[cfg(feature = "gpui")]
pub mod chrome;
pub mod cookies;
#[cfg_attr(not(feature = "devtools"), path = "ctl_stub.rs")]
pub mod ctl;
#[cfg(all(feature = "gpui", feature = "devtools"))]
pub mod devtools;
#[cfg_attr(not(feature = "devtools"), path = "diag_stub.rs")]
pub mod diag;
pub mod discard;
pub mod geometry;
pub mod history;
pub mod locations;
pub mod net;
pub mod page_guest;
pub mod protection;
pub mod proxy;
#[cfg(all(windows, feature = "rune"))]
pub mod rune_video_interop;
pub mod shell;
#[cfg(any(feature = "gpui", feature = "rune"))]
pub mod terminal;
pub mod timeline;
#[cfg(feature = "gpui")]
pub mod ui;
pub mod url_bar;
pub mod workspace;
