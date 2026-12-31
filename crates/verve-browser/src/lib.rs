//! 不带默认特性时只提供地址识别。`layout` 加入网页内核，`headless` 提供单页入口，
//! `shell` 提供可嵌入的标签页会话。默认前端为 GPUI。

#[cfg(feature = "js")]
pub use verve as runtime;
#[cfg(feature = "dom")]
pub use verve_dom as dom;
#[cfg(feature = "layout")]
pub use verve_layout as layout;
#[cfg(feature = "layout")]
pub use verve_page as page;
#[cfg(feature = "paint")]
pub use verve_webview as paint;

#[cfg(feature = "shell")]
pub mod address_bar;
#[cfg(all(
    feature = "alloc-trace",
    any(target_os = "windows", target_os = "macos")
))]
pub mod alloc_trace;
#[cfg(feature = "gpui")]
pub mod app;
#[cfg(feature = "shell")]
pub mod appearance;
#[cfg(feature = "shell")]
pub mod boosts;
#[cfg(feature = "png-output")]
#[path = "../../verve-wasm/src/fonts.rs"]
mod bundled_fonts;
#[cfg(feature = "gpui")]
pub mod chrome;
#[cfg(feature = "shell")]
pub mod cookies;
#[cfg(feature = "shell")]
#[cfg_attr(not(feature = "devtools"), path = "ctl_stub.rs")]
pub mod ctl;
#[cfg(all(feature = "gpui", feature = "devtools"))]
pub mod devtools;
#[cfg(feature = "shell")]
#[cfg_attr(not(feature = "devtools"), path = "diag_stub.rs")]
pub mod diag;
#[cfg(feature = "shell")]
pub mod discard;
#[cfg(feature = "shell")]
pub mod downloads;
#[cfg(feature = "shell")]
pub mod error_page;
#[cfg(feature = "shell")]
pub mod extensions;
#[cfg(feature = "shell")]
pub mod geometry;
#[cfg(feature = "render-core")]
pub mod headless;
#[cfg(feature = "shell")]
pub mod history;
#[cfg(any(feature = "shell", feature = "net-service"))]
pub mod locations;
#[cfg(all(feature = "rune", target_vendor = "apple"))]
pub mod mac_text;
#[cfg(any(feature = "shell", feature = "net-service"))]
pub mod net;
#[cfg(feature = "shell")]
pub mod page_guest;
#[cfg(feature = "shell")]
pub mod protection;
#[cfg(any(feature = "shell", feature = "net-service"))]
pub mod proxy;
#[cfg(all(
    feature = "rune",
    any(all(windows, feature = "media"), target_os = "macos")
))]
pub mod rune_video_interop;
#[cfg(any(feature = "shell", feature = "render-core"))]
mod sandbox;
#[cfg(feature = "shell")]
pub mod shell;
#[cfg(all(windows, feature = "renderer-process"))]
pub mod system_heap;
#[cfg(any(feature = "gpui", feature = "rune"))]
pub mod terminal;
#[cfg(feature = "shell")]
pub mod timeline;
#[cfg(feature = "gpui")]
pub mod ui;
pub mod url_bar;
#[cfg(feature = "shell")]
pub mod web_language;
#[cfg(feature = "shell")]
pub mod workspace;
pub mod zoom;
