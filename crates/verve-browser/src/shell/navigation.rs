//! 工具栏、菜单和快捷键共享导航规则。页面会话决定是否真的切换了文档，
//! 宿主据此处理焦点、全屏和旧帧交接。

use crate::address_bar::UrlEditor;
use crate::page_guest::TabSession;
use crate::url_bar::{START_URL, SearchEngine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation<'a> {
    Address(&'a str),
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
    /// 仅显式提交地址会抢回网页焦点。刷新或停止时保留正在编辑的文本。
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
            focus_page: matches!(self, Self::Address(_)),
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
}

impl From<&TabSession> for ActiveTabSnapshot {
    fn from(session: &TabSession) -> Self {
        Self {
            can_back: session.can_back(),
            can_forward: session.can_forward(),
            loading: session.is_loading(),
            active_url: session.url().to_owned(),
            active_title: session.title().to_owned(),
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
            active_title: "Verve Browser".to_owned(),
        }
    }
}

/// 显式复制网页地址时沿用工作区去除账号信息的规则。内嵌文档允许复制但不会落盘。
pub fn copy_url(raw: &str) -> Option<String> {
    crate::workspace::restorable(raw).or_else(|| raw.starts_with("data:").then(|| raw.to_owned()))
}

pub fn window_title(title: &str) -> String {
    if title.is_empty() || title == "Verve Browser" {
        "Verve Browser".to_owned()
    } else {
        format!("{title} — Verve Browser")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
