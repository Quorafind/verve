//! 可选的每文档渲染进程。浏览器持有会话和权限，每份活动文档独占一对匿名管道。
//! 文档被替换时整条连接一起废弃，旧进程没有向新标签寻址的入口。
pub mod frame;
mod host;
mod inspection;
mod spare;
mod trace;
mod wire;
mod worker;
pub mod zoom;

use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, OnceLock};
use verve_layout::TextMeasurer;
use verve_webview::screenshot::GlyphRaster;

pub use frame::is_projected_frame;
pub(super) use frame::{FRAME_SLOT_STRIDE, ProjectedOverlay};
pub(super) use host::{RendererProcess, SubframeConfig};
pub use inspection::Observation;
pub(super) use wire::{FrameToHost, HostToFrame};
#[cfg(windows)]
pub(super) use worker::media::deferred;

const ROLE: &str = "--verve-renderer";
const SPARE: &str = "--spare";
const RUNE_FONTS: &str = "VERVE_RENDERER_RUNE_FONTS";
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

impl Settings {
    /// 备用进程在读到第一份文档之前就会创建字体引擎。两种启动方式必须做同样的选择，
    /// 且仅在渲染子进程的命令上指定，不能影响宿主随后启动的其他程序。
    fn renderer_command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .arg(ROLE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if self.mode == Mode::Rune {
            command.env(RUNE_FONTS, "1");
        } else {
            command.env_remove(RUNE_FONTS);
        }
        command
    }
}

/// 供同一可执行文件的渲染器入口在创建字体工厂时选择与宿主相同的后端。
pub fn uses_rune_fonts() -> bool {
    std::env::var_os(RUNE_FONTS).as_deref() == Some("1".as_ref())
}

/// 反馈报告只标明实际启用的宿主模式，不携带程序路径或命令行。
pub fn backend_label() -> &'static str {
    match settings().map(|s| s.mode) {
        Some(Mode::Rune) => "rune",
        Some(Mode::Desktop) => "gpui",
        Some(Mode::Check { .. }) => "check",
        Some(Mode::Headless) => "headless",
        None => "local",
    }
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
    if let Some(settings) = SETTINGS.get() {
        spare::warm(settings);
    }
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
    let Some(first) = args.next() else {
        return Some(ExitCode::FAILURE);
    };
    if first == SPARE {
        if args.next().is_some() {
            return Some(ExitCode::FAILURE);
        }
        let result =
            verve_page::memory::limit_renderer_process().and_then(|()| worker::run_spare(fonts));
        return Some(match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("verve spare renderer: {error}");
                ExitCode::FAILURE
            }
        });
    }
    let parse_arg = |raw: Option<std::ffi::OsString>, prefix: &str| -> Option<u64> {
        raw?.to_str()?.strip_prefix(prefix)?.parse().ok()
    };
    let (Some(id), Some(generation)) = (
        parse_arg(Some(first), "--tab-id="),
        parse_arg(args.next(), "--generation="),
    ) else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn renderer_font_choice_is_scoped_to_rune_children() {
        for mode in [
            Mode::Rune,
            Mode::Desktop,
            Mode::Check { capture_tab: None },
            Mode::Headless,
        ] {
            let command = Settings {
                executable: "verve-browser".into(),
                mode,
            }
            .renderer_command();
            assert!(command.get_args().eq([OsStr::new(ROLE)]));
            // 非 Rune 子进程必须主动屏蔽外部同名变量，不能让环境决定字体。
            let marker = command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(RUNE_FONTS));
            assert_eq!(
                marker.unwrap().1,
                (mode == Mode::Rune).then_some(OsStr::new("1"))
            );
        }
    }
}
