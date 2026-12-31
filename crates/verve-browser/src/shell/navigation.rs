//! 工具栏、菜单和快捷键共享导航规则。页面会话决定是否真的切换了文档，
//! 宿主据此处理焦点、全屏和旧帧交接。

use crate::address_bar::UrlEditor;
use crate::page_guest::{LoadStage, Opening, TabSession};
use crate::url_bar::{InternalPage, START_URL, SearchEngine};

/// 窗口标题与 exe 版本资源（`resources/windows/browser.rc`）共用的应用名。
/// Windows 任务栏的悬浮标题读版本资源，因此两处必须一致。
pub const APP_NAME: &str = "Verve Browser";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation<'a> {
    Address(&'a str),
    /// 在已有标签中跟随链接，保留发起页的安全源。
    Link(&'a str, &'a Opening),
    Back,
    Forward,
    ReloadOrStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationOutcome {
    Unchanged,
    Stopped,
    Document { generation: u64, focus_page: bool },
}

impl Navigation<'_> {
    /// 提交地址或跟随链接时恢复网页焦点。刷新或停止时保留正在编辑的文本。
    pub fn apply(
        self,
        session: &mut TabSession,
        editor: &mut UrlEditor,
        search: SearchEngine,
    ) -> NavigationOutcome {
        match self {
            Self::Address(raw) => {
                session.navigate_with_activation(search.normalize(raw), false, true)
            }
            Self::Link(url, opening) if crate::url_bar::is_allowed_navigation(url) => {
                session.navigate_from(url.to_owned(), false, opening.clone())
            }
            Self::Link(..) => return NavigationOutcome::Unchanged,
            Self::Back if !session.back() => return NavigationOutcome::Unchanged,
            Self::Forward if !session.forward() => return NavigationOutcome::Unchanged,
            Self::Back | Self::Forward => {}
            Self::ReloadOrStop if session.is_loading() => {
                session.stop();
                return NavigationOutcome::Stopped;
            }
            Self::ReloadOrStop => session.reload(),
        }
        if self != Self::ReloadOrStop {
            editor.reset_to(session.url());
        }
        NavigationOutcome::Document {
            generation: session.generation(),
            focus_page: matches!(self, Self::Address(_) | Self::Link(..)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveTabSnapshot {
    pub can_back: bool,
    pub can_forward: bool,
    pub loading: bool,
    pub active_url: String,
    pub active_title: String,
    /// 页面缩放比例，单位为百分比。
    pub zoom: u16,
}

impl From<&TabSession> for ActiveTabSnapshot {
    fn from(session: &TabSession) -> Self {
        Self {
            can_back: session.can_back(),
            can_forward: session.can_forward(),
            loading: session.is_loading(),
            active_url: session.url().to_owned(),
            active_title: session.title().to_owned(),
            zoom: session.zoom(),
        }
    }
}

impl Default for ActiveTabSnapshot {
    fn default() -> Self {
        Self {
            can_back: false,
            can_forward: false,
            loading: false,
            active_url: START_URL.to_owned(),
            active_title: APP_NAME.to_owned(),
            zoom: 100,
        }
    }
}

/// 显式复制网页地址时沿用工作区去除账号信息的规则。内嵌文档允许复制但不会落盘。
pub fn copy_url(raw: &str) -> Option<String> {
    crate::workspace::restorable(raw).or_else(|| raw.starts_with("data:").then(|| raw.to_owned()))
}

pub fn window_title(title: &str) -> String {
    if title.is_empty() || title == APP_NAME {
        APP_NAME.to_owned()
    } else {
        format!("{title} — {APP_NAME}")
    }
}

/// Content shown in the bottom-left browser status overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusPillKind {
    Hover,
    Loading(LoadStage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusPill {
    pub text: String,
    pub kind: StatusPillKind,
}

impl StatusPill {
    /// Computes the bottom-left status overlay from the hovered link URL and current load stage.
    /// A hovered link destination always takes precedence over the active page's loading message.
    pub fn from_state(hover_url: &str, active_url: &str, stage: LoadStage) -> Option<Self> {
        let hovered = hover_url.trim();
        if !hovered.is_empty() {
            return Some(Self {
                text: hovered.to_owned(),
                kind: StatusPillKind::Hover,
            });
        }
        if stage == LoadStage::Idle
            || InternalPage::parse(active_url).is_some()
            || active_url.eq_ignore_ascii_case(START_URL)
            || active_url.eq_ignore_ascii_case("about:blank")
        {
            return None;
        }
        let source = source_label(active_url);
        let text = match (stage, source) {
            (LoadStage::Connecting, Some(host)) => format!("Waiting for {host}…"),
            (LoadStage::Connecting, None) => "Connecting…".to_owned(),
            (LoadStage::Loading, Some(host)) => format!("Loading {host}…"),
            (LoadStage::Loading, None) => "Loading…".to_owned(),
            (LoadStage::Finishing, Some(host)) => format!("Finishing {host}…"),
            (LoadStage::Finishing, None) => "Finishing…".to_owned(),
            (LoadStage::Idle, _) => return None,
        };
        Some(Self {
            text,
            kind: StatusPillKind::Loading(stage),
        })
    }

    /// Milestone progress fraction (`0.0..=1.0`) for loading states, or `None` when hovering a link.
    pub fn progress(&self) -> Option<f32> {
        match self.kind {
            StatusPillKind::Hover | StatusPillKind::Loading(LoadStage::Idle) => None,
            StatusPillKind::Loading(LoadStage::Connecting) => Some(0.25),
            StatusPillKind::Loading(LoadStage::Loading) => Some(0.6),
            StatusPillKind::Loading(LoadStage::Finishing) => Some(0.85),
        }
    }
}

fn source_label(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let host = parsed.host_str()?.trim();
    if host.is_empty() {
        return None;
    }
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 版本资源里的应用名和文件名必须与实际可执行文件一致，否则 Windows 会把这一项
    /// 退回成文件名。版本号不在这里手写：`build.rs` 从 `Cargo.toml` 生成 `verve-version.h`，
    /// 脚本只引用其中的宏，发版时不会漏改其中一份。
    fn assert_version_script(rc: &str, description: &str, exe: &str) {
        assert!(
            rc.contains("#include \"verve-version.h\""),
            "{exe}: does not include the generated version header"
        );
        for key in ["FILEVERSION", "PRODUCTVERSION"] {
            // Windows 检出时可能使用 CRLF。逐行核对完整宏，避免匹配到同名前缀。
            let directive = format!("{key} VERVE_VERSION");
            assert!(
                rc.lines().any(|line| line == directive),
                "{exe}: {key} is not the generated version"
            );
        }
        for key in ["FileVersion", "ProductVersion"] {
            assert!(
                rc.contains(&format!("VALUE \"{key}\", VERVE_VERSION_TEXT")),
                "{exe}: {key} is not the generated version"
            );
        }
        assert!(
            !rc.contains(env!("CARGO_PKG_VERSION")),
            "{exe}: carries a hand-written version instead of the generated one"
        );
        assert!(
            rc.contains(&format!("VALUE \"FileDescription\", \"{description}\"")),
            "{exe}: FileDescription is not {description}"
        );
        assert!(
            rc.contains(&format!("VALUE \"ProductName\", \"{APP_NAME}\"")),
            "{exe}: ProductName is not {APP_NAME}"
        );
        assert!(
            rc.contains(&format!("VALUE \"OriginalFilename\", \"{exe}\"")),
            "{exe}: OriginalFilename is not {exe}"
        );
    }

    /// 两个浏览器窗口共用一个应用名，只在文件名上区分。
    #[test]
    fn the_browser_windows_carry_the_app_name_in_their_version_resource() {
        assert_version_script(
            include_str!("../../resources/windows/browser.rc"),
            APP_NAME,
            "verve-browser.exe",
        );
        assert_version_script(
            include_str!("../../resources/windows/browser-rune.rc"),
            APP_NAME,
            "verve-browser-rune.exe",
        );
    }

    /// 诊断工具没有窗口，应用名只出现在任务管理器和文件属性里。
    #[test]
    fn the_console_carries_its_own_version_resource() {
        assert_version_script(
            include_str!("../../resources/windows/console.rc"),
            "Verve Browser Console",
            "verve-console.exe",
        );
    }

    #[test]
    fn copied_page_address_obeys_the_workspace_policy_for_user_info() {
        assert_eq!(
            copy_url("https://reader@example.org/docs").as_deref(),
            Some("https://example.org/docs")
        );
        assert_eq!(
            copy_url("data:text/plain,ok").as_deref(),
            Some("data:text/plain,ok")
        );
        assert_eq!(copy_url("file:///example"), None);
    }

    #[test]
    fn status_pill_prefers_hovered_link_and_reports_loading_milestones() {
        let connecting = StatusPill::from_state(
            "",
            "https://news.ycombinator.com/item?id=1",
            LoadStage::Connecting,
        )
        .expect("connecting status");
        assert_eq!(connecting.text, "Waiting for news.ycombinator.com…");
        assert_eq!(connecting.progress(), Some(0.25));

        let loading = StatusPill::from_state("", "http://127.0.0.1:8080/page", LoadStage::Loading)
            .expect("loading status");
        assert_eq!(loading.text, "Loading 127.0.0.1:8080…");
        assert_eq!(loading.progress(), Some(0.6));

        let finishing = StatusPill::from_state("", "https://github.com/", LoadStage::Finishing)
            .expect("finishing status");
        assert_eq!(finishing.text, "Finishing github.com…");
        assert_eq!(finishing.progress(), Some(0.85));

        // 悬浮链接优先级高于当前页面加载状态。
        let hovered = StatusPill::from_state(
            "https://news.ycombinator.com/newest",
            "https://news.ycombinator.com/item?id=1",
            LoadStage::Loading,
        )
        .expect("hover status");
        assert_eq!(hovered.text, "https://news.ycombinator.com/newest");
        assert_eq!(hovered.progress(), None);

        // 空闲且未悬停、或内置页不显示状态浮层。
        assert_eq!(
            StatusPill::from_state("", "https://github.com/", LoadStage::Idle),
            None
        );
        assert_eq!(
            StatusPill::from_state("", START_URL, LoadStage::Connecting),
            None
        );
        assert_eq!(
            StatusPill::from_state("", "about:blank", LoadStage::Loading),
            None
        );
        assert_eq!(
            StatusPill::from_state("", "verve://settings", LoadStage::Connecting),
            None
        );
    }
}
