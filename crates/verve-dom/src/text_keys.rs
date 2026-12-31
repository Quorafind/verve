//! 文字编辑键的含义。同一组合在 macOS 与其他系统上不同，网页输入框和浏览器自己的输入框都从这里取。

use crate::Modifiers;

/// 光标一次移动或删除的范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Character,
    Word,
    /// 到所在行的行首或行尾，自动换行也算一行。
    Line,
    /// 到所在段落的开头或结尾，以换行符为界。
    Paragraph,
    /// 到全文的开头或结尾。
    Text,
    /// 上一行或下一行。
    Row,
}

/// 一次按键对文字的操作。剪贴板、撤销和提交由各控件自己处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextKey {
    Move {
        motion: Motion,
        forward: bool,
        /// 按住 Shift 时扩展选区。
        extend: bool,
    },
    Delete {
        motion: Motion,
        forward: bool,
    },
    SelectAll,
}

impl TextKey {
    /// `key` 沿用 `KeyboardEvent.key` 的写法，如 `"ArrowLeft"`。
    pub fn of(key: &str, modifiers: Modifiers) -> Option<Self> {
        if cfg!(target_os = "macos") {
            Self::on_mac(key, modifiers)
        } else {
            Self::elsewhere(key, modifiers)
        }
    }

    fn on_mac(key: &str, held: Modifiers) -> Option<Self> {
        let Modifiers {
            ctrl,
            alt,
            shift: extend,
            meta,
        } = held;
        // 系统所有输入框都支持的 Control 组合键。
        if ctrl && !alt && !meta && key.len() == 1 {
            let go = |motion, forward| Self::Move {
                motion,
                forward,
                extend,
            };
            let cut = |motion, forward| Self::Delete { motion, forward };
            return Some(match key.to_ascii_lowercase().as_str() {
                "a" => go(Motion::Paragraph, false),
                "e" => go(Motion::Paragraph, true),
                "b" => go(Motion::Character, false),
                "f" => go(Motion::Character, true),
                "p" => go(Motion::Row, false),
                "n" => go(Motion::Row, true),
                "h" => cut(Motion::Character, false),
                "d" => cut(Motion::Character, true),
                "k" => cut(Motion::Paragraph, true),
                _ => return None,
            });
        }
        let along = match () {
            () if meta => Motion::Line,
            () if alt || ctrl => Motion::Word,
            () => Motion::Character,
        };
        let across = match () {
            () if meta => Motion::Text,
            () if alt || ctrl => Motion::Paragraph,
            () => Motion::Row,
        };
        Self::named(key, held, along, across, meta && !ctrl && !alt)
    }

    fn elsewhere(key: &str, held: Modifiers) -> Option<Self> {
        // Alt 与方向键组合用于前进、后退和菜单。
        if held.alt {
            return None;
        }
        let chord = held.ctrl || held.meta;
        let (along, across) = if chord {
            (Motion::Word, Motion::Paragraph)
        } else {
            (Motion::Character, Motion::Row)
        };
        Self::named(key, held, along, across, chord)
    }

    fn named(
        key: &str,
        held: Modifiers,
        along: Motion,
        across: Motion,
        select_all: bool,
    ) -> Option<Self> {
        let edge = if held.ctrl || held.meta {
            Motion::Text
        } else {
            Motion::Line
        };
        let (motion, forward) = match key {
            "ArrowLeft" => (along, false),
            "ArrowRight" => (along, true),
            "ArrowUp" => (across, false),
            "ArrowDown" => (across, true),
            "Home" => (edge, false),
            "End" => (edge, true),
            "Backspace" | "Delete" => {
                return Some(Self::Delete {
                    motion: along,
                    forward: key == "Delete",
                });
            }
            "a" | "A" if select_all => return Some(Self::SelectAll),
            _ => return None,
        };
        Some(Self::Move {
            motion,
            forward,
            extend: held.shift,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
    };
    const CTRL: Modifiers = Modifiers { ctrl: true, ..NONE };
    const ALT: Modifiers = Modifiers { alt: true, ..NONE };
    const META: Modifiers = Modifiers { meta: true, ..NONE };

    fn go(motion: Motion, forward: bool) -> Option<TextKey> {
        Some(TextKey::Move {
            motion,
            forward,
            extend: false,
        })
    }

    fn cut(motion: Motion, forward: bool) -> Option<TextKey> {
        Some(TextKey::Delete { motion, forward })
    }

    #[test]
    fn command_reaches_line_and_text_edges_and_option_moves_by_word_on_a_mac() {
        let key = TextKey::on_mac;
        assert_eq!(key("ArrowLeft", META), go(Motion::Line, false));
        assert_eq!(key("ArrowRight", ALT), go(Motion::Word, true));
        assert_eq!(key("ArrowUp", META), go(Motion::Text, false));
        assert_eq!(key("ArrowDown", NONE), go(Motion::Row, true));
        assert_eq!(key("Backspace", META), cut(Motion::Line, false));
        assert_eq!(key("Delete", ALT), cut(Motion::Word, true));
        assert_eq!(key("a", META), Some(TextKey::SelectAll));
        assert_eq!(key("a", CTRL), go(Motion::Paragraph, false));
        assert_eq!(key("k", CTRL), cut(Motion::Paragraph, true));
        assert_eq!(key("t", CTRL), None);
        assert_eq!(key("a", NONE), None);
    }

    #[test]
    fn control_moves_by_word_and_alt_is_left_to_the_window_elsewhere() {
        let key = TextKey::elsewhere;
        assert_eq!(key("ArrowLeft", CTRL), go(Motion::Word, false));
        assert_eq!(key("Home", CTRL), go(Motion::Text, false));
        assert_eq!(key("End", NONE), go(Motion::Line, true));
        assert_eq!(key("Backspace", CTRL), cut(Motion::Word, false));
        assert_eq!(key("a", CTRL), Some(TextKey::SelectAll));
        assert_eq!(key("e", CTRL), None);
        assert_eq!(key("ArrowLeft", ALT), None);
    }

    #[test]
    fn rows_keep_the_grapheme_column_and_leave_from_the_near_end_of_a_selection() {
        let mut draft = crate::Draft::new("甲乙\nxy\n😀z");
        let mut go = |forward, extend| {
            draft.apply(TextKey::Move {
                motion: Motion::Row,
                forward,
                extend,
            });
            (draft.split().0.to_owned(), draft.selected_text().to_owned())
        };
        assert_eq!(go(false, false).0, "甲乙\nxy");
        assert_eq!(go(false, true), ("甲乙".into(), "\nxy".into()));
        assert_eq!(go(true, false).0, "甲乙\nxy\n😀z");
    }

    #[test]
    fn deleting_a_line_takes_the_break_when_the_caret_is_already_at_the_edge() {
        let mut draft = crate::Draft::new("one\ntwo");
        let cut = TextKey::Delete {
            motion: Motion::Line,
            forward: false,
        };
        assert!(draft.apply(cut));
        assert_eq!(draft.text(), "one\n");
        assert!(draft.apply(cut));
        assert_eq!(draft.text(), "one");
        assert!(draft.apply(cut));
        assert!(!draft.apply(cut));
    }
}
