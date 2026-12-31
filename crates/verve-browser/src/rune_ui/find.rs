//! 页内查找栏的绘制和焦点。文字编辑、查找与计数由共享模型完成。

use rune::{Color, El, Ime, Tx, el, row};
use verve_browser::shell::commands::{Action, BrowserShortcut};
use verve_browser::shell::find::{FindAction, FindBar, PLACEHOLDER, UNAVAILABLE};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::keys::KeyInput;
use verve_browser::shell::line::{LineEditor, LineUpdate};
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::browser::Browser;
use super::events::Clipboard;
use super::line::{self, Line, Look};
use super::view::{button, label};

const INPUT: &str = "find-input";
const WIDTH: f32 = 372.;
const INSET: f32 = 10.;

#[derive(Default)]
pub(super) struct Find {
    bar: FindBar,
    /// 按键和输入法交给输入框。控件要到下一帧才获得焦点，不能以控件的焦点为准。
    typing: bool,
    /// 等待在下一轮移动焦点。
    refocus: bool,
    /// 每次编辑后递增，丢弃编辑之前发起的粘贴。
    revision: u64,
}

impl Find {
    pub(super) fn is_typing(&self) -> bool {
        self.typing
    }

    pub(super) fn stop_typing(&mut self) {
        self.typing = false;
        self.refocus = false;
    }
}

impl Browser {
    /// 打开查找栏并选中上次的内容，已打开时只移动焦点。
    pub(super) fn open_find(&mut self) {
        let session = &mut self.tabs[self.active].session;
        if !self.find.bar.open(session) {
            self.toast(UNAVAILABLE);
            return;
        }
        self.await_find();
        self.focus_find();
    }

    fn focus_find(&mut self) {
        if !self.find.typing {
            self.focus_page();
            self.find.typing = true;
        }
        self.find.refocus = true;
        self.sync_focus();
    }

    pub(super) fn find_next(&mut self, forward: bool) {
        if !self.find.bar.is_open() && self.find.bar.query().is_empty() {
            self.open_find();
            return;
        }
        self.perform_find(if forward {
            FindAction::Next
        } else {
            FindAction::Previous
        });
    }

    fn perform_find(&mut self, action: FindAction) {
        self.find
            .bar
            .perform(action, &mut self.tabs[self.active].session);
        self.await_find();
        if action == FindAction::Close {
            self.focus_page();
        }
    }

    fn edit_find(&mut self, edit: impl FnOnce(&mut LineEditor) -> LineUpdate) -> LineUpdate {
        let update = edit(self.find.bar.edit());
        self.find.revision = self.find.revision.wrapping_add(1);
        self.find.bar.edited(&mut self.tabs[self.active].session);
        self.await_find();
        update
    }

    pub(super) fn find_line(&self) -> Option<&LineEditor> {
        self.find.bar.is_open().then(|| self.find.bar.line())
    }

    pub(super) fn select_find(&mut self, index: usize, extend: bool, clicks: usize) {
        self.focus_find();
        let _ = self.edit_find(|line| {
            line.select_at(index, extend, clicks);
            LineUpdate::Moved
        });
    }

    pub(super) fn find_ime(&mut self, event: &Ime) -> bool {
        self.edit_find(|line| line::compose(line, event)) != LineUpdate::Handled
    }

    /// 窗口失去焦点时放弃拼写。
    pub(super) fn cancel_find_composition(&mut self) {
        let _ = self.find.bar.edit().cancel_composition();
    }

    /// 粘贴的目标。读取剪贴板期间换了页面、焦点或文字时，结果作废。
    fn find_target(&self) -> Option<(u64, u64, u64)> {
        let session = &self.tabs.get(self.active)?.session;
        (self.window_active && self.find.typing && self.find.bar.is_open_on(session))
            .then(|| (session.id(), self.focus_epoch, self.find.revision))
    }

    /// 高亮画好之前，页面不算就绪。
    fn await_find(&mut self) {
        let tab = &mut self.tabs[self.active];
        tab.frames.wait_for_input(tab.session.take_find_job());
    }

    /// 切换标签或导航后关闭，并让控件的焦点跟上。
    pub(super) fn poll_find(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        if self.find.bar.is_open() && !self.find.bar.is_open_on(&self.tabs[self.active].session) {
            let tab = self
                .find
                .bar
                .tab()
                .and_then(|id| self.model().tab_index(id));
            self.find
                .bar
                .close(tab.map(|index| &mut self.tabs[index].session));
            self.find.stop_typing();
            changed = true;
        }
        if std::mem::take(&mut self.find.refocus) {
            tx.focus_when_shown(INPUT, true);
        } else if !self.find.typing && tx.focused() == Some(INPUT) {
            tx.blur();
        }
        changed
    }

