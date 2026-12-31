use super::*;
use LineUpdate::{Changed, Handled, Moved, Preedit, Propagate};

#[derive(Default)]
struct Clipboard(Option<String>);

impl TextClipboard for Clipboard {
    fn read_text(&mut self) -> Option<String> {
        self.0.clone()
    }

    fn write_text(&mut self, text: String) {
        self.0 = Some(text);
    }
}

fn press(line: &mut LineEditor, key: KeyInput<'_>) -> LineUpdate {
    line.key(key, &mut Clipboard::default())
}

fn named(key: &str) -> KeyInput<'_> {
    KeyInput {
        key,
        ..Default::default()
    }
}

fn shift(key: &str) -> KeyInput<'_> {
    KeyInput {
        shift: true,
        ..named(key)
    }
}

/// 按词移动的修饰键：macOS 是 Option，其他系统是 Ctrl。
fn word(key: &str) -> KeyInput<'_> {
    KeyInput {
        alt: cfg!(target_os = "macos"),
        control: !cfg!(target_os = "macos"),
        ..named(key)
    }
}

fn line(text: &str) -> LineEditor {
    let mut line = LineEditor::text_field();
    line.reset(text);
    line
}

#[test]
fn moving_extending_and_deleting_follow_the_shared_text_keys() {
    let mut line = line("one two three");
    assert_eq!(press(&mut line, word("left")), Moved);
    assert_eq!(line.draft().split(), ("one two ", "three"));
    assert_eq!(press(&mut line, shift("left")), Moved);
    assert_eq!(press(&mut line, shift("home")), Moved);
    assert_eq!(line.draft().selected_text(), "one two ");
    assert_eq!(press(&mut line, named("backspace")), Changed);
    assert_eq!(line.text(), "three");
    assert_eq!(press(&mut line, named("backspace")), Handled);
    assert_eq!(press(&mut line, named("tab")), Propagate);
}

#[test]
fn typing_is_one_undo_step_and_a_paste_is_its_own() {
    let mut line = line("");
    for letter in ["a", "b", "c"] {
        assert_eq!(line.type_text(letter), Changed);
    }
    assert_eq!(line.insert("1\r\n2"), Changed);
    assert_eq!(line.text(), "abc1 2");
    let undo = KeyInput::accel_key("z");
    assert_eq!(press(&mut line, undo), Changed);
    assert_eq!(line.text(), "abc");
    assert_eq!(press(&mut line, undo), Changed);
    assert_eq!(line.text(), "");
    assert_eq!(press(&mut line, undo), Handled);
    let redo = KeyInput {
        shift: true,
        ..undo
    };
    assert_eq!(press(&mut line, redo), Changed);
    assert_eq!(line.text(), "abc");
}

#[test]
fn a_cancelled_composition_restores_the_selection_and_a_commit_undoes_at_once() {
    let mut line = line("旧名称");
    let _ = line.select_all();
    assert_eq!(line.mark_utf16(None, "xin", None), Preedit);
    assert_eq!(line.mark_utf16(None, "新", None), Preedit);
    assert_eq!(press(&mut line, named("backspace")), Propagate);
    assert_eq!(line.cancel_composition(), Moved);
    assert_eq!(line.draft().selected_text(), "旧名称");
    let _ = line.mark_utf16(None, "xin", None);
    assert_eq!(line.insert("\n"), Handled);
    assert_eq!(line.insert("新"), Changed);
    assert_eq!((line.text(), line.is_composing()), ("新", false));
    assert_eq!(press(&mut line, KeyInput::accel_key("z")), Changed);
    assert_eq!(line.draft().selected_text(), "旧名称");
}

#[test]
fn copy_and_cut_take_only_the_selection() {
    let mut line = line("https://example.org");
    let mut clipboard = Clipboard::default();
    assert_eq!(line.key(KeyInput::accel_key("c"), &mut clipboard), Handled);
    assert_eq!(clipboard.0, None);
    line.select_at(10, false, 2);
    assert_eq!(line.key(KeyInput::accel_key("x"), &mut clipboard), Changed);
    assert_eq!(clipboard.0.as_deref(), Some("example"));
    assert_eq!(line.text(), "https://.org");
    assert_eq!(line.key(KeyInput::accel_key("v"), &mut clipboard), Changed);
    assert_eq!(line.text(), "https://example.org");
}

#[test]
fn the_window_follows_the_caret_in_long_text() {
    let mut line = line(&"界🌱".repeat(2048));
    let window = line.window(512);
    assert!(window.len() <= 512 && window.end == line.text().len());
    line.select_at(7000, false, 1);
    let window = line.window(512);
    assert!(window.contains(&line.draft().caret()));
    assert!(line.text().is_char_boundary(window.start));
}

#[test]
fn text_of_several_lines_keeps_its_breaks_and_tabs() {
    let mut text = LineEditor::multiline();
    text.reset("a {\r\n\tcolor: red;\r}");
    assert_eq!(text.text(), "a {\n\tcolor: red;\n}");
    assert_eq!(press(&mut text, named("enter")), Changed);
    assert_eq!(text.insert("b\r\n\tc"), Changed);
    assert!(text.text().ends_with("}\nb\n\tc"));
    assert_eq!(press(&mut text, KeyInput::accel_key("z")), Changed);
    assert!(text.text().ends_with("}\n"));
    // 连点三次选中一行，输入法确认时的换行不覆盖拼写。
    text.select_at(6, false, 3);
    assert_eq!(text.draft().selected_text().trim_end(), "\tcolor: red;");
    assert_eq!(text.mark_utf16(None, "xin", None), Preedit);
    assert_eq!(text.insert("\n"), Handled);
    assert_eq!(text.cancel_composition(), Moved);
    // 单行文字的回车留给外层确认。
    assert_eq!(press(&mut line("x"), named("enter")), Propagate);
}
