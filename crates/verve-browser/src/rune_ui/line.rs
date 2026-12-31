//! 单行输入的绘制、鼠标选区和输入法。命令栏、地址栏和控制台共用，编辑由 shell 的模型完成。

use rune::{Color, Drag, El, Ime, Phase, Tx, el, row};
use verve_browser::shell::line::{LineEditor, LineUpdate};
use verve_page::CompositionEvent;

use super::{browser::Browser, input, view::label};

/// 光标两侧各参与排版的字节数。
const LAYOUT_BYTES: usize = 1024;
const CARET: f32 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Line {
    Prompt,
    Address,
    Find,
    Dialog,
    #[cfg(feature = "devtools")]
    Console,
}

impl Line {
    fn key(self) -> &'static str {
        match self {
            Self::Prompt => "palette-input",
            Self::Address => "address-input",
            Self::Find => "find-input",
            Self::Dialog => "page-dialog-input",
            #[cfg(feature = "devtools")]
            Self::Console => "devtools-line",
        }
    }
}

pub(super) struct Look {
    pub size: f32,
    /// 光标的高度。
    pub height: f32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    /// 没有焦点时不画光标，也不影响输入法候选窗的位置。
    pub focused: bool,
}

/// 把输入法事件交给输入框。取消拼写会恢复原先选中的文字。
pub(super) fn compose(line: &mut LineEditor, event: &Ime) -> LineUpdate {
    if let Ime::Select(range) = event {
        let _ = line.cancel_composition();
        let range = line.draft().range_to_utf16(range.clone());
        line.select_utf16(range, false);
        return LineUpdate::Moved;
    }
    match input::ime(event) {
        Some(CompositionEvent::Update { text, selection }) => {
            line.mark_utf16(None, &text, selection)
        }
        Some(CompositionEvent::Commit(text)) => line.insert(&text),
        Some(CompositionEvent::Cancel) => line.cancel_composition(),
        None => LineUpdate::Handled,
    }
}

impl Browser {
    /// 可以编辑的输入框，不可用时为 `None`。
    fn line(&self, kind: Line) -> Option<&LineEditor> {
        if !self.window_active {
            return None;
        }
        match kind {
            Line::Prompt => self.prompt_line(),
            Line::Address => {
                (self.editing && !self.basic_interaction_blocked()).then(|| self.address.line())
            }
            Line::Find => self.find_line(),
            Line::Dialog => self.dialog_line(),
            #[cfg(feature = "devtools")]
            Line::Console => self.console_line(),
        }
    }

    fn select_line(&mut self, kind: Line, index: usize, extend: bool, clicks: usize) {
        match kind {
            Line::Prompt => self.select_prompt(index, extend, clicks),
            Line::Address => self.address.edit().select_at(index, extend, clicks),
            Line::Find => self.select_find(index, extend, clicks),
            Line::Dialog => self.select_dialog(index, extend, clicks),
            #[cfg(feature = "devtools")]
            Line::Console => self.select_console(index, extend, clicks),
        }
    }

    fn drag_line(&self, kind: Line, drag: &Drag, tx: &mut Tx) {
        let Some(line) = self.line(kind).filter(|line| !line.is_composing()) else {
            return;
        };
        if drag.phase == Phase::Up {
            return;
        }
        let [x, y] = drag.window_point();
        let extend = drag.phase == Phase::Move || drag.press_mods().shift;
        let clicks = if drag.phase == Phase::Down {
            drag.clicks as usize
        } else {
            1
        };
        let text = line.text().to_owned();
        // 用 Rune 实际排版后的 UTF-8 命中位置，避免用平均字宽估算中文或 emoji。
        tx.text_at_in(kind.key(), x, y, true, move |s: &mut Browser, hit, tx| {
            if s.line(kind).is_none_or(|line| line.text() != text) {
                return;
            }
            let Some(hit) = hit else { return };
            let start = hit
                .key()
                .and_then(|key| key.strip_prefix(kind.key())?.strip_prefix('-'))
                .and_then(|start| start.parse::<usize>().ok());
            if let Some(start) = start {
                s.select_line(kind, start + hit.offset(), extend, clicks);
                tx.instant();
            }
        });
    }
}

/// 按选区、拼写和光标分段绘制，光标两侧分别保留最靠近它的文字。
pub(super) fn field(line: &LineEditor, kind: Line, look: &Look, placeholder: &str) -> El {
    let draft = line.draft();
    let text = draft.text();
    let caret = draft.caret();
    let selected = draft.selection();
    let marked = draft.marked().unwrap_or(caret..caret);
    let mut field = row()
        .key(kind.key())
        .grow(1.)
        .min_w(0.)
        .h(look.height + 10.)
        .center_y()
        // 光标在最右侧时也完整可见。
        .pr(CARET)
        .clip_x()
        .on_drag(move |s: &mut Browser, drag, tx| s.drag_line(kind, drag, tx));
    let window = line.window(LAYOUT_BYTES);
    let mut edges = [
        window.start,
        selected.start,
        selected.end,
        marked.start,
        marked.end,
        caret,
        window.end,
    ]
    .map(|at| at.clamp(window.start, window.end));
    edges.sort_unstable();
    let mut previous = window.start;
    for at in edges.into_iter().chain([window.end + 1]) {
        if at <= previous {
            continue;
        }
        if previous == caret && look.focused {
            // 光标叠在文字之间，不占宽度，移动时两侧的文字不会跟着错开。
            let x = if caret == 0 { 0. } else { -CARET / 2. };
            let mut cursor = el().absolute(x, 0.).size(CARET, look.height).ime_cursor();
            if selected.is_empty() {
                cursor = cursor.fill(Color::srgb(look.accent));
            }
            field = field.child(el().size(0., look.height).child(cursor));
        }
        if previous == window.end {
            break;
        }
        let at = at.min(window.end);
        let color = if marked.contains(&previous) {
            look.accent
        } else {
            look.text
        };
        let mut run = label(&text[previous..at], look.size, 400., color)
            .key(format!("{}-{previous}", kind.key()));
        if at <= caret {
            run = run.truncate_head();
        }
        if selected.contains(&previous) {
            let alpha = if look.focused { 0.25 } else { 0.12 };
            run = run.fill(Color::srgb(look.accent).alpha(alpha));
        }
        field = field.child(run);
        previous = at;
    }
    if text.is_empty() {
        field = field.child(label(placeholder, look.size, 400., look.muted));
    }
    field
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_composition_restores_the_name_and_a_commit_replaces_it_once() {
        let mut line = LineEditor::text_field();
        line.reset("旧名称");
        let _ = line.select_all();
        let preedit = Ime::Preedit("字🌱".into(), Some((3, 7)), Vec::new());
        assert_eq!(compose(&mut line, &preedit), LineUpdate::Preedit);
        assert_eq!(line.draft().selected_text(), "🌱");
        let cancel = Ime::Preedit(String::new(), None, Vec::new());
        assert_eq!(compose(&mut line, &cancel), LineUpdate::Moved);
        assert_eq!(line.draft().selected_text(), "旧名称");
        let _ = compose(&mut line, &preedit);
        let commit = Ime::Commit("新".into());
        assert_eq!(compose(&mut line, &commit), LineUpdate::Changed);
        assert_eq!(compose(&mut line, &cancel), LineUpdate::Handled);
        assert_eq!(line.text(), "新");
    }
}
