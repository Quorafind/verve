//! Rune 命令栏。动作、筛选、编辑与字素边界都由 shell 模型决定。

use rune::{Color, El, Ime, KeyEvent, Phase, Tx, col, el, row};
use std::ops::Range;
use verve_browser::shell::{
    commands::{Action, CommandBar, CommandEvent, CommandTab, Mode, Name, TabDetails},
    icons::ChromeIcon,
    palette::{PaletteEvent, PaletteModel, PaletteUpdate, Row},
    theme::BrowserTheme as Theme,
};
use verve_page::CompositionEvent;

use super::{
    browser::{Browser, Tab},
    events::Clipboard,
    icons::icon,
    input,
    view::label,
};

const ROW: f32 = 48.;
const MAX_ROWS: usize = 8;

impl CommandTab for Tab {
    fn with_details(&self, visit: impl FnOnce(TabDetails<'_>)) {
        let session = &self.session;
        visit(TabDetails {
            pin: self.pin.as_deref(),
            title: session.title(),
            url: session.url(),
            frozen: session
                .can_toggle_background_freeze()
                .then(|| session.is_frozen()),
        });
    }
}

#[derive(Default)]
pub(super) struct Prompt {
    commands: CommandBar,
    model: PaletteModel,
    first: usize,
    peak: usize,
    capacity: usize,
    wheel: f32,
    // 结果更新和输入更新各自使旧点击与旧粘贴失效。
    results_epoch: u64,
    input_epoch: u64,
    composition: Option<Replacement>,
}

struct Replacement {
    range: Range<usize>,
    reversed: bool,
    text: String,
}

fn capacity(height: f32) -> usize {
    ((height - 160.) / ROW).clamp(1., MAX_ROWS as f32) as usize
}

impl Prompt {
    fn open(&mut self, mode: Mode, initial: &str) {
        self.commands.open(mode);
        self.model.open(mode.hint(), initial);
        self.peak = 0;
        self.first = 0;
        self.wheel = 0.;
        self.composition = None;
        self.input_epoch = self.input_epoch.wrapping_add(1);
        self.results_epoch = self.results_epoch.wrapping_add(1);
    }
    fn rows(&mut self, rows: Vec<Row>) {
        self.peak = self.peak.max(rows.len());
        self.first = 0;
        self.wheel = 0.;
        self.model.set_rows(rows);
        self.results_epoch = self.results_epoch.wrapping_add(1);
    }
    fn reveal(&mut self, index: usize) {
        self.first = self
            .first
            .clamp((index + 1).saturating_sub(self.capacity.max(1)), index);
        self.wheel = 0.;
    }
    fn scroll(&mut self, dy: f32) {
        self.wheel -= dy;
        let steps = (self.wheel / ROW).trunc() as isize;
        self.wheel %= ROW;
        self.first = self
            .first
            .saturating_add_signed(steps)
            .min(self.model.rows().len().saturating_sub(self.capacity.max(1)));
    }

