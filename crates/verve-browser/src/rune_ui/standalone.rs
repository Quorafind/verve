//! 显式构建的 Rune 开发入口继续使用独立资料目录。
#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

#[path = "main.rs"]
mod rune_ui;

const RUNE_PREVIEW: bool = true;

fn main() -> std::process::ExitCode {
    #[cfg(all(windows, feature = "renderer-process"))]
    verve_browser::system_heap::init();
    #[cfg(feature = "renderer-process")]
    if let Some(code) = verve_browser::page_guest::process::worker_entry(rune_ui::renderer_fonts) {
        return code;
    }
    rune_ui::start()
}
