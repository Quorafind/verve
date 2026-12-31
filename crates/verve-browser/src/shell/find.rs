//! 查找栏的状态和文字编辑。窗口只绘制输入框并转发输入，打开、跳转、计数和按键在这里统一处理。

use verve_layout::MAX_MATCHES;
use verve_page::{FindRequest, FindStep};

use super::keys::KeyInput;
use super::line::LineEditor;
use crate::page_guest::TabSession;

pub const PLACEHOLDER: &str = "Find in page";
pub const UNAVAILABLE: &str = "This page can't be searched.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindAction {
    Next,
    Previous,
    MatchCase,
    Close,
}

impl FindAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Next => "Next match",
            Self::Previous => "Previous match",
            Self::MatchCase => "Match case",
            Self::Close => "Close find bar",
        }
    }
}

/// 一个窗口的查找栏。它属于打开时的那份文档，切换标签或导航后关闭，查询内容留到下次使用。
pub struct FindBar {
    document: Option<(u64, u64)>,
    line: LineEditor,
    /// 交给页面查找的内容。输入法拼写期间，与输入框里的文字不同。
    query: String,
    match_case: bool,
}

impl Default for FindBar {
    fn default() -> Self {
        Self {
            document: None,
            // 粘贴的换行在查找时与空格等价。
            line: LineEditor::text_field(),
            query: String::new(),
            match_case: false,
        }
    }
}

fn document(session: &TabSession) -> (u64, u64) {
    (session.id(), session.generation())
}

impl FindBar {
    pub fn is_open(&self) -> bool {
        self.document.is_some()
    }

    pub fn is_open_on(&self, session: &TabSession) -> bool {
        self.document == Some(document(session))
    }

    /// 打开时所在的标签。
    pub fn tab(&self) -> Option<u64> {
        self.document.map(|(tab, _)| tab)
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn line(&self) -> &LineEditor {
        &self.line
    }

    /// 编辑输入框里的文字，之后调用 [`FindBar::edited`]。
    pub fn edit(&mut self) -> &mut LineEditor {
        &mut self.line
    }

    pub fn match_case(&self) -> bool {
        self.match_case
    }

    /// 为当前页面打开，并选中上次的内容。页面不支持查找时返回 false。
    pub fn open(&mut self, session: &mut TabSession) -> bool {
        if !session.can_find() {
            return false;
        }
        let _ = self.line.unmark();
        let _ = self.line.select_all();
        if self.is_open_on(session) {
            self.edited(session);
        } else {
            self.document = Some(document(session));
            self.line.text().clone_into(&mut self.query);
            self.search(session, FindStep::Update);
        }
        true
    }

    /// 输入框的文字改变后更新查找。拼写尚未确认时，中间状态不触发查找。
    pub fn edited(&mut self, session: &mut TabSession) {
        if self.is_open_on(session) && !self.line.is_composing() && self.line.text() != self.query {
            self.line.text().clone_into(&mut self.query);
            self.search(session, FindStep::Update);
        }
    }

    /// 执行按钮或按键。`Close` 之外的操作在关闭时先重新打开。
    pub fn perform(&mut self, action: FindAction, session: &mut TabSession) {
        let step = match action {
            FindAction::Close => return self.close(Some(session)),
            FindAction::Next => FindStep::Next,
            FindAction::Previous => FindStep::Previous,
            FindAction::MatchCase => {
                self.match_case = !self.match_case;
                FindStep::Update
            }
        };
        if !session.can_find() {
            return;
        }
        self.document = Some(document(session));
        self.search(session, step);
    }

    /// 关闭并移除高亮。`session` 仍是查找过的文档时，当前匹配留作选区。
    pub fn close(&mut self, session: Option<&mut TabSession>) {
        if let Some(session) = session.filter(|session| self.is_open_on(session)) {
            session.finish_find(true);
        }
        let _ = self.line.cancel_composition();
        self.document = None;
    }

    /// 计数文字。尚无结果时为空，避免输入过程中闪现“没有结果”。
    pub fn count(&self, session: &TabSession) -> String {
        match session.found().filter(|_| !self.query.is_empty()) {
            None => String::new(),
            Some(found) if found.total == 0 => "No results".to_owned(),
            Some(found) => {
                let more = if found.total as usize >= MAX_MATCHES {
                    "+"
                } else {
                    ""
                };
                format!("{} of {}{more}", found.active, found.total)
            }
        }
    }

    /// 没有匹配，输入框应当提示。
    pub fn is_missing(&self, session: &TabSession) -> bool {
        !self.query.is_empty() && session.found().is_some_and(|found| found.total == 0)
    }

    fn search(&self, session: &mut TabSession, step: FindStep) {
        session.find(FindRequest {
            query: self.query.clone(),
            match_case: self.match_case,
            step,
        });
    }
}

impl KeyInput<'_> {
    /// 输入框获得焦点时的按键。其余按键交给输入框编辑文字。
    pub fn find_field_shortcut(self) -> Option<FindAction> {
        match self.key {
            "escape" => Some(FindAction::Close),
            "enter" | "return" if self.shift => Some(FindAction::Previous),
            "enter" | "return" => Some(FindAction::Next),
            _ => None,
        }
    }
}
