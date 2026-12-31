//! 输入框里的光标键。自动换行的位置来自排版，因此需要完整的页面。

use verve_dom::{Key, Modifiers};

use super::layout::{eval_text, on_page, setup};

const NONE: Modifiers = Modifiers {
    ctrl: false,
    shift: false,
    alt: false,
    meta: false,
};
const SHIFT: Modifiers = Modifiers {
    shift: true,
    ..NONE
};
/// 到全文首尾的组合键：macOS 是 Command 加上下方向键，其他系统是 Ctrl 加 Home、End。
const TEXT_START: (&str, Modifiers) = if cfg!(target_os = "macos") {
    ("ArrowUp", Modifiers { meta: true, ..NONE })
} else {
    ("Home", Modifiers { ctrl: true, ..NONE })
};

struct Field {
    runtime: verve::Runtime,
    document: verve_dom::Document,
    // 布局回调随它一起失效。
    _layout: verve_page::PageLayout,
}

impl Field {
    /// `at` 是初始光标。测试字体每个字符等宽。
    fn new(html: &str, at: usize) -> Self {
        let (mut runtime, document, layout) = setup(&format!(
            "<!doctype html><style>textarea {{ font: 16px monospace; padding: 0; border: 0; \
             height: 200px; resize: none }}</style>{html}"
        ));
        eval_text(
            &mut runtime,
            &format!("t.focus(); t.setSelectionRange({at}, {at}); ''"),
        );
        Self {
            runtime,
            document,
            _layout: layout,
        }
    }

    fn press(&mut self, name: &str, modifiers: Modifiers) -> String {
        self.document.key_down(
            &mut self.runtime,
            &Key {
                modifiers,
                ..Key::named(name)
            },
        );
        self.selection()
    }

    fn selection(&mut self) -> String {
        eval_text(
            &mut self.runtime,
            "t.selectionStart === t.selectionEnd ? String(t.selectionStart) : t.selectionStart + '-' + t.selectionEnd",
        )
    }
}

#[test]
fn arrows_move_between_lines_and_keep_the_column_across_a_short_one() {
    on_page(|| {
        let text = "abcdefgh\nxy\n\n12345678\n";
        let mut field = Field::new(&format!("<textarea id=t>{text}</textarea>"), 6);
        assert_eq!(field.press("ArrowDown", NONE), "11");
        assert_eq!(field.press("ArrowDown", NONE), "12");
        assert_eq!(field.press("ArrowDown", NONE), "19", "the column is kept");
        assert_eq!(field.press("ArrowDown", NONE), "22", "the empty last line");
        assert_eq!(field.press("ArrowUp", NONE), "19");
        assert_eq!(field.press("ArrowUp", SHIFT), "12-19");
        assert_eq!(field.press("ArrowLeft", NONE), "12");
        // 横向移动后以新位置为准。
        assert_eq!(field.press("ArrowUp", NONE), "9");
        assert_eq!(field.press("End", NONE), "11");
        assert_eq!(field.press("Home", NONE), "9");
        let (key, held) = TEXT_START;
        assert_eq!(field.press(key, held), "0");
    });
}

#[test]
fn wrapped_lines_count_as_lines() {
    on_page(|| {
        let mut field = Field::new("<textarea id=t cols=10>aaaa bbbb cccc dddd</textarea>", 2);
        let end: usize = field.press("End", NONE).parse().expect("one caret");
        assert!(end < 19, "the text wraps: {end}");
        let next: usize = field.press("Home", NONE).parse().expect("one caret");
        assert_eq!(next, 0);
        let below: usize = field.press("ArrowDown", NONE).parse().expect("one caret");
        assert_eq!(below, end + 1, "the next line starts after the space");
        assert_eq!(field.press("ArrowUp", NONE), "0");
    });
}

