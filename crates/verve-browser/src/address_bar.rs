//! 地址栏的编辑状态与键盘行为，不依赖具体 UI renderer。

mod completion;
pub use completion::AddressCandidates;

use crate::shell::keys::{KeyInput, TextClipboard};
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

const PREVIEW_BYTES: usize = 512;
const DATA_SUMMARY: &str = "data:  ·  Embedded document";

#[derive(Debug, PartialEq, Eq)]
pub enum AddressContent<'a> {
    Placeholder,
    Text(&'a str),
    Selected(&'a str),
    Editing {
        before: &'a str,
        preedit: &'a str,
        after: &'a str,
    },
}

/// Pure editing state for the browser's single-line URL bar (tested without a window).
#[derive(Clone, Debug, Default)]
pub struct UrlEditor {
    text: String,
    /// 始终指向 UTF-8 字符边界，渲染长地址时可以直接切片。
    caret: usize,
    /// True when the entire URL is selected (e.g. after `Ctrl+L`, `Ctrl+A`, or initial click).
    selected_all: bool,
    /// True while the user is actively editing; cleared on submit, cancel, or blur.
    editing: bool,
    candidates: AddressCandidates,
    /// 预览不写入草稿，继续输入、复制、粘贴时只操作用户实际输入的文字。
    completion: String,
    /// 原生输入法上一次写入的范围，使用 UTF-8 字节偏移。
    marked: Option<std::ops::Range<usize>>,
}

impl UrlEditor {
    /// 只为布局截取光标附近的文本。剪贴板和导航继续读取完整地址。
    pub fn content<'a>(&'a self, focused: bool, preedit: &'a str) -> AddressContent<'a> {
        fn head(s: &str) -> &str {
            &s[..s.floor_char_boundary(PREVIEW_BYTES)]
        }
        fn tail(s: &str) -> &str {
            &s[s.ceil_char_boundary(s.len().saturating_sub(PREVIEW_BYTES))..]
        }
        if self.text.is_empty() && (!focused || preedit.is_empty()) {
            return AddressContent::Placeholder;
        }
        if !focused {
            return AddressContent::Text(if self.text.starts_with("data:") {
                DATA_SUMMARY
            } else {
                head(&self.text)
            });
        }
        if self.selected_all && preedit.is_empty() {
            return AddressContent::Selected(head(&self.text));
        }
        let (before, after) = if self.selected_all {
            ("", "")
        } else {
            self.split_at_caret()
        };
        AddressContent::Editing {
            before: tail(before),
            preedit: tail(preedit),
            after: head(after),
        }
    }

    pub fn new(initial: &str) -> Self {
        let mut editor = Self::default();
        editor.sync_from_navigation(initial);
        editor
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.text[..self.caret].chars().count()
    }

    pub fn is_selected_all(&self) -> bool {
        self.selected_all
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Updates displayed text when the active tab navigates, unless the user is mid-edit.
    pub fn sync_from_navigation(&mut self, url: &str) {
        if self.editing {
            return;
        }
        self.reset_to(url);
    }

    /// Force-resets text (used on tab switch, submit, or Escape cancel).
    pub fn reset_to(&mut self, url: &str) {
        self.marked = None;
        self.candidates = AddressCandidates::default();
        self.completion.clear();
        self.text = if url.eq_ignore_ascii_case(START_URL) {
            String::new()
        } else {
            url.to_owned()
        };
        self.caret = self.text.len();
        self.selected_all = false;
        self.editing = false;
    }

    /// Replaces the text verbatim without URL normalization (used by the console prompt).
    pub fn set_raw(&mut self, value: &str) {
        self.marked = None;
        self.completion.clear();
        self.text = value.to_owned();
        self.caret = self.text.len();
        self.selected_all = false;
        self.editing = true;
    }

    /// Clears the text and resets the caret to column 0.
    pub fn clear(&mut self) {
        self.marked = None;
        self.candidates = AddressCandidates::default();
        self.completion.clear();
        self.text.clear();
        self.caret = 0;
        self.selected_all = false;
        self.editing = false;
    }

    /// Enters edit mode with all text selected (standard browser `Ctrl+L` / click behavior).
    pub fn focus_select_all(&mut self, current_url: &str) {
        if !self.editing {
            self.reset_to(current_url);
        }
        self.select_all();
    }

    fn begin_edit(&mut self) {
        self.marked = None;
        self.completion.clear();
        self.editing = true;
    }

    pub fn select_all(&mut self) {
        self.begin_edit();
        self.selected_all = !self.text.is_empty();
        self.caret = self.text.len();
    }

    pub fn insert(&mut self, snippet: &str) {
        let clean: String = snippet
            .chars()
            .filter(|ch| !matches!(ch, '\r' | '\n' | '\t'))
            .collect();
        if clean.is_empty() {
            return;
        }
        let selection = self.marked.take();
        self.begin_edit();
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
        } else if let Some(range) = selection {
            self.caret = range.start;
            self.text.replace_range(range, "");
        }
        self.text.insert_str(self.caret, &clean);
        self.caret += clean.len();
    }

    #[cfg(feature = "gpui")]
    pub(crate) fn marked_range(&self) -> Option<std::ops::Range<usize>> {
        self.marked.clone()
    }

    #[cfg(feature = "gpui")]
    pub(crate) fn unmark(&mut self) {
        self.marked = None;
    }

    /// 平台给出显式范围时替换该范围，否则替换组合文本或当前选区。
    #[cfg(feature = "gpui")]
    pub(crate) fn native_edit(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        text: &str,
        composing: bool,
    ) {
        let target = range.or_else(|| self.marked.take()).unwrap_or_else(|| {
            if self.selected_all {
                0..self.text.len()
            } else {
                self.caret..self.caret
            }
        });
        self.begin_edit();
        self.selected_all = false;
        self.caret = target.start;
        self.text.replace_range(target, "");
        if composing {
            let start = self.caret;
            self.insert(text);
            self.marked = (self.caret > start).then_some(start..self.caret);
        } else {
            self.type_text(text);
        }
    }

    pub fn backspace(&mut self) {
        self.begin_edit();
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
            return;
        }
        if self.caret == 0 {
            return;
        }
        let start = self.text.floor_char_boundary(self.caret - 1);
        self.text.replace_range(start..self.caret, "");
        self.caret = start;
    }

    pub fn delete(&mut self) {
        self.begin_edit();
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
            return;
        }
        let len = self.text.len();
        if self.caret >= len {
            return;
        }
        let end = self.text.ceil_char_boundary(self.caret + 1);
        self.text.replace_range(self.caret..end, "");
    }

    pub fn move_left(&mut self) {
        self.begin_edit();
        if self.selected_all {
            self.selected_all = false;
            self.caret = 0;
        } else {
            self.caret = self.text.floor_char_boundary(self.caret.saturating_sub(1));
        }
    }

    pub fn move_right(&mut self) {
        self.begin_edit();
        let len = self.text.len();
        if self.selected_all {
            self.selected_all = false;
            self.caret = len;
        } else {
            self.caret = self.text.ceil_char_boundary(self.caret + 1);
        }
    }

    pub fn home(&mut self) {
        self.begin_edit();
        self.selected_all = false;
        self.caret = 0;
    }

    pub fn end(&mut self) {
        self.begin_edit();
        self.selected_all = false;
        self.caret = self.text.len();
    }

    pub fn cut_all(&mut self) -> Option<String> {
        if self.text.is_empty() {
            return None;
        }
        self.begin_edit();
        let taken = std::mem::take(&mut self.text);
        self.caret = 0;
        self.selected_all = false;
        Some(taken)
    }

    /// Splits text into `(before_caret, after_caret)` byte slices for rendering.
    pub fn split_at_caret(&self) -> (&str, &str) {
        self.text.split_at(self.caret)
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
        if input.alt {
            return Propagate;
        }
        if !input.accel() && !input.shift && !self.completion.is_empty() {
            match input.key {
                "escape" | "delete" => {
                    self.completion.clear();
                    return Handled;
                }
                "tab" | "right" | "end" | "enter" => {
                    self.text.push_str(&self.completion);
                    self.end();
                    if input.key != "enter" {
                        return Handled;
                    }
                }
                _ => {}
            }
        }
        match (input.accel(), input.key) {
            (true, "a") => self.select_all(),
            (true, "c") => {
                if !self.text.is_empty() {
                    clipboard.write_text(self.text.clone());
                }
            }
            (true, "x") => {
                if let Some(cut) = self.cut_all() {
                    clipboard.write_text(cut);
                }
            }
            _ if input.paste_shortcut() => {
                if let Some(text) = clipboard.read_text() {
                    self.insert(&text);
                }
            }
            (true, _) => return Propagate,
            (false, "enter") => {
                self.candidates = AddressCandidates::default();
                self.completion.clear();
                self.editing = false;
                self.selected_all = false;
                return Submit(self.text.clone());
            }
            (false, "escape") => return Cancel,
            (false, "backspace") => self.backspace(),
            (false, "delete") => self.delete(),
            (false, "left") => self.move_left(),
            (false, "right") => self.move_right(),
            (false, "home") => self.home(),
            (false, "end") => self.end(),
            (false, _) => {
                let Some(text) = input.text.filter(|s| !s.chars().all(char::is_control)) else {
                    return Propagate;
                };
                self.type_text(text);
            }
        }
        Handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AddressKeyOutcome::*;

    #[test]
    fn preview_limits_layout_without_shortening_the_selection() {
        let url = format!("data:,{}", "字🌱".repeat(1024));
        let mut ed = UrlEditor::new(&url);
        assert_eq!(ed.content(false, ""), AddressContent::Text(DATA_SUMMARY));
        ed.select_all();
        assert!(
            matches!(ed.content(true,""),AddressContent::Selected(s) if s.len()<=PREVIEW_BYTES && url.starts_with(s))
        );
        assert_eq!(
            ed.content(true, "输入"),
            AddressContent::Editing {
                before: "",
                preedit: "输入",
                after: ""
            }
        );
        assert_eq!(ed.cut_all(), Some(url));
    }

    #[test]
    fn preview_tracks_unicode_caret_across_long_text() {
        let mut ed = UrlEditor::new(&"界".repeat(600));
        ed.home();
        ed.insert(&"🌱字".repeat(600));
        ed.move_left();
        assert_eq!(ed.caret(), 1199);
        let AddressContent::Editing { before, after, .. } = ed.content(true, "") else {
            panic!()
        };
        assert!(before.len() <= PREVIEW_BYTES && before.ends_with('🌱'));
        assert!(after.len() <= PREVIEW_BYTES && after.starts_with("字界"));
        ed.backspace();
        ed.delete();
        ed.move_right();
        assert_eq!(ed.caret(), 1199);
        assert!(ed.split_at_caret().0.ends_with("字界"));
    }

    #[derive(Default)]
    struct Clipboard {
        text: Option<String>,
        reads: usize,
    }

    impl TextClipboard for Clipboard {
        fn read_text(&mut self) -> Option<String> {
            self.reads += 1;
            self.text.clone()
        }

        fn write_text(&mut self, text: String) {
            self.text = Some(text);
        }
    }

    fn key(key: &str) -> KeyInput<'_> {
        KeyInput {
            key,
            ..Default::default()
        }
    }

    #[test]
    fn clipboard_shortcuts_preserve_single_line_text_and_only_read_on_paste() {
        let mut editor = UrlEditor::new("页面🌱");
        let mut clipboard = Clipboard::default();
        let ctrl = |key| KeyInput {
            key,
            control: true,
            ..Default::default()
        };
        assert_eq!(editor.handle_key(ctrl("c"), &mut clipboard), Handled);
        assert_eq!(clipboard.text.as_deref(), Some("页面🌱"));
        assert_eq!(editor.text(), "页面🌱");
        assert_eq!(editor.handle_key(ctrl("x"), &mut clipboard), Handled);
        assert_eq!(editor.text(), "");
        editor.handle_key(ctrl("c"), &mut clipboard);
        assert_eq!(clipboard.text.as_deref(), Some("页面🌱"));
        assert_eq!(clipboard.reads, 0);

        editor.set_raw("old");
        editor.handle_key(ctrl("a"), &mut clipboard);
        clipboard.text = Some("地\r\n址\t🌱".into());
        let paste = KeyInput {
            platform: true,
            ..key("v")
        };
        assert_eq!(editor.handle_key(paste, &mut clipboard), Handled);
        assert_eq!(editor.text(), "地址🌱");
        assert_eq!(editor.caret(), 3);
        assert_eq!(clipboard.reads, 1);

        editor.select_all();
        clipboard.text = Some("one".into());
        assert_eq!(editor.handle_key(ctrl("V"), &mut clipboard), Handled);
        assert_eq!(editor.text(), "one");
        if !cfg!(target_os = "macos") {
            let insert = KeyInput {
                shift: true,
                ..key("insert")
            };
            clipboard.text = Some("two".into());
            assert_eq!(editor.handle_key(insert, &mut clipboard), Handled);
            assert_eq!(editor.text(), "onetwo");
            assert_eq!(clipboard.reads, 3);
        }
    }

    #[test]
    fn address_completion_is_separate_from_typing_deletion_and_paste() {
        use crate::shell::tabs::Tabs;
        use crate::workspace::{SavedTab, Workspace};

        let workspace = Workspace::default();
        let tabs = Tabs::<SavedTab> {
            workspace: &workspace,
            tabs: &[],
            active: 0,
            fullscreen: false,
        };
        let mut editor = UrlEditor::default();
        let mut clipboard = Clipboard::default();
        editor.focus_address(START_URL, tabs.address_candidates(None));
        editor.type_text("git");
        assert_eq!(editor.completion(), "hub.com");
        assert_eq!(editor.handle_key(key("escape"), &mut clipboard), Handled);
        assert_eq!(editor.text(), "git");
        assert!(editor.completion().is_empty());
        editor.type_text("h");
        editor.handle_key(key("backspace"), &mut clipboard);
        assert_eq!(editor.text(), "git");
        assert!(editor.completion().is_empty());
        editor.select_all();
        editor.insert("git");
        assert!(editor.completion().is_empty());
        editor.type_text(" search");
        assert!(editor.completion().is_empty());
        editor.select_all();
        editor.type_text("git");
        assert_eq!(
            editor.handle_key(key("enter"), &mut clipboard),
            Submit("github.com".into())
        );
        assert!(editor.completion().is_empty());
    }

    #[test]
    fn editing_survives_navigation_until_submit_or_host_reset() {
        let mut editor = UrlEditor::new(START_URL);
        let mut clipboard = Clipboard::default();
        assert_eq!(editor.text(), "");
        let input = KeyInput {
            text: Some("文字🌱"),
            ..key("a")
        };
        assert_eq!(editor.handle_key(input, &mut clipboard), Handled);
        editor.sync_from_navigation("https://example.org/");
        editor.handle_key(key("left"), &mut clipboard);
        assert_eq!(editor.split_at_caret(), ("文字", "🌱"));
        editor.handle_key(key("delete"), &mut clipboard);
        assert_eq!(editor.handle_key(key("escape"), &mut clipboard), Cancel);
        assert_eq!(editor.text(), "文字");
        editor.reset_to("https://example.org/");
        editor.select_all();
        assert_eq!(
            editor.handle_key(key("enter"), &mut clipboard),
            Submit("https://example.org/".into())
        );
        assert!(!editor.is_editing());
        assert!(!editor.is_selected_all());
        editor.sync_from_navigation(START_URL);
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn unrelated_keys_propagate_without_changing_selection_or_reading_clipboard() {
        let mut editor = UrlEditor::new("draft");
        editor.select_all();
        let mut clipboard = Clipboard::default();
        for input in [
            KeyInput {
                control: true,
                text: Some("r"),
                ..key("r")
            },
            KeyInput {
                control: true,
                alt: true,
                ..key("v")
            },
            KeyInput {
                alt: true,
                ..key("left")
            },
            KeyInput {
                text: Some("\t"),
                ..key("tab")
            },
            key("f5"),
        ] {
            assert_eq!(editor.handle_key(input, &mut clipboard), Propagate);
        }
        assert!(editor.is_selected_all());
        assert_eq!(editor.text(), "draft");
        assert_eq!(clipboard.reads, 0);
    }

    #[test]
    fn editor_select_all_insert_and_caret_movement() {
        let mut ed = UrlEditor::new("https://example.com");
        assert_eq!(ed.text(), "https://example.com");
        ed.focus_select_all("https://example.com");
        assert!(ed.is_selected_all());

        ed.insert("rust-lang.org");
        assert_eq!(ed.text(), "rust-lang.org");
        assert!(!ed.is_selected_all());

        ed.move_left();
        ed.move_left();
        ed.move_left();
        assert_eq!(ed.split_at_caret(), ("rust-lang.", "org"));

        ed.backspace();
        assert_eq!(ed.text(), "rust-langorg");
        ed.insert(".");
        assert_eq!(ed.text(), "rust-lang.org");

        ed.home();
        ed.insert("https://");
        assert_eq!(ed.text(), "https://rust-lang.org");
        ed.end();
        ed.insert("/learn");
        assert_eq!(ed.text(), "https://rust-lang.org/learn");
    }
}
