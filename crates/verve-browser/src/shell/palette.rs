//! 命令栏的匹配、选择与单行编辑。宿主只需提供按键、剪贴板、输入法更新和可见行数。
//! 提交索引对应最近一次 `set_rows` 提供的顺序，切换搜索结果时从第一行重新开始。

use std::ops::Range;

use verve_dom::Draft;

use super::icons::ChromeIcon;
use super::keys::{KeyInput, TextClipboard};

/// 越大越匹配。优先完整词、前缀、词首，其次匹配连续子串和有序缩写。
/// 单次线性扫描缩写，避免对长 URL 构造查询长度 × 候选长度的矩阵。
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    let query = query.trim();
    if query.is_empty() {
        return Some(0);
    }
    let query = query.to_lowercase();
    let text = candidate.trim().to_lowercase();
    if text == query {
        return Some(10_000);
    }
    let length = text.chars().take(150).count() as i64;
    if text.starts_with(&query) {
        return Some(9_000 - length);
    }
    let mut substring = None;
    for (i, _) in text.match_indices(&query) {
        let word = text[..i].ends_with(|c: char| !c.is_alphanumeric());
        if word {
            return Some(8_000 - length - i.min(500) as i64);
        }
        substring.get_or_insert(7_000 - length - i.min(500) as i64);
    }
    if substring.is_some() {
        return substring;
    }
    // 单独匹配首字母，避免 hs 在 History 的 s 处过早命中，错过 History Search。
    let mut wanted = query.chars().filter(|c| !c.is_whitespace()).peekable();
    let mut initials = wanted.clone();
    let mut word_start = true;
    let mut adjacent = false;
    let mut score: i64 = 2_000 - length;
    let mut partial = None;
    for (i, c) in text.chars().enumerate() {
        if word_start && initials.next_if_eq(&c).is_some() && initials.peek().is_none() {
            return Some(6_500 - length - i.min(200) as i64);
        }
        if wanted.next_if_eq(&c).is_some() {
            score += if word_start {
                65
            } else if adjacent {
                40
            } else {
                0
            };
            if wanted.peek().is_none() {
                partial = Some(score.min(6_000));
            }
            adjacent = true;
        } else {
            score -= 3;
            adjacent = false;
        }
        word_start = !c.is_alphanumeric();
    }
    partial
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteEvent {
    Changed(String),
    /// 无结果时仍可提交文本，例如新空间名称。
    Submit(Option<usize>, String),
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Row {
    pub icon: ChromeIcon,
    pub title: String,
    pub detail: String,
    pub hint: String,
}

impl Row {
    pub fn new(
        icon: ChromeIcon,
        title: impl Into<String>,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            icon,
            title: title.into(),
            detail: detail.into(),
            hint: hint.into(),
        }
    }
}

/// 命令栏对一次输入的处理结果。只有 Propagate 继续交给平台或外层快捷键。
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum PaletteUpdate {
    Propagate,
    Handled,
    Reveal(usize),
    SelectionChanged,
    /// 显示输入法的中间拼写，尚不检索。
    Preedit,
    Event(PaletteEvent),
}

#[derive(Default)]
pub struct PaletteModel {
    placeholder: String,
    draft: Draft,
    rows: Vec<Row>,
    selected: usize,
}

fn single_line(text: &str) -> String {
    text.replace(['\r', '\n', '\t'], " ")
}

