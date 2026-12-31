use super::*;
use AddressKeyOutcome::*;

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

fn typed(text: &str) -> KeyInput<'_> {
    KeyInput {
        text: Some(text),
        ..key("a")
    }
}

#[test]
fn the_preview_limits_layout_without_shortening_the_text() {
    let url = format!("data:,{}", "字🌱".repeat(1024));
    let mut editor = UrlEditor::new(&url);
    assert_eq!(editor.preview(), Some(DATA_SUMMARY));
    let mut clipboard = Clipboard::default();
    editor.select_all();
    editor.handle_key(KeyInput::accel_key("x"), &mut clipboard);
    assert_eq!(clipboard.text, Some(url));
    assert_eq!(editor.preview(), None);

    let long = format!("https://example.org/{}", "界".repeat(600));
    let editor = UrlEditor::new(&long);
    let preview = editor.preview().expect("a preview");
    assert!(preview.len() <= PREVIEW_BYTES && long.starts_with(preview));
    assert_eq!(editor.text(), long);
}

#[test]
fn a_paste_drops_line_breaks_and_only_reads_the_clipboard_once() {
    let mut editor = UrlEditor::new("old");
    let mut clipboard = Clipboard::default();
    editor.handle_key(KeyInput::accel_key("a"), &mut clipboard);
    editor.handle_key(KeyInput::accel_key("c"), &mut clipboard);
    assert_eq!(clipboard.text.as_deref(), Some("old"));
    assert_eq!(clipboard.reads, 0);
    clipboard.text = Some("地\r\n址\t🌱".into());
    let paste = KeyInput::accel_key("v");
    assert_eq!(editor.handle_key(paste, &mut clipboard), Handled);
    assert_eq!(editor.text(), "地址🌱");
    assert_eq!(clipboard.reads, 1);

    editor.select_all();
    clipboard.text = Some("one".into());
    assert_eq!(
        editor.handle_key(KeyInput::accel_key("V"), &mut clipboard),
        Handled
    );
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
    assert_eq!(
        editor.handle_key(typed("文字🌱"), &mut clipboard),
        Propagate
    );
    assert_eq!(
        editor.handle_typed_key(typed("文字🌱"), &mut clipboard),
        Handled
    );
    editor.sync_from_navigation("https://example.org/");
    editor.handle_key(key("left"), &mut clipboard);
    assert_eq!(editor.line().draft().split(), ("文字", "🌱"));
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
    editor.sync_from_navigation(START_URL);
    assert_eq!(editor.text(), "");
}

#[test]
fn navigation_to_the_same_address_keeps_the_caret() {
    let mut editor = UrlEditor::new("https://example.org/");
    editor.edit().select_at(5, false, 1);
    editor.editing = false;
    editor.sync_from_navigation("https://example.org/");
    assert_eq!(editor.line().draft().caret(), 5);
}

#[test]
fn unrelated_keys_propagate_without_changing_selection_or_reading_clipboard() {
    let mut editor = UrlEditor::new("draft");
    editor.select_all();
    let mut clipboard = Clipboard::default();
    for input in [
        KeyInput {
            text: Some("r"),
            ..KeyInput::accel_key("r")
        },
        KeyInput {
            alt: true,
            ..KeyInput::accel_key("v")
        },
        KeyInput {
            text: Some("\t"),
            ..key("tab")
        },
        key("f5"),
    ] {
        assert_eq!(editor.handle_typed_key(input, &mut clipboard), Propagate);
    }
    assert!(editor.is_selected_all());
    assert_eq!(editor.text(), "draft");
    assert_eq!(clipboard.reads, 0);
}

#[test]
fn a_composition_keeps_enter_and_escape_for_the_input_method() {
    let mut editor = UrlEditor::new("https://example.org/");
    let mut clipboard = Clipboard::default();
    editor.select_all();
    let _ = editor.edit().mark_utf16(None, "ni", None);
    for name in ["enter", "escape", "left"] {
        assert_eq!(editor.handle_key(key(name), &mut clipboard), Propagate);
    }
    let _ = editor.edit().replace_utf16(None, "你好");
    assert_eq!(
        editor.handle_key(key("enter"), &mut clipboard),
        Submit("你好".into())
    );
}
