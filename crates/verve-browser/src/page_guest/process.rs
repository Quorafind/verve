//! 可选的每文档渲染进程。浏览器持有会话和权限，每份活动文档独占一对匿名管道。
//! 文档被替换时整条连接一起废弃，旧进程没有向新标签寻址的入口。
pub mod frame;
mod host;
mod inspection;
mod trace;
mod wire;
mod worker;
pub mod zoom;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use verve_layout::TextMeasurer;
use verve_webview::screenshot::GlyphRaster;

pub use frame::is_projected_frame;
pub(super) use host::RendererProcess;
pub use inspection::Observation;
#[cfg(windows)]
pub(super) use worker::media::deferred;

const ROLE: &str = "--verve-renderer";
type Fonts = (Arc<dyn TextMeasurer>, Arc<dyn GlyphRaster>);
static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// 桌面使用系统字体。无窗口嵌入可选简化字体，命令行检查只在最终截图时取像素。
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    Desktop,
    Rune,
    Headless,
    Check { capture_tab: Option<u64> },
}

pub(super) struct Settings {
    executable: PathBuf,
    mode: Mode,
}

pub(super) fn settings() -> Option<&'static Settings> {
    SETTINGS.get()
}

/// Configured executable path for spawning isolated renderer and extension worker subprocesses.
pub(crate) fn executable() -> Option<PathBuf> {
    settings().map(|s| s.executable.clone())
}

/// 内置页面在宿主内运行；普通网页与 `chrome-extension://` 扩展页面均路由到独立子进程。
pub fn renders_remotely(url: &str) -> bool {
    settings().is_some()
        && !super::tab_session::is_builtin(url)
        && crate::url_bar::InternalPage::parse(url).is_none()
}

/// 由宿主在创建页面前调用。嵌入库和测试不会自行递归启动当前程序。
pub fn enable(executable: PathBuf, mode: Mode) {
    SETTINGS
        .set(Settings { executable, mode })
        .unwrap_or_else(|_| panic!("renderer process configured twice"));
}

/// 启动子角色要早于窗口、工作区、控制台和普通命令行参数解析。
/// 进程列表只显示标签编号与文档代次，URL 和个人数据只经过私有管道。
pub fn worker_entry(fonts: impl FnOnce() -> Result<Fonts, String>) -> Option<ExitCode> {
    if let Some(code) = verve_extensions::worker_entry_from_args() {
        return Some(code);
    }
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(ROLE.as_ref()) {
        return None;
    }
    let mut number =
        |prefix: &str| -> Option<u64> { args.next()?.to_str()?.strip_prefix(prefix)?.parse().ok() };
    let (Some(id), Some(generation)) = (number("--tab-id="), number("--generation=")) else {
        return Some(ExitCode::FAILURE);
    };
    if args.next().is_some() {
        return Some(ExitCode::FAILURE);
    }
    let result = verve_page::memory::limit_renderer_process()
        .and_then(|()| worker::run(id, generation, fonts));
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("verve renderer {id}/{generation}: {error}");
            ExitCode::FAILURE
        }
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
