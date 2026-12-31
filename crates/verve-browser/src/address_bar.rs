//! 地址栏的编辑状态与键盘行为，不依赖具体 UI renderer。

mod completion;
pub use completion::AddressCandidates;

use crate::shell::keys::{KeyInput, TextClipboard};
use crate::shell::line::{LineEditor, LineUpdate};
use crate::shell::{icons::ChromeIcon, theme::BrowserTheme};
use crate::url_bar::START_URL;

pub struct AddressStyle {
    pub icon: ChromeIcon,
    pub icon_color: u32,
    pub background: u32,
    pub border: u32,
}

impl AddressStyle {
    pub const HEIGHT: f32 = 30.;
    pub const PADDING: f32 = 10.;
    pub const GAP: f32 = 8.;
    pub const RADIUS: f32 = 10.;
    pub const ICON_SIZE: f32 = 14.;
    pub const TEXT_SIZE: f32 = 12.;
    pub const CARET_WIDTH: f32 = 1.5;
    pub const CARET_HEIGHT: f32 = 14.;
    pub const PLACEHOLDER: &'static str = "Search or enter URL…";

    /// 协议状态只取当前页面地址，输入中的草稿不改变安全指示。
    pub fn new(active_url: &str, focused: bool, theme: BrowserTheme) -> Self {
        let (icon, icon_color) = if active_url.starts_with("https://") {
            (ChromeIcon::Lock, theme.positive)
        } else if active_url.starts_with("http://") {
            (ChromeIcon::Globe, 0x00d9_9b43)
        } else {
            (ChromeIcon::Sparkles, theme.accent)
        };
        Self {
            icon,
            icon_color,
            background: if focused {
                theme.address_focus
            } else {
                theme.address
            },
            border: if focused { theme.accent } else { theme.border },
        }
    }
}

/// 未编辑时最多排版的字节数。
const PREVIEW_BYTES: usize = 512;
const DATA_SUMMARY: &str = "data:  ·  Embedded document";

/// 单行地址的编辑状态。地址栏和控制台共用，文字编辑由 [`LineEditor`] 完成。
#[derive(Clone, Debug, Default)]
pub struct UrlEditor {
    line: LineEditor,
    /// True while the user is actively editing; cleared on submit, cancel, or blur.
    editing: bool,
    candidates: AddressCandidates,
    // 预览留在草稿之外，复制、撤销和 IME 都只处理用户实际输入的文字。
    completion: String,
}

impl UrlEditor {
    pub fn new(initial: &str) -> Self {
        let mut editor = Self::default();
        editor.sync_from_navigation(initial);
        editor
    }

    /// 没有焦点时显示的文字，空地址返回 `None`。剪贴板和导航继续读取完整地址。
    pub fn preview(&self) -> Option<&str> {
        let text = self.text();
        if text.starts_with("data:") {
            return Some(DATA_SUMMARY);
        }
        (!text.is_empty()).then(|| &text[..text.floor_char_boundary(PREVIEW_BYTES)])
    }

    pub fn line(&self) -> &LineEditor {
        &self.line
    }

    /// 供宿主提交输入法、鼠标选区等编辑，地址随之进入编辑状态。
    pub fn edit(&mut self) -> &mut LineEditor {
        self.completion.clear();
        self.editing = true;
        &mut self.line
    }

    pub fn text(&self) -> &str {
        self.line.text()
    }

    pub fn is_selected_all(&self) -> bool {
        self.line.is_all_selected()
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Updates displayed text when the active tab navigates, unless the user is mid-edit.
    pub fn sync_from_navigation(&mut self, url: &str) {
        if !self.editing && self.text() != shown(url) {
            self.reset_to(url);
        }
    }

    /// Force-resets text (used on tab switch, submit, or Escape cancel).
    pub fn reset_to(&mut self, url: &str) {
        self.candidates = AddressCandidates::default();
        self.completion.clear();
        self.line.reset(shown(url));
        self.editing = false;
    }

    /// Replaces the text verbatim without URL normalization (used by the console prompt).
    pub fn set_raw(&mut self, value: &str) {
        self.candidates = AddressCandidates::default();
        self.completion.clear();
        self.line.reset(value);
        self.editing = true;
    }

    /// Clears the text and resets the caret to column 0.
    pub fn clear(&mut self) {
        self.candidates = AddressCandidates::default();
        self.completion.clear();
        self.line.reset("");
        self.editing = false;
    }

    /// Enters edit mode with all text selected (standard browser `Ctrl+L` / click behavior).
    pub fn focus_select_all(&mut self, current_url: &str) {
        if !self.editing {
            self.reset_to(current_url);
        }
        self.select_all();
    }

    pub fn select_all(&mut self) {
        let _ = self.edit().select_all();
    }

    pub fn insert(&mut self, snippet: &str) {
        let _ = self.edit().insert(snippet);
    }
}

fn shown(url: &str) -> &str {
    if url.eq_ignore_ascii_case(START_URL) {
        ""
    } else {
        url
    }
}

/// Outcome of handling one keyboard event inside the address bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressKeyOutcome {
    Handled,
    Submit(String),
    Cancel,
    Propagate,
}

impl UrlEditor {
    /// 地址栏和控制台共用单行编辑行为。取消后由宿主决定恢复当前网址或清空输入。
    pub fn handle_key(
        &mut self,
        input: KeyInput<'_>,
        clipboard: &mut impl TextClipboard,
    ) -> AddressKeyOutcome {
        use AddressKeyOutcome::*;
        // 拼写期间的按键属于输入法。
        if self.line.is_composing() {
            return Propagate;
        }
        if !input.alt && !input.accel() && !input.shift && !self.completion.is_empty() {
            match input.key {
                "escape" | "delete" => {
                    self.completion.clear();
                    return Handled;
                }
                "tab" | "right" | "end" | "enter" => {
                    let suffix = std::mem::take(&mut self.completion);
                    self.insert(&suffix);
                    if input.key != "enter" {
                        return Handled;
                    }
                }
                _ => {}
            }
        }
        match self.line.key(input, clipboard) {
            LineUpdate::Propagate => {}
            _ => {
                self.completion.clear();
                self.editing = true;
                return Handled;
            }
        }
        if input.accel() {
            return Propagate;
        }
        match input.key {
            "enter" => {
                self.candidates = AddressCandidates::default();
                self.completion.clear();
                self.editing = false;
                Submit(self.text().to_owned())
            }
            "escape" => Cancel,
            _ => Propagate,
        }
    }

    /// 没有平台文字输入接口时，由按键直接产生文字。
    pub fn handle_typed_key(
        &mut self,
        input: KeyInput<'_>,
        clipboard: &mut impl TextClipboard,
    ) -> AddressKeyOutcome {
        let outcome = self.handle_key(input, clipboard);
        if outcome != AddressKeyOutcome::Propagate || self.line.is_composing() {
            return outcome;
        }
        match input.typed_text() {
            Some(text) if !text.chars().all(char::is_control) => {
                self.type_text(text);
                AddressKeyOutcome::Handled
            }
            _ => AddressKeyOutcome::Propagate,
        }
    }
}

#[cfg(test)]
mod tests;
