use super::*;
use PaletteUpdate::{Event, Handled, Preedit, Propagate, Reveal, SelectionChanged};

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

fn edit(
    model: &mut PaletteModel,
    change: impl FnOnce(&mut LineEditor) -> LineUpdate,
) -> PaletteUpdate {
    let update = change(model.edit());
    model.updated(update)
}

fn key(key: &str) -> KeyInput<'_> {
    KeyInput {
        key,
        ..Default::default()
    }
}

#[test]
fn fuzzy_order_prefers_exact_prefix_word_substring_then_abbreviation() {
    let scores = ["Tab", "Tabs", "Pin tab", "Stable", "Tools and boosts"]
        .map(|title| fuzzy_score(" TAB ", title).expect("title matches"));
    assert!(scores.windows(2).all(|s| s[0] > s[1]), "{scores:?}");
    assert_eq!(fuzzy_score(" ", "Anything"), Some(0));
    assert_eq!(fuzzy_score("vvs", "Verve"), None);
    assert_eq!(fuzzy_score("more", "demo"), None);
    assert!(fuzzy_score("新空", "新建个人空间").is_some());
    assert!(fuzzy_score("🔎ü", "🔎 Über uns").is_some());
    assert!(fuzzy_score("dt", "Dev Tools") > fuzzy_score("dt", "Data"));
    assert!(fuzzy_score("hs", "History Search") > fuzzy_score("hs", "History"));
}

#[test]
fn reset_and_replacement_select_only_current_results() {
    let mut model = PaletteModel::default();
    model.open("Search", "old");
    let mut clipboard = Clipboard::default();
    assert_eq!(model.on_key(key("tab"), 4, &mut clipboard), Handled);
    // 没有结果时，下方向键与普通单行输入一样移动光标。
    assert_eq!(
        model.on_key(key("down"), 4, &mut clipboard),
        SelectionChanged
    );
    assert_eq!(model.submit(), PaletteEvent::Submit(None, "old".into()));
    let rows = |n: usize| {
        (0..n)
            .map(|i| Row::new(ChromeIcon::Globe, i.to_string(), "", ""))
            .collect()
    };
    model.set_rows(rows(6));
    assert_eq!(model.on_key(key("up"), 4, &mut clipboard), Reveal(5));
    assert_eq!(model.on_key(key("down"), 4, &mut clipboard), Reveal(0));
    let back = KeyInput {
        shift: true,
        ..key("tab")
    };
    assert_eq!(model.on_key(back, 4, &mut clipboard), Reveal(5));
    assert_eq!(model.on_key(key("pageup"), 4, &mut clipboard), Reveal(1));
    assert_eq!(
        model.on_key(key("pagedown"), usize::MAX, &mut clipboard),
        Reveal(5)
    );
    model.set_rows(rows(2));
    assert_eq!(model.activate(5), None);
    assert_eq!(model.selected(), Some(0));
    assert_eq!(
        model.activate(1),
        Some(PaletteEvent::Submit(Some(1), "old".into()))
    );
    model.open("Name\nspace", "next");
    assert_eq!(model.placeholder(), "Name space");
    assert_eq!(model.draft().selected_text(), "next");
    assert_eq!(model.selected(), None);
}

#[test]
fn composition_only_searches_after_commit() {
    let mut model = PaletteModel::default();
    let mut clipboard = Clipboard::default();
    model.open("", "old");
    let mark = |model: &mut PaletteModel, text: &str| {
        edit(model, |line| line.mark_utf16(None, text, None))
    };
    assert_eq!(
        edit(&mut model, |line| line.insert("🌱\t")),
        Event(PaletteEvent::Changed("🌱 ".into()))
    );
    assert_eq!(mark(&mut model, "g"), Preedit);
    assert_eq!(mark(&mut model, "gong"), Preedit);
    for name in ["up", "enter", "escape", "backspace"] {
        assert_eq!(model.on_key(key(name), 4, &mut clipboard), Propagate);
    }
    assert_eq!(edit(&mut model, |line| line.insert("\n")), Handled);
    assert_eq!(model.draft().text(), "🌱 gong");
    assert_eq!(
        edit(&mut model, |line| line.insert("工作")),
        Event(PaletteEvent::Changed("🌱 工作".into()))
    );
    assert_eq!(mark(&mut model, ""), Handled);
    assert_eq!(edit(&mut model, LineEditor::unmark), Handled);
    let home = |line: &mut LineEditor| line.mark_utf16(Some(3..5), "家", None);
    assert_eq!(edit(&mut model, home), Preedit);
    assert_eq!(
        edit(&mut model, LineEditor::unmark),
        Event(PaletteEvent::Changed("🌱 家".into()))
    );
}

#[test]
fn editing_uses_graphemes_and_only_pastes_through_text_input() {
    let mut model = PaletteModel::default();
    let mut clipboard = Clipboard::default();
    model.open("", "foo 👨‍👩‍👧");
    model.edit().select_at(0, false, 2);
    model.edit().select_at(4, true, 1);
    assert_eq!(model.draft().selected_text(), "foo ");
    let cut = KeyInput::accel_key("x");
    assert_eq!(
        model.on_key(cut, 4, &mut clipboard),
        Event(PaletteEvent::Changed("👨‍👩‍👧".into()))
    );
    assert_eq!(clipboard.0.as_deref(), Some("foo "));
    assert_eq!(
        model.on_key(key("right"), 4, &mut clipboard),
        SelectionChanged
    );
    assert_eq!(
        model.on_key(key("backspace"), 4, &mut clipboard),
        Event(PaletteEvent::Changed(String::new()))
    );
    clipboard.0 = Some("🌱\n工作".into());
    let paste = KeyInput::accel_key("v");
    assert_eq!(
        model.on_key(paste, 4, &mut clipboard),
        Event(PaletteEvent::Changed("🌱 工作".into()))
    );
    model.edit().select_utf16(0..2, true);
    assert!(model.draft().is_reversed());
    assert_eq!(model.draft().selected_text(), "🌱");
    let regular = KeyInput {
        text: Some("a"),
        ..key("a")
    };
    assert_eq!(model.on_key(regular, 4, &mut clipboard), Propagate);
    assert_eq!(model.draft().text(), "🌱 工作");
}
