//! 用 Rune 绘制共享的 Boosts 面板。预览时保持页面左侧可见。

use rune::{
    Color, El, Family, ScrollSpec, TextEdit, TextStyle, Tx, col, edit_access_opt, el, row, text,
    text_input,
};
use verve_browser::boosts::panel::{self, Block, Button, Cell, Entry, Look, Panel, SAMPLE};
use verve_browser::boosts::{Action, Section, Typeface};
use verve_browser::shell::{icons::ChromeIcon, theme::BrowserTheme as Theme};

use super::super::{icons::icon, view::label};
use super::{Browser, EDITOR, Edit};

fn note(value: impl Into<String>, color: u32) -> El {
    text(value.into())
        .font(TextStyle::new(13., 450.).lh(19.))
        .w_full()
        .wrap()
        .color(Color::srgb(color))
}

fn button(t: Theme, button: Button) -> El {
    let Button {
        action, look, on, ..
    } = button;
    let height = f32::from(button.height);
    let (paper, ink) = match look {
        Look::Primary => (t.accent, t.page),
        Look::Palette(colors) => colors.unwrap_or((t.page, t.text)),
        Look::Swatch(color) => (color, t.text),
        _ if on => (t.tab_active, t.accent),
        Look::Accent => (t.address, t.accent),
        Look::Quiet | Look::Crumb => (t.toolbar, t.text),
        _ => (t.address, t.text),
    };
    let edge = match look {
        Look::Palette(_) | Look::Swatch(_) if !on => Some(t.border),
        Look::Accent => Some(t.accent),
        Look::Tab | Look::Toggle | Look::Crumb => None,
        _ => on.then_some(t.accent),
    };
    let hover = match look {
        Look::Primary | Look::Palette(_) | Look::Swatch(_) => paper,
        _ => t.tab_hover,
    };
    let mut control = row()
        .key(button.key)
        .role("button")
        .label(button.name)
        .no_window_drag()
        .center()
        .gap(6.)
        .h(height)
        .px(match look {
            Look::Primary => 14.,
            Look::Crumb => 6.,
            _ => 8.,
        })
        .radius(8.)
        .fill(Color::srgb(paper))
        .hover(Color::srgb(hover))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser, tx: &mut Tx| s.boost_action(action, tx));
    if let Some(edge) = edge {
        control = control.border(if on { 1.5 } else { 1. }, Color::srgb(edge));
    }
    if button.wide {
        control = control.grow(1.);
    }
    if let Look::Swatch(_) = look {
        return control.size(height, height).px(0.).radius(height / 2.);
    }
    if let Some(name) = button.icon {
        let ink = if look == Look::Accent {
            t.accent
        } else {
            t.muted
        };
        control = control.child(icon(name, 14., Color::srgb(ink)));
    }
    if !button.title.is_empty() {
        let style = match look {
            Look::Palette(Some(_)) => TextStyle::new(16., 600.),
            Look::Crumb => TextStyle::new(11., 600.).mono(),
            Look::Font(Typeface::Serif) => {
                TextStyle::new(12., 600.).family(Family::Named("Georgia"))
            }
            Look::Font(Typeface::Mono) => TextStyle::new(12., 600.).mono(),
            _ => TextStyle::new(12., 600.),
        };
        control = control.child(label(button.title, 12., 600., ink).font(style));
    }
    if look == Look::Toggle {
        let dot = if on { t.positive } else { t.muted };
        control = control.child(el().size(7., 7.).radius(3.5).fill(Color::srgb(dot)));
    }
    control
}

fn cells(t: Theme, cells: Vec<Cell>) -> El {
    let mut line = row().w_full().center_y().gap(6.);
    for cell in cells {
        line = line.child(match cell {
            Cell::Button(cell) => button(t, cell),
            Cell::Caption(text) => label(text, 12.5, 500., t.muted).min_w(0.).shrink().grow(1.),
            Cell::Value(text) => row().w(54.).center().child(label(text, 13., 500., t.text)),
            Cell::Space => el().grow(1.),
            Cell::Arrow => icon(ChromeIcon::Chevron, 9., Color::srgb(t.muted)),
        });
    }
    line
}

// 捕获该次编辑器的代次。面板关闭、换字段或导航后丢弃延迟到达的编辑事件。
fn field_at(s: &mut Browser, epoch: u64) -> Option<&mut TextEdit> {
    if s.boosts.field_epoch != epoch {
        return None;
    }
    s.current_edit()?;
    s.boosts.edit.as_mut()?.field.as_mut()
}

fn editor(edit: &Edit, t: Theme, epoch: u64, name: &'static str, single: bool) -> El {
    let Some(field) = &edit.field else {
        return el();
    };
    let input = text_input(field, TextStyle::new(13., 400.).mono().lh(19.))
        .key(EDITOR)
        .label(name)
        .color(Color::srgb(t.text))
        .w_full()
        .padding(10.)
        .radius(8.)
        .fill(Color::srgb(t.page))
        .border(1., Color::srgb(t.border))
        .on_edit_opt(edit_access_opt(move |s: &mut Browser| field_at(s, epoch)));
    if single {
        return input.single_line();
    }
    input.min_h(198.).on_submit(move |s: &mut Browser, _| {
        if let Some(field) = field_at(s, epoch) {
            field.insert("\n");
        }
    })
}

