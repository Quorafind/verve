//! 窗口里的文字编辑：按键、剪贴板、撤销、输入法和鼠标选区。地址栏、控制台、命令栏和 Boosts 共用。
//! 字素边界、选区和 UTF-16 转换与网页输入框相同，都来自 [`Draft`]。

use std::ops::Range;

use verve_dom::{Draft, TextKey};

use super::keys::{KeyInput, TextClipboard};

/// 一次编辑的结果。只有 Propagate 继续交给外层快捷键或平台的文字输入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum LineUpdate {
    Propagate,
    Handled,
    /// 光标或选区移动，文字不变。
    Moved,
    /// 输入法的拼写变化，文字尚未确认。
    Preedit,
    Changed,
}

/// 撤销记录的条数和总字节上限。
const UNDO_STEPS: usize = 64;
const UNDO_BYTES: usize = 2 * 1024 * 1024;

/// 键入或粘贴的换行怎样处理。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Breaks {
    /// 直接去掉，地址里的换行没有意义。
    #[default]
    Drop,
    Space,
    /// 多行文字，制表符也保留。
    Keep,
}

#[derive(Clone, Debug, Default)]
pub struct LineEditor {
    draft: Draft,
    undo: Vec<Draft>,
    redo: Vec<Draft>,
    /// 连续输入的字符合并为一次撤销。
    typing: bool,
    /// 输入法开始拼写前的内容，取消时恢复。
    composing: Option<Draft>,
    breaks: Breaks,
}

impl LineEditor {
    /// 换行变为空格的普通文字。
    pub fn text_field() -> Self {
        Self {
            breaks: Breaks::Space,
            ..Self::default()
        }
    }

    /// 多行文字，回车键插入换行。
    pub fn multiline() -> Self {
        Self {
            breaks: Breaks::Keep,
            ..Self::default()
        }
    }

    pub fn is_multiline(&self) -> bool {
        self.breaks == Breaks::Keep
    }

    /// 换成新的内容，光标在末尾。之前的编辑不能再撤销。
    pub fn reset(&mut self, text: &str) {
        self.draft = Draft::new(self.clean(text));
        self.undo.clear();
        self.redo.clear();
        self.typing = false;
        self.composing = None;
    }

    pub fn draft(&self) -> &Draft {
        &self.draft
    }

    pub fn text(&self) -> &str {
        self.draft.text()
    }

    pub fn is_composing(&self) -> bool {
        self.draft.marked().is_some()
    }

    pub fn is_all_selected(&self) -> bool {
        self.draft.has_selection() && self.draft.selection().len() == self.text().len()
    }

    /// 光标附近、最多 `limit` 字节的范围。很长的地址只排版这一段。
    pub fn window(&self, limit: usize) -> Range<usize> {
        let (text, caret) = (self.text(), self.draft.caret());
        let half = limit / 2;
        text.ceil_char_boundary(caret.saturating_sub(half))
            ..text.floor_char_boundary(caret.saturating_add(half))
    }

    pub fn select_all(&mut self) -> LineUpdate {
        self.typing = false;
        self.draft.select_all();
        LineUpdate::Moved
    }

    /// 处理编辑键。确认、取消和普通字符由调用方处理，拼写期间的按键全部留给输入法。
    pub fn key(&mut self, key: KeyInput<'_>, clipboard: &mut impl TextClipboard) -> LineUpdate {
        if self.is_composing() {
            return LineUpdate::Propagate;
        }
        if let Some(action) = key.text_key() {
            return self.apply(action);
        }
        if key.key == "enter" && self.is_multiline() {
            self.record(false);
            self.draft.insert("\n");
            return LineUpdate::Changed;
        }
        if key.paste_shortcut() {
            return clipboard
                .read_text()
                .map_or(LineUpdate::Handled, |text| self.insert(&text));
        }
        if !key.accel() || key.alt {
            return LineUpdate::Propagate;
        }
        match key.key {
            "c" | "C" => {
                if self.draft.has_selection() {
                    clipboard.write_text(self.draft.selected_text().to_owned());
                }
                LineUpdate::Handled
            }
            "x" | "X" => {
                if !self.draft.has_selection() {
                    return LineUpdate::Handled;
                }
                clipboard.write_text(self.draft.selected_text().to_owned());
                self.record(false);
                self.draft.take_selection();
                LineUpdate::Changed
            }
            "z" | "Z" => self.travel(key.shift),
            "y" | "Y" if !cfg!(target_os = "macos") => self.travel(true),
            _ => LineUpdate::Propagate,
        }
    }

    fn apply(&mut self, action: TextKey) -> LineUpdate {
        let before = self.draft.clone();
        if !self.draft.apply(action) {
            return LineUpdate::Handled;
        }
        if before.text() == self.draft.text() {
            self.typing = false;
            return LineUpdate::Moved;
        }
        let after = std::mem::replace(&mut self.draft, before);
        self.record(false);
        self.draft = after;
        LineUpdate::Changed
    }