    fn compose(&mut self, event: CompositionEvent) -> PaletteUpdate {
        match event {
            CompositionEvent::Update { text, selection } => {
                // 首次拼写前只保存将被覆盖的选区，取消时还原，避免误删选中的名称。
                if self.composition.is_none() {
                    let draft = self.model.draft();
                    self.composition = Some(Replacement {
                        range: draft.range_to_utf16(draft.selection()),
                        reversed: draft.is_reversed(),
                        text: draft.selected_text().to_owned(),
                    });
                }
                self.model.mark_utf16(None, &text, selection)
            }
            CompositionEvent::Commit(text) => {
                let result = self.model.replace_utf16(None, &text);
                if self.model.draft().marked().is_none() {
                    self.composition = None;
                }
                result
            }
            CompositionEvent::Cancel => {
                if let Some(old) = self.composition.take() {
                    let _ = self.model.replace_utf16(None, &old.text);
                    self.model.select_utf16(old.range, old.reversed);
                    // 预编辑尚未触发查询，恢复后沿用原来的结果和滚动位置。
                    PaletteUpdate::SelectionChanged
                } else {
                    PaletteUpdate::Handled
                }
            }
        }
    }
}

impl Browser {
    pub(super) fn prompt_open(&self) -> bool {
        self.prompt.commands.mode().is_some()
    }
    pub(super) fn history_open(&self) -> Option<bool> {
        match self.prompt.commands.mode() {
            Some(Mode::History(snapshots)) => Some(snapshots),
            _ => None,
        }
    }
    pub(super) fn history_results(&mut self, rows: Vec<Row>) {
        if self.history_open().is_some() {
            self.prompt.rows(rows);
        }
    }
    pub(super) fn prompt(&mut self, mode: Mode) {
        self.dismiss_popups();
        let initial = match mode {
            Mode::Name(Name::Pinned(id)) => self.pin_name(id),
            _ => mode.initial(&self.workspace).to_owned(),
        };
        self.prompt.open(mode, &initial);
        self.focus_page();
        self.refresh_prompt(mode, &initial);
    }
    pub(super) fn close_prompt(&mut self) {
        if !self.prompt_open() {
            return;
        }
        self.prompt = Prompt {
            input_epoch: self.prompt.input_epoch.wrapping_add(1),
            results_epoch: self.prompt.results_epoch.wrapping_add(1),
            ..Prompt::default()
        };
        self.focus_page();
    }
    fn refresh_prompt(&mut self, mode: Mode, query: &str) {
        if let Mode::History(snapshots) = mode {
            self.prompt.rows(Vec::new());
            self.search_history(query, snapshots);
        } else {
            let (rows, actions) = self.model().results(mode, query);
            self.prompt.commands.set_choices(actions);
            self.prompt.rows(rows);
        }
    }
    fn prompt_event(&mut self, event: PaletteEvent) {
        match self.prompt.commands.on_event(&event) {
            Some(CommandEvent::Cancel) => self.close_prompt(),
            Some(CommandEvent::Refresh(mode, query)) => self.refresh_prompt(mode, query),
            Some(CommandEvent::Visit(index)) => self.choose_visit(index),
            Some(CommandEvent::Execute(action, query)) => {
                if !matches!(action, Action::Mode(_)) {
                    self.close_prompt();
                }
                self.execute(action, query);
            }
            None => {}
        }
    }
    fn prompt_update(&mut self, update: PaletteUpdate) {
        self.prompt.input_epoch = self.prompt.input_epoch.wrapping_add(1);
        match update {
            PaletteUpdate::Event(event) => self.prompt_event(event),
            PaletteUpdate::Reveal(index) => self.prompt.reveal(index),
            _ => {}
        }
    }
    fn prompt_target(&self) -> Option<(u64, u64, u64, u64, u64)> {
        if !self.window_active || !self.prompt_open() || self.prompt.composition.is_some() {
            return None;
        }
        let session = &self.tabs.get(self.active)?.session;
        Some((
            session.id(),
            session.generation(),
            self.workspace.current().profile,
            self.focus_epoch,
            self.prompt.input_epoch,
        ))
    }
    pub(super) fn prompt_key(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        if !self.prompt_open() {
            return false;
        }
        let shell = input::shell_key(e, tx);
        let key = shell.as_input();
        if self.prompt.composition.is_some() {
            if key.key == "escape" {
                let update = self.prompt.compose(CompositionEvent::Cancel);
                self.prompt_update(update);
            }
            return true;
        }
        if key.accel() && !key.alt && key.key == "v" {
            if let Some(target) = self.prompt_target() {
                tx.read_clipboard(move |s: &mut Browser, content, _| {
                    if s.prompt_target() == Some(target) && !content.text().is_empty() {
                        let update = s.prompt.model.replace_utf16(None, content.text());
                        s.prompt_update(update);
                    }
                });
            }
            return true;
        }
        let mut update =
            self.prompt
                .model
                .on_key(key, self.prompt.capacity.max(1), &mut Clipboard(tx));
        if update == PaletteUpdate::Propagate
            && let Some(text) = key.text
        {
            update = self.prompt.model.replace_utf16(None, text);
        }
        self.prompt_update(update);
        true
    }
    pub(super) fn prompt_ime(&mut self, e: &Ime, _tx: &mut Tx) -> bool {
        if !self.prompt_open() {
            return false;
        }
        if let Ime::Select(range) = e {
            let _ = self.prompt.compose(CompositionEvent::Cancel);
            let range = self.prompt.model.draft().range_to_utf16(range.clone());
            self.prompt.model.select_utf16(range, false);
            self.prompt_update(PaletteUpdate::SelectionChanged);
        } else if let Some(event) = input::ime(e) {
            let update = self.prompt.compose(event);
            self.prompt_update(update);
        }
        true
    }
}

fn keycap(value: &str, t: Theme) -> El {
    row()
        .h(19.)
        .px(5.)
        .center_y()
        .radius(5.)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .child(label(value, 11., 400., t.muted))
}

fn preview(text: &str) -> &str {
    &text[..text.floor_char_boundary(512)]
}

fn drag_editor(s: &mut Browser, d: &mut rune::Drag, tx: &mut Tx) {
    if d.phase == Phase::Up || s.prompt.composition.is_some() {
        return;
    }
    let [x, y] = d.window_point();
    let extend = d.phase == Phase::Move || d.press_mods().shift;
    let clicks = if d.phase == Phase::Down {
        d.clicks as usize
    } else {
        1
    };
    let Some(target) = s.prompt_target() else {
        return;
    };
    // 用 Rune 实际排版后的 UTF-8 命中位置，避免用平均字宽估算中文或 emoji。
    tx.text_at_in(
        "palette-input",
        x,
        y,
        true,
        move |s: &mut Browser, hit, tx| {
            if s.prompt_target() != Some(target) {
                return;
            }
            let Some(hit) = hit else {
                return;
            };
            let Some(start) = hit
                .key()
                .and_then(|key| key.strip_prefix("palette-run-"))
                .and_then(|n| n.parse::<usize>().ok())
            else {
                return;
            };
            s.prompt
                .model
                .select_at(start + hit.offset(), extend, clicks);
            s.prompt_update(PaletteUpdate::SelectionChanged);
            tx.instant();
        },
    );
}

fn editor(p: &Prompt, t: Theme) -> El {
    let draft = p.model.draft();
    let value = draft.text();
    let selected = draft.selection();
    let caret = draft.caret();
    let marked = draft.marked().unwrap_or(caret..caret);
    let mut field = row()
        .key("palette-input")
        .role("textbox")
        .label(p.model.placeholder().to_owned())
        .a11y_value(preview(value).to_owned())
        .focusable(true)
        .autofocus()
        .grow(1.)
        .min_w(0.)
        .h(38.)
        .center_y()
        .clip_x()
        .on_drag(drag_editor);
    // 分段绘制选区和拼写；两侧分别保留最靠近插入点的文字。
    let start = value.ceil_char_boundary(caret.saturating_sub(512));
    let end = value.floor_char_boundary(caret.saturating_add(512));
    let mut edges = [
        start,
        selected.start,
        selected.end,
        marked.start,
        marked.end,
        caret,
        end,
    ];
    edges.sort_unstable();
    let mut previous = start;
    for at in edges.into_iter().chain([end + 1]) {
        if at <= previous {
            continue;
        }
        if previous == caret {
            let mut cursor = el().size(1.5, 20.).ime_cursor();
            if selected.is_empty() {
                cursor = cursor.fill(Color::srgb(t.accent));
            }
            field = field.child(cursor);
        }
        if previous == end {
            break;
        }
        let at = at.min(end);
        let mut run = label(
            &value[previous..at],
            16.,
            400.,
            if marked.contains(&previous) {
                t.accent
            } else {
                t.text
            },
        )
        .key(format!("palette-run-{previous}"));
        if at <= caret {
            run = run.truncate_head();
        }
        if selected.contains(&previous) {
            run = run.fill(Color::srgb(t.accent).alpha(0.25));
        }
        field = field.child(run);
        previous = at;
    }
    if value.is_empty() {
        field = field.child(label(p.model.placeholder(), 16., 400., t.muted));
    }
    field
}

fn option(p: &Prompt, index: usize, t: Theme) -> El {
    let item = &p.model.rows()[index];
    let selected = p.model.selected() == Some(index);
    let epoch = p.results_epoch;
    let ink = if selected { t.accent } else { t.muted };
    let mut line = row()
        .key(format!("palette-row-{index}"))
        .w_full()
        .h(ROW - 2.)
        .radius(10.)
        .px(12.)
        .center_y()
        .gap(12.)
        .role("option")
        .label(preview(&item.title).to_owned())
        .a11y_selected(selected)
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser| {
            if s.prompt.results_epoch == epoch
                && s.prompt.composition.is_none()
                && let Some(event) = s.prompt.model.activate(index)
            {
                s.prompt_event(event);
            }
        });
    line = if selected {
        line.fill(Color::srgb(t.accent).alpha(0.13))
    } else {
        line.hover(Color::srgb(t.tab_hover))
    };
    let mut copy = col()
        .grow(1.)
        .min_w(0.)
        .child(label(preview(&item.title), 13., 500., t.text));
    if !item.detail.is_empty() {
        copy = copy.child(label(preview(&item.detail), 11., 400., t.muted));
    }
    line = line
        .child(icon(item.icon, 17., Color::srgb(ink)))
        .child(copy);
    if !item.hint.is_empty() {
        line = line.child(label(preview(&item.hint), 11., 400., ink).max_w(156.));
    }
    col().w_full().h(ROW).py(1.).child(line)
}