/// 点按标题区进入编辑，行尾按钮移除规则。
fn entry(t: Theme, entry: Entry) -> El {
    let mut words = col()
        .key(entry.key)
        .grow(1.)
        .min_w(0.)
        .shrink()
        .gap(2.)
        .child(
            label(entry.title.clone(), 12., 600., t.text)
                .font(TextStyle::new(12., 600.).mono())
                .min_w(0.)
                .shrink(),
        )
        .child(label(entry.detail, 11.5, 450., t.muted).min_w(0.).shrink());
    if let Some(action) = entry.open {
        words = words
            .role("button")
            .label(format!("Edit {}", entry.title))
            .preserve_focus_on_press(true)
            .on_press(move |s: &mut Browser, tx: &mut Tx| s.boost_action(action, tx));
    }
    row()
        .w_full()
        .center_y()
        .gap(6.)
        .px(10.)
        .py(6.)
        .radius(9.)
        .fill(Color::srgb(t.address))
        .child(words)
        .child(button(t, entry.remove).fill(Color::srgb(t.address)))
}

fn block(edit: &Edit, t: Theme, epoch: u64, block: Block) -> El {
    match block {
        Block::Caption(text) => label(text, 13., 500., t.muted),
        Block::Note(text) => note(text, t.muted),
        Block::Row(line) => cells(t, line),
        Block::Wrap(line) => cells(t, line).flex_wrap(),
        Block::Divider => el().w_full().h(1.).fill(Color::srgb(t.border)),
        Block::Sample {
            paper,
            ink,
            link,
            font,
        } => {
            let style = TextStyle::new(14., 500.).family(Family::intern(&font));
            row()
                .center_y()
                .gap(8.)
                .w_full()
                .padding(12.)
                .radius(8.)
                .fill(Color::srgb(paper.unwrap_or(t.page)))
                .child(
                    label(SAMPLE.0, 14., 500., ink.unwrap_or(t.text))
                        .font(style)
                        .shrink()
                        .min_w(0.),
                )
                .child(label(SAMPLE.1, 14., 500., link.unwrap_or(t.accent)).font(style))
        }
        Block::Editor { name, single } => editor(edit, t, epoch, name, single),
        Block::Entry(item) => entry(t, item),
        Block::Alert(title) => col()
            .w_full()
            .gap(12.)
            .child(icon(ChromeIcon::Lock, 22., Color::srgb(t.accent)))
            .child(label(title, 16., 600., t.text)),
        Block::Text(text) => note(text, t.text),
        Block::Site(site) => note(site, t.accent),
    }
}

fn section_tabs(t: Theme, sections: Vec<Button>) -> El {
    let tabs = sections.into_iter().map(Cell::Button).collect();
    cells(t, tabs)
        .gap(2.)
        .padding(3.)
        .radius(11.)
        .fill(Color::srgb(t.address))
}

pub(crate) fn overlay(s: &Browser, t: Theme, (w, h): (f32, f32)) -> Option<El> {
    let edit = s.current_edit()?;
    if let Section::Picker(pick) = edit.model.section() {
        let (hint, cancel) = panel::picker(pick);
        return Some(
            row()
                .absolute((w * 0.26).min((w - 284.).max(0.)), 3.)
                .center_y()
                .gap(12.)
                .hit()
                .no_window_drag()
                .px(10.)
                .radius(10.)
                .fill(Color::srgb(t.toolbar))
                .shadow(2., 6., Color::BLACK.alpha(0.12))
                .child(label(hint, 12., 500., t.text))
                .child(button(t, cancel)),
        );
    }
    let content = Panel::new(&edit.model, s.workspace.profile_name(edit.model.profile()));
    let epoch = s.boosts.field_epoch;
    let width = (w * 0.92).min(406.);
    let height = (h * 0.86).min(492.);
    let mut header = row().w_full().center_y().gap(6.).child(
        col()
            .grow(1.)
            .min_w(0.)
            .shrink()
            .gap(3.)
            .child(label(content.title, 15., 600., t.text))
            .child(label(content.site.clone(), 12., 450., t.muted)),
    );
    if let Some(toggle) = content.toggle {
        header = header.child(button(t, toggle));
    }
    let mut panel = col()
        .key("boosts-panel")
        .role("dialog")
        .label(format!("Boosts for {}", content.site))
        .absolute((w - width - 18.).max(0.), 46f32.min(h - height))
        .size(width, height)
        .padding(18.)
        .gap(14.)
        .radius(16.)
        .hit()
        .no_window_drag()
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(6., 24., Color::BLACK.alpha(0.18))
        .preserve_focus_on_press(true)
        .on_background_press(|_: &mut Browser| {})
        .child(header.child(button(t, content.close)));
    if !content.sections.is_empty() {
        panel = panel.child(section_tabs(t, content.sections));
    }
    let mut body = col().w_full().gap(10.);
    for item in content.body {
        body = body.child(block(edit, t, epoch, item));
    }
    panel = panel
        .child(
            col()
                // Rune 的异步粘贴核对焦点路径。切换编辑区时同时更换父路径并重置滚动。
                .key(format!("boosts-body-{epoch}"))
                .grow(1.)
                .min_h(0.)
                .w_full()
                .scroll(ScrollSpec::default())
                .child(body),
        )
        .child(cells(t, content.footer));
    Some(
        el().absolute(0., 0.)
            .w_full()
            .h_full()
            .child(scrim())
            .child(panel),
    )
}

fn scrim() -> El {
    el().key("boosts-scrim")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .hit()
        .no_window_drag()
        .on_background_press(|s: &mut Browser, tx: &mut Tx| s.boost_action(Action::Cancel, tx))
}
