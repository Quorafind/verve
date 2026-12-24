//! Verve Browser: a standalone, zero-Electron, multi-tab web browser built directly on Verve's
//! pure web engine stack (`verve` -> `verve-dom` -> `verve-layout` -> `verve-page` -> `verve-webview`).

pub mod address_bar;
#[cfg(all(
    feature = "alloc-trace",
    any(target_os = "windows", target_os = "macos")
))]
pub mod alloc_trace;
pub mod app;
pub mod chrome;
pub mod cookies;
#[cfg_attr(not(feature = "devtools"), path = "ctl_stub.rs")]
pub mod ctl;
#[cfg(feature = "devtools")]
pub mod devtools;
#[cfg_attr(not(feature = "devtools"), path = "diag_stub.rs")]
pub mod diag;
pub mod discard;
pub mod history;
pub mod net;
pub mod page_guest;
pub mod proxy;
pub mod ui;
pub mod url_bar;
