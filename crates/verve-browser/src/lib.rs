//! Verve Browser: a standalone, zero-Electron, multi-tab web browser built directly on Verve's
//! pure web engine stack (`verve` -> `verve-dom` -> `verve-layout` -> `verve-page` -> `verve-webview`).

pub mod address_bar;
pub mod app;
pub mod chrome;
pub mod cookies;
pub mod discard;
pub mod history;
pub mod net;
pub mod page_guest;
pub mod proxy;
pub mod url_bar;