fn footer(p: &Prompt, t: Theme) -> El {
    let mut bar = row()
        .w_full()
        .h(38.)
        .px(16.)
        .gap(7.)
        .center_y()
        .fill(Color::srgb(t.chrome))
        .corners([0., 0., 16., 16.]);
    let spacer = el().grow(1.);
    let caption = if let Some(index) = p.model.selected() {
        bar = bar
            .child(label(
                format!("{} / {}", index + 1, p.model.rows().len()),
                11.,
                400.,
                t.muted,
            ))
            .child(spacer)
            .child(keycap("↑", t))
            .child(keycap("↓", t))
            .child(label("Navigate", 11., 400., t.muted));
        "Select"
    } else {
        bar = bar.child(spacer);
        "Submit"
    };
    bar.child(keycap("Enter", t))
        .child(label(caption, 11., 400., t.muted))
}

pub(super) fn overlay(s: &Browser, t: Theme, size: (f32, f32)) -> Option<El> {
    let p = &s.prompt;
    p.commands.mode()?;
    let limit = capacity(size.1);
    let count = p.model.rows().len();
    let width = (size.0 * 0.92).min(636.);
    let height = 99.
        + if p.peak > 0 {
            17. + ROW * p.peak.min(limit) as f32
        } else {
            0.
        };
    let divider = || el().w_full().h(1.).fill(Color::srgb(t.border));
    let header = row()
        .w_full()
        .h(58.)
        .px(18.)
        .center_y()
        .gap(12.)
        .child(icon(ChromeIcon::Search, 19., Color::srgb(t.accent)))
        .child(editor(p, t))
        .child(
            keycap("Esc", t)
                .key("palette-cancel")
                .role("button")
                .label("Close")
                .hover(Color::srgb(t.tab_hover))
                .on_press(Browser::close_prompt),
        );
    let mut panel = col()
        .key("command-palette")
        .role("dialog")
        .label(p.model.placeholder().to_owned())
        .absolute((size.0 - width) * 0.5, ((size.1 - height) * 0.5).max(0.))
        .w(width)
        .modal(true, Browser::close_prompt)
        .modal_secondary_repost(false)
        .fill(Color::srgb(t.toolbar))
        .radius(17.)
        .border(1., Color::srgb(t.border))
        .shadow(10., 32., Color::BLACK.alpha(0.25))
        .on_wheel(|s: &mut Browser, e, tx| {
            if !e.cancelled {
                s.prompt.scroll(e.dy);
                tx.instant();
            }
            true
        })
        .child(header);
    if count > 0 {
        let first = p.first.min(count.saturating_sub(limit));
        panel = panel.child(divider()).child(
            col()
                .key("palette-list")
                .role("listbox")
                .label("Results")
                .w_full()
                .padding(8.)
                .children((first..(first + limit).min(count)).map(|i| option(p, i, t))),
        );
    }
    Some(
        el().key("palette-overlay")
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .on_layout(|s: &mut Browser, [_, _, _, h]| {
                s.prompt.capacity = capacity(h);
                if let Some(index) = s.prompt.model.selected() {
                    s.prompt.reveal(index);
                }
            })
            .fill(Color::srgb(0x0a0b20).alpha(0.282))
            .child(panel.child(divider()).child(footer(p, t))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::shell::keys::KeyInput;

    #[test]
    fn ime_cancel_restores_selected_name_and_commit_replaces_once() {
        let mut p = Prompt::default();
        p.open(Mode::Name(Name::Space), "旧名称");
        let preedit = || CompositionEvent::Update {
            text: "字🌱".into(),
            selection: Some(1..3),
        };
        assert_eq!(p.compose(preedit()), PaletteUpdate::Preedit);
        assert_eq!(p.model.draft().selected_text(), "🌱");
        assert_eq!(
            p.compose(CompositionEvent::Cancel),
            PaletteUpdate::SelectionChanged
        );
        assert_eq!(p.model.draft().selected_text(), "旧名称");
        let _ = p.compose(preedit());
        assert_eq!(
            p.compose(CompositionEvent::Commit("新".into())),
            PaletteUpdate::Event(PaletteEvent::Changed("新".into()))
        );
        let _ = p.compose(CompositionEvent::Cancel);
        assert_eq!(p.model.draft().text(), "新");
    }

    #[test]
    fn page_keys_reveal_the_same_visit_as_mouse_activation() {
        struct Empty;
        impl verve_browser::shell::keys::TextClipboard for Empty {
            fn read_text(&mut self) -> Option<String> {
                None
            }
            fn write_text(&mut self, _: String) {}
        }
        let mut p = Prompt::default();
        p.open(Mode::History(true), "");
        p.capacity = capacity(304.);
        p.rows(
            (0..9)
                .map(|i| Row::new(ChromeIcon::Search, i.to_string(), "", ""))
                .collect(),
        );
        let PaletteUpdate::Reveal(index) = p.model.on_key(
            KeyInput {
                key: "pagedown",
                ..Default::default()
            },
            p.capacity,
            &mut Empty,
        ) else {
            panic!()
        };
        p.reveal(index);
        assert_eq!((index, p.first), (3, 1));
        let enter = p.model.submit();
        assert_eq!(p.commands.on_event(&enter), Some(CommandEvent::Visit(3)));
        assert_eq!(p.model.activate(3), Some(enter));
        p.scroll(-24.);
        p.scroll(-24.);
        assert_eq!(p.first, 2);
        p.scroll(-500.);
        assert_eq!(p.first, 6);
        p.scroll(1000.);
        assert_eq!(p.first, 0);
        let epoch = p.results_epoch;
        p.rows(Vec::new());
        assert_ne!(epoch, p.results_epoch);
        assert_eq!(p.peak, 9);
        assert_eq!(p.model.activate(3), None);
    }

    #[test]
    fn changing_modes_invalidates_old_input_and_choice() {
        let mut p = Prompt::default();
        p.open(Mode::Spaces, "");
        let epoch = p.input_epoch;
        p.commands.set_choices(vec![Action::Space(4)]);
        p.rows(vec![Row::new(ChromeIcon::Search, "A", "", "")]);
        assert_eq!(
            p.commands.on_event(&p.model.submit()),
            Some(CommandEvent::Execute(Action::Space(4), ""))
        );
        p.open(Mode::Profiles, "");
        assert_ne!(epoch, p.input_epoch);
        assert!(p.commands.on_event(&p.model.submit()).is_none());
        assert_eq!(p.peak, 0);
    }
}
