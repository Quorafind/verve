//! Consolidated Electron app lifecycle, BrowserWindow, webContents, and core binding tests.

mod support;

#[path = "app/api.rs"]
mod api;
#[path = "app/app_lifecycle.rs"]
mod app_lifecycle;
#[path = "app/browser_components.rs"]
mod browser_components;
#[path = "app/browser_window.rs"]
mod browser_window;
#[path = "app/define.rs"]
mod define;
#[path = "app/headless.rs"]
mod headless;
#[path = "app/linked_bindings.rs"]
mod linked_bindings;
#[path = "app/main_programs.rs"]
mod main_programs;
#[path = "app/owner_window.rs"]
mod owner_window;
#[path = "app/phase4d.rs"]
mod phase4d;
#[path = "app/pipeline.rs"]
mod pipeline;
#[path = "app/shell_contract.rs"]
mod shell_contract;
#[path = "app/web_contents.rs"]
mod web_contents;
#[path = "app/window_lifecycle.rs"]
mod window_lifecycle;