impl PaletteModel {
    pub fn open(&mut self, placeholder: &str, initial: &str) {
        self.placeholder = single_line(placeholder);
        self.draft = Draft::new(single_line(initial));
        self.draft.select_all();
        self.set_rows(Vec::new());
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    /// 使用与网页相同的字素边界和 UTF-16 转换，供宿主排版、绘制和查询选区。
    pub fn draft(&self) -> &Draft {
        &self.draft
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.selected = 0;
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn selected(&self) -> Option<usize> {
        (!self.rows.is_empty()).then_some(self.selected)
    }

    pub fn submit(&self) -> PaletteEvent {
        PaletteEvent::Submit(self.selected(), self.draft.text().to_owned())
    }

    /// 结果异步刷新时，来自旧列表的越界点击不能提交当前文本。
    pub fn activate(&mut self, index: usize) -> Option<PaletteEvent> {
        self.rows.get(index)?;
        self.selected = index;
        Some(self.submit())
    }

    /// 普通字符由宿主的文本输入回调交给 replace_utf16，避免同时处理按键造成双写。
    pub fn on_key(
        &mut self,
        key: KeyInput<'_>,
        visible_rows: usize,
        clipboard: &mut impl TextClipboard,
    ) -> PaletteUpdate {
        if self.draft.marked().is_some() {
            return PaletteUpdate::Propagate;
        }
        let count = self.rows.len();
        match key.key {
            "escape" => PaletteUpdate::Event(PaletteEvent::Cancel),
            "enter" => PaletteUpdate::Event(self.submit()),
            "down" | "up" | "tab" | "pageup" | "pagedown" if count != 0 => {
                self.selected = match key.key {
                    "pageup" => self.selected.saturating_sub(visible_rows.max(1)),
                    "pagedown" => self
                        .selected
                        .saturating_add(visible_rows.max(1))
                        .min(count - 1),
                    "up" => (self.selected + count - 1) % count,
                    "tab" if key.shift => (self.selected + count - 1) % count,
                    _ => (self.selected + 1) % count,
                };
                PaletteUpdate::Reveal(self.selected)
            }
            "tab" => PaletteUpdate::Handled,
            _ => self.edit(key, clipboard),
        }
    }

    fn edit(&mut self, key: KeyInput<'_>, clipboard: &mut impl TextClipboard) -> PaletteUpdate {
        let accel = key.accel() && !key.alt;
        let word = key.control || (cfg!(target_os = "macos") && key.alt);
        let draft = &mut self.draft;
        let changed = match key.key {
            "c" | "x" if accel => {
                if draft.has_selection() {
                    clipboard.write_text(draft.selected_text().to_owned());
                }
                key.key == "x" && draft.take_selection()
            }
            "v" if accel => {
                return clipboard
                    .read_text()
                    .map_or(PaletteUpdate::Handled, |text| {
                        self.replace_utf16(None, &text)
                    });
            }
            "backspace" if word => draft.backspace_word(),
            "backspace" => draft.backspace(),
            "delete" => draft.delete(),
            _ => {
                let command = key.platform && cfg!(target_os = "macos");
                let moved = match (key.key, key.shift) {
                    ("a", _) if accel => draft.select_all(),
                    ("home", false) => draft.home(),
                    ("home", true) => draft.extend_home(),
                    ("end", false) => draft.end(),
                    ("end", true) => draft.extend_end(),
                    ("left", false) if command => draft.home(),
                    ("left", true) if command => draft.extend_home(),
                    ("right", false) if command => draft.end(),
                    ("right", true) if command => draft.extend_end(),
                    ("left", false) if word => draft.word_left(),
                    ("left", true) if word => draft.extend_word_left(),
                    ("right", false) if word => draft.word_right(),
                    ("right", true) if word => draft.extend_word_right(),
                    ("left", false) => draft.left(),
                    ("left", true) => draft.extend_left(),
                    ("right", false) => draft.right(),
                    ("right", true) => draft.extend_right(),
                    _ => return PaletteUpdate::Propagate,
                };
                return if moved {
                    PaletteUpdate::SelectionChanged
                } else {
                    PaletteUpdate::Handled
                };
            }
        };
        if changed {
            self.changed()
        } else {
            PaletteUpdate::Handled
        }
    }

    fn changed(&self) -> PaletteUpdate {
        PaletteUpdate::Event(PaletteEvent::Changed(self.draft.text().to_owned()))
    }

    /// index 为排版系统命中的 UTF-8 字节偏移。拖动或按住 Shift 时沿用选区锚点。
    pub fn select_at(&mut self, index: usize, extend: bool, click_count: usize) {
        if extend {
            self.draft.extend_to(index);
        } else {
            self.draft.place(index);
        }
        match click_count {
            2 => self.draft.select_word_around(self.draft.caret()),
            3.. => {
                self.draft.select_all();
            }
            _ => {}
        }
    }

    pub fn select_utf16(&mut self, range: Range<usize>, reversed: bool) {
        self.draft
            .select_range(self.draft.range_from_utf16(range), reversed);
    }

    pub fn unmark(&mut self) -> PaletteUpdate {
        if self.draft.marked().is_none() {
            return PaletteUpdate::Handled;
        }
        self.draft.unmark();
        self.changed()
    }

    /// 未指定替换区间时，优先覆盖输入法拼写，否则替换当前选区。
    pub fn replace_utf16(&mut self, range: Option<Range<usize>>, text: &str) -> PaletteUpdate {
        // 确认候选时的单个换行或制表符不应覆盖拼写。
        if range.is_none() && matches!(text, "\r" | "\n" | "\t") {
            return PaletteUpdate::Handled;
        }
        self.draft.replace_utf16(range, &single_line(text));
        self.changed()
    }

    /// selected 相对于新拼写，两个区间均使用 UTF-16。
    pub fn mark_utf16(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    ) -> PaletteUpdate {
        // Windows 提交后还会发一条空的标记更新。
        if text.is_empty() && range.is_none() && self.draft.marked().is_none() {
            return PaletteUpdate::Handled;
        }
        self.draft
            .replace_and_mark_utf16(range, &single_line(text), selected);
        if self.draft.marked().is_none() {
            self.changed()
        } else {
            PaletteUpdate::Preedit
        }
    }
}

#[cfg(test)]
mod tests;