#[test]
fn deleting_to_the_line_start_stops_at_the_wrap_and_reports_its_kind() {
    on_page(|| {
        let mut field = Field::new("<textarea id=t cols=10>aaaa bbbb cccc dddd</textarea>", 19);
        eval_text(
            &mut field.runtime,
            "globalThis.kinds = []; t.addEventListener('beforeinput', e => kinds.push(e.inputType)); ''",
        );
        let word = if cfg!(target_os = "macos") {
            Modifiers { alt: true, ..NONE }
        } else {
            Modifiers { ctrl: true, ..NONE }
        };
        field.press("Backspace", word);
        assert_eq!(eval_text(&mut field.runtime, "t.value"), "aaaa bbbb cccc ");
        if cfg!(target_os = "macos") {
            field.press("Backspace", Modifiers { meta: true, ..NONE });
            let left = eval_text(&mut field.runtime, "t.value");
            assert!(left.starts_with("aaaa") && left.len() < 15, "{left:?}");
            let kinds = eval_text(&mut field.runtime, "kinds.join(' ')");
            assert_eq!(kinds, "deleteWordBackward deleteSoftLineBackward");
        }
    });
}

/// 可编辑区域里的光标，写成「所在块的 id 加块内第几个字符」。
const PLACE: &str = "(() => {
    const s = getSelection(), n = s.focusNode, o = s.focusOffset;
    const block = (n.nodeType === 3 ? n.parentElement : n).closest('[id]');
    const r = document.createRange();
    r.setStart(block, 0); r.setEnd(n, o);
    return block.id + r.toString().length + (s.isCollapsed ? '' : '+' + s.toString().length);
})()";

impl Field {
    /// `t` 是可编辑区域，光标放在元素 `block` 的第一段文字的 `at` 处。
    fn rich(html: &str, block: &str, at: usize) -> Self {
        let (mut runtime, document, layout) = setup(&format!(
            "<!doctype html><style>#t {{ font: 16px monospace; width: 100px }} \
             p, div {{ margin: 0 }}</style>{html}"
        ));
        eval_text(
            &mut runtime,
            &format!("t.focus(); getSelection().collapse({block}.firstChild, {at}); ''"),
        );
        Self {
            runtime,
            document,
            _layout: layout,
        }
    }

    fn walk(&mut self, keys: &[&str]) -> String {
        let places: Vec<String> = keys
            .iter()
            .map(|key| {
                self.press(key, NONE);
                eval_text(&mut self.runtime, PLACE)
            })
            .collect();
        places.join(" ")
    }
}

#[test]
fn an_editable_region_moves_by_drawn_lines_and_keeps_the_column() {
    on_page(|| {
        let html = "<div id=t contenteditable><p id=a>abcdefgh</p><p id=b>xy</p>\
                    <p id=c><br></p><p id=d>12345678</p></div>";
        let mut field = Field::rich(html, "a", 6);
        assert_eq!(
            field.walk(&["ArrowDown", "ArrowDown", "ArrowDown", "ArrowUp", "ArrowUp"]),
            "b2 c0 d6 c0 b2"
        );
        assert_eq!(field.walk(&["ArrowUp", "End", "Home"]), "a6 a8 a0");
        field.press("ArrowDown", SHIFT);
        assert!(eval_text(&mut field.runtime, PLACE).starts_with("b0+"));
    });
}

#[test]
fn wrapped_and_preserved_lines_of_an_editable_region_count_as_lines() {
    on_page(|| {
        let html = "<div id=t contenteditable><p id=a>aaaa bbbb cccc dddd</p></div>";
        let mut field = Field::rich(html, "a", 2);
        let end = field.walk(&["End"]);
        let end: usize = end[1..].parse().expect("a caret in the paragraph");
        assert!(end < 19, "the text wraps: {end}");
        assert_eq!(
            field.walk(&["Home", "ArrowDown", "ArrowUp"]),
            format!("a0 a{} a0", end + 1)
        );

        let html = "<div id=t contenteditable style='white-space: pre-wrap'>abcd\n\nefgh</div>";
        let mut field = Field::rich(html, "t", 3);
        assert_eq!(field.walk(&["ArrowDown", "ArrowDown"]), "t5 t9");
        assert_eq!(field.walk(&["ArrowUp", "ArrowUp"]), "t5 t3");
    });
}

#[test]
fn moving_down_stays_in_the_column_of_a_table() {
    on_page(|| {
        let html = "<div id=t contenteditable style='width: 400px'><table><tr><td id=a>aaaa</td>\
                    <td id=b>bbbb</td></tr><tr><td id=c>cccc</td><td id=d>dddd</td></tr></table></div>";
        let mut field = Field::rich(html, "b", 2);
        assert_eq!(field.walk(&["ArrowDown", "ArrowUp"]), "d2 b2");
    });
}
