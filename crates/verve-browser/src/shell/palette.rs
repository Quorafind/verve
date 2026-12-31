//! 命令栏的匹配、选择与单行编辑。宿主只需提供按键、剪贴板、输入法更新和可见行数。
//! 提交索引对应最近一次 `set_rows` 提供的顺序，切换搜索结果时从第一行重新开始。

use verve_dom::Draft;

use super::icons::ChromeIcon;
use super::keys::{KeyInput, TextClipboard};
use super::line::{LineEditor, LineUpdate};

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

pub struct PaletteModel {
    placeholder: String,
    line: LineEditor,
    rows: Vec<Row>,
    selected: usize,
}

impl Default for PaletteModel {
    fn default() -> Self {
        Self {
            placeholder: String::new(),
            line: LineEditor::text_field(),
            rows: Vec::new(),
            selected: 0,
        }
    }
}

impl PaletteModel {
    pub fn open(&mut self, placeholder: &str, initial: &str) {
        self.placeholder = placeholder.replace(['\r', '\n', '\t'], " ");
        self.line.reset(initial);
        let _ = self.line.select_all();
        self.set_rows(Vec::new());
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    /// 使用与网页相同的字素边界和 UTF-16 转换，供宿主排版、绘制和查询选区。
    pub fn draft(&self) -> &Draft {
        self.line.draft()
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.selected = 0;
    }

    /// 同一份列表的内容更新，例如下载进度。保留当前选中的位置。
    pub fn update_rows(&mut self, rows: Vec<Row>) {
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        self.rows = rows;
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn selected(&self) -> Option<usize> {
        (!self.rows.is_empty()).then_some(self.selected)
    }

    pub fn submit(&self) -> PaletteEvent {
        PaletteEvent::Submit(self.selected(), self.line.text().to_owned())
    }

    /// 结果异步刷新时，来自旧列表的越界点击不能提交当前文本。
    pub fn activate(&mut self, index: usize) -> Option<PaletteEvent> {
        self.rows.get(index)?;
        self.selected = index;
        Some(self.submit())
    }

    /// 普通字符由宿主的文本输入回调交给 [`PaletteModel::edit`]，避免同时处理按键造成双写。
    pub fn on_key(
        &mut self,
        key: KeyInput<'_>,
        visible_rows: usize,
        clipboard: &mut impl TextClipboard,
    ) -> PaletteUpdate {
        if self.line.is_composing() {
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
            _ => {
                let update = self.line.key(key, clipboard);
                self.updated(update)
            }
        }
    }

    /// 编辑输入框里的文字，例如输入法、粘贴和鼠标选区，结果由 [`PaletteModel::updated`] 转换。
    pub fn edit(&mut self) -> &mut LineEditor {
        &mut self.line
    }

    pub fn line(&self) -> &LineEditor {
        &self.line
    }

    pub fn updated(&self, update: LineUpdate) -> PaletteUpdate {
        match update {
            LineUpdate::Propagate => PaletteUpdate::Propagate,
            LineUpdate::Handled => PaletteUpdate::Handled,
            LineUpdate::Moved => PaletteUpdate::SelectionChanged,
            LineUpdate::Preedit => PaletteUpdate::Preedit,
            LineUpdate::Changed => {
                PaletteUpdate::Event(PaletteEvent::Changed(self.line.text().to_owned()))
            }
        }
    }
}

#[cfg(test)]
mod tests;