    /// 输入框有焦点时的按键。`None` 表示查找栏不参与。
    pub(super) fn find_key(
        &mut self,
        key: KeyInput<'_>,
        desk: Option<BrowserShortcut>,
        tx: &mut Tx,
    ) -> Option<bool> {
        if !self.find.typing {
            return None;
        }
        if self.find.bar.line().is_composing() {
            if key.key == "escape" {
                let _ = self.edit_find(LineEditor::cancel_composition);
            }
            return Some(true);
        }
        if let Some(action) = key.find_field_shortcut() {
            self.perform_find(action);
            return Some(true);
        }
        // Alt 与方向键组合在输入框里用于按词移动。
        let shortcut = desk
            .or_else(|| key.window_shortcut(self.fullscreen))
            .or_else(|| key.global_shortcut())
            .filter(|_| !key.alt);
        if let Some(shortcut) = shortcut {
            return Some(self.shortcut(shortcut, tx));
        }
        if key.accel() && !key.alt && key.key == "v" {
            if let Some(target) = self.find_target() {
                tx.read_clipboard(move |s: &mut Self, content, _| {
                    if s.find_target() == Some(target) && !content.text().is_empty() {
                        let _ = s.edit_find(|line| line.insert(content.text()));
                    }
                });
            }
            return Some(true);
        }
        let update = self.edit_find(|line| line.key(key, &mut Clipboard(tx)));
        if update == LineUpdate::Propagate
            && let Some(text) = key.typed_text()
        {
            let _ = self.edit_find(|line| line.type_text(text));
        }
        // 按键会取消尚未完成的焦点请求。
        self.find.refocus |= tx.focused() != Some(INPUT);
        Some(true)
    }
}

fn tool(t: Theme, key: &'static str, action: FindAction, img: Icon, enabled: bool) -> El {
    let press: fn(&mut Browser) = match action {
        FindAction::Next => |b| b.command(Action::FindNext(true)),
        FindAction::Previous => |b| b.command(Action::FindNext(false)),
        FindAction::MatchCase => |b| b.perform_find(FindAction::MatchCase),
        FindAction::Close => |b| b.perform_find(FindAction::Close),
    };
    button(t, key, action.label(), img, enabled, press).preserve_focus_on_press(true)
}

/// 悬浮在当前网页右上角，不改变网页的尺寸。
pub(super) fn bar(s: &Browser, t: Theme, page_width: f32) -> Option<El> {
    let find = &s.find;
    let session = &s.tabs[s.active].session;
    if !find.bar.is_open_on(session) {
        return None;
    }
    let width = WIDTH.min(page_width - 2. * INSET).max(1.);
    let missing = find.bar.is_missing(session);
    let any = session.found().is_some_and(|found| found.total > 0);
    let look = Look {
        size: 13.,
        height: 18.,
        text: t.text,
        muted: t.muted,
        accent: t.accent,
        focused: find.typing,
    };
    let line = find.bar.line();
    let input = line::field(line, Line::Find, &look, PLACEHOLDER)
        .role("textbox")
        .label(PLACEHOLDER)
        .a11y_value(line.text().to_owned())
        .focusable(true)
        .no_focus_ring()
        .on_focus_change(|s: &mut Browser, focused, _| {
            if focused && s.find.bar.is_open() {
                s.focus_find();
            } else if !focused {
                s.find.stop_typing();
                s.sync_focus();
            }
        });
    let case = find.bar.match_case();
    let mut bar = row()
        .key("find-bar")
        .role("search")
        .label(PLACEHOLDER)
        .absolute((page_width - width - INSET).max(0.), INSET)
        .size(width, 42.)
        .pl(14.)
        .pr(6.)
        .gap(2.)
        .center_y()
        .radius(12.)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(3., 14., Color::BLACK.alpha(0.18))
        .hit()
        .on_wheel(|_: &mut Browser, _, _| true)
        .child(input);
    let count = find.bar.count(session);
    if !count.is_empty() {
        let ink = if missing { t.accent } else { t.muted };
        bar = bar.child(
            label(count, 12., 450., ink)
                .key("find-count")
                .role("status"),
        );
    }
    Some(
        bar.child(match_case_toggle(t, case))
            .child(tool(
                t,
                "find-previous",
                FindAction::Previous,
                Icon::ChevronUp,
                any,
            ))
            .child(tool(
                t,
                "find-next",
                FindAction::Next,
                Icon::ChevronDown,
                any,
            ))
            .child(tool(t, "find-close", FindAction::Close, Icon::Stop, true)),
    )
}

fn match_case_toggle(t: Theme, case: bool) -> El {
    let mut toggle = el()
        .key("find-case")
        .role("button")
        .label(FindAction::MatchCase.label())
        .help(FindAction::MatchCase.label())
        .a11y_selected(case)
        .size(28., 28.)
        .center()
        .radius(7.)
        .hover(Color::srgb(t.tab_hover))
        .preserve_focus_on_press(true)
        .child(label(
            "Aa",
            12.,
            600.,
            if case { t.accent } else { t.muted },
        ))
        .on_press(|b: &mut Browser| b.perform_find(FindAction::MatchCase));
    if case {
        toggle = toggle.fill(Color::srgb(t.accent).alpha(0.13));
    }
    toggle
}