    /// 键入或粘贴的文字，替换当前选区。
    pub fn insert(&mut self, text: &str) -> LineUpdate {
        self.replace_utf16(None, text)
    }

    /// 键盘产生的字符，控制字符不属于文字。
    pub fn type_text(&mut self, text: &str) -> LineUpdate {
        if text.chars().all(char::is_control) {
            return LineUpdate::Propagate;
        }
        self.insert(text)
    }

    /// 替换指定的 UTF-16 区间。未指定时优先覆盖输入法拼写，否则替换当前选区。
    pub fn replace_utf16(&mut self, range: Option<Range<usize>>, text: &str) -> LineUpdate {
        // 确认候选时的单个换行或制表符不应覆盖拼写。
        if range.is_none()
            && matches!(text, "\r" | "\n" | "\t")
            && (self.is_composing() || !self.is_multiline())
        {
            return LineUpdate::Handled;
        }
        let text = self.clean(text);
        if text.is_empty() && range.is_none() && !self.is_composing() && !self.draft.has_selection()
        {
            return LineUpdate::Handled;
        }
        let one = text.chars().count() == 1 && !text.starts_with(char::is_whitespace);
        if let Some(before) = self.composing.take() {
            let now = std::mem::replace(&mut self.draft, before);
            self.record(false);
            self.draft = now;
        } else {
            self.record(one && range.is_none() && !self.draft.has_selection());
        }
        self.draft.replace_utf16(range, &text);
        LineUpdate::Changed
    }

    /// 更新输入法的拼写。`selected` 相对于新拼写，两个区间均使用 UTF-16。
    pub fn mark_utf16(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    ) -> LineUpdate {
        // Windows 提交后还会发一条空的标记更新。
        if text.is_empty() && range.is_none() && !self.is_composing() {
            return LineUpdate::Handled;
        }
        if self.composing.is_none() {
            self.composing = Some(self.draft.clone());
        }
        let text = self.clean(text);
        self.draft.replace_and_mark_utf16(range, &text, selected);
        if self.is_composing() {
            LineUpdate::Preedit
        } else {
            self.finish_composition()
        }
    }

    /// 结束拼写并保留已有的文字。
    pub fn unmark(&mut self) -> LineUpdate {
        if !self.is_composing() {
            return LineUpdate::Handled;
        }
        self.draft.unmark();
        self.finish_composition()
    }

    fn finish_composition(&mut self) -> LineUpdate {
        if let Some(before) = self.composing.take() {
            let now = std::mem::replace(&mut self.draft, before);
            self.record(false);
            self.draft = now;
        }
        LineUpdate::Changed
    }

    /// 放弃拼写，恢复开始前的文字和选区，避免误删原先选中的内容。
    pub fn cancel_composition(&mut self) -> LineUpdate {
        let Some(before) = self.composing.take() else {
            return LineUpdate::Handled;
        };
        self.draft = before;
        LineUpdate::Moved
    }

    /// `index` 为排版系统命中的 UTF-8 字节偏移。拖动或按住 Shift 时沿用选区锚点。
    pub fn select_at(&mut self, index: usize, extend: bool, click_count: usize) {
        let _ = self.unmark();
        self.typing = false;
        if extend {
            self.draft.extend_to(index);
        } else {
            self.draft.place(index);
        }
        match click_count {
            2 => self.draft.select_word_around(self.draft.caret()),
            3.. if self.is_multiline() => self.draft.select_line_at(self.draft.caret()),
            3.. => {
                self.draft.select_all();
            }
            _ => {}
        }
    }

    pub fn select_utf16(&mut self, range: Range<usize>, reversed: bool) {
        self.typing = false;
        self.draft
            .select_range(self.draft.range_from_utf16(range), reversed);
    }

    fn clean(&self, text: &str) -> String {
        match self.breaks {
            Breaks::Drop => text.replace(['\r', '\n', '\t'], ""),
            Breaks::Space => text.replace("\r\n", " ").replace(['\r', '\n', '\t'], " "),
            Breaks::Keep => text.replace("\r\n", "\n").replace('\r', "\n"),
        }
    }

    /// 改动前调用，把当前内容加入撤销记录。
    fn record(&mut self, typing: bool) {
        self.redo.clear();
        if typing && self.typing {
            return;
        }
        self.typing = typing;
        let limit = (UNDO_BYTES / self.text().len().max(1)).clamp(1, UNDO_STEPS);
        if self.undo.len() >= limit {
            self.undo.drain(..=self.undo.len() - limit);
        }
        self.undo.push(self.draft.clone());
    }

    fn travel(&mut self, redo: bool) -> LineUpdate {
        self.typing = false;
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some(draft) = from.pop() else {
            return LineUpdate::Handled;
        };
        to.push(std::mem::replace(&mut self.draft, draft));
        LineUpdate::Changed
    }
}

#[cfg(test)]
mod tests;
