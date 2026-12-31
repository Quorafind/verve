//! 用 GPUI 绘制共享的 Boosts 面板。预览时保留页面左侧可见。

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, SharedString, Stateful, div, px, relative,
    rgb,
};

use super::{Action, BrowserWindow, Edit, Section, Typeface};
use crate::boosts::panel::{self, Block, Button, Cell, Entry, Look, SAMPLE};
use crate::ui::icons::{ChromeIcon, render_icon};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;

/// 代码、选择器和等宽字体预览共用的本机字体。
pub(super) const MONO: &str = if cfg!(windows) { "Consolas" } else { "Menlo" };

impl BrowserWindow {
    pub(in crate::app) fn render_boosts(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let edit = self.boost_panel.edit.as_ref()?;
        let focus = &self.boost_panel.focus;
        let ui = Painter { edit, theme };
        if let Section::Picker(pick) = edit.model.section() {
            let (hint, cancel) = panel::picker(pick);
            let picker = ui.picker(hint, cancel, cx);
            return Some(picker.track_focus(focus).into_any_element());
        }
        let profile = self.workspace.profile_name(edit.model.profile());
        let content = panel::Panel::new(&edit.model, profile);
        let sections = (!content.sections.is_empty()).then(|| {
            row()
                .gap(px(2.))
                .rounded(px(12.))
                .bg(rgb(theme.address))
                .p(px(3.))
                .children(content.sections.into_iter().map(|b| ui.button(b, cx)))
        });
        let body = div()
            .id("boosts-body")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.))
            .children(content.body.into_iter().map(|block| ui.block(block, cx)));
        let panel = div()
            .id("boosts-panel")
            .role(gpui::Role::Dialog)
            .aria_label(format!("Boosts for {}", content.site))
            .absolute()
            .right(px(18.))
            .top(px(46.))
            .w(px(406.))
            .max_w(relative(0.92))
            .h(px(492.))
            .max_h(relative(0.86))
            .flex()
            .flex_col()
            .gap(px(14.))
            .p(px(18.))
            .text_color(rgb(theme.text))
            .text_size(px(13.))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .rounded(px(16.))
            .shadow_lg()
            .overflow_hidden()
            .occlude()
            .child(ui.header(
                (content.title, content.site),
                (content.toggle, content.close),
                cx,
            ))
            .children(sections)
            .child(body)
            .child(ui.cells(content.footer, cx));
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size_full()
                .track_focus(focus)
                .child(modal_shield())
                .child(backdrop(cx))
                .child(panel)
                .into_any_element(),
        )
    }
}

struct Painter<'a> {
    edit: &'a Edit,
    theme: BrowserTheme,
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .flex_shrink_0()
}

fn backdrop(cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
    div()
        .id("boosts-scrim")
        .absolute()
        .size_full()
        .occlude()
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.boost_action(Action::Cancel, window, cx);
            cx.stop_propagation();
        }))
}

impl Painter<'_> {
    fn picker(&self, hint: &'static str, cancel: Button, cx: &mut Context<BrowserWindow>) -> Div {
        row()
            .absolute()
            .top(px(3.))
            .left(relative(0.26))
            .gap(px(12.))
            .text_xs()
            .text_color(rgb(self.theme.text))
            .bg(rgb(self.theme.toolbar))
            .pl(px(12.))
            .rounded(px(10.))
            .shadow_sm()
            .child(hint)
            .child(self.button(cancel, cx))
    }

    fn button(&self, button: Button, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
        let t = self.theme;
        let Button {
            action, look, on, ..
        } = button;
        let height = f32::from(button.height);
        let (paper, ink) = match look {
            Look::Quiet | Look::Crumb => (t.toolbar, t.text),
            Look::Primary => (t.accent, t.page),
            Look::Palette(colors) => colors.unwrap_or((t.address, t.text)),
            Look::Swatch(color) => (color, t.text),
            _ => (t.address, t.text),
        };
        let edge = match look {
            Look::Swatch(_) if !on => t.border,
            Look::Palette(_) if !on => paper,
            _ => t.accent,
        };
        let framed = match look {
            Look::Palette(_) | Look::Swatch(_) | Look::Accent => true,
            Look::Tab | Look::Toggle | Look::Crumb => false,
            _ => on,
        };
        let marked = on && !matches!(look, Look::Palette(_) | Look::Swatch(_));
        div()
            .id(SharedString::from(button.key))
            .role(gpui::Role::Button)
            .aria_label(button.name)
            .aria_selected(on)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .h(px(height))
            .px(px(10.))
            .rounded(px(9.))
            .text_xs()
            .whitespace_nowrap()
            .cursor_pointer()
            .bg(rgb(paper))
            .text_color(rgb(ink))
            .when(button.wide, |b| b.flex_1().px(px(6.)))
            .when(framed, |b| b.border_1().border_color(rgb(edge)))
            .when(marked, |b| {
                b.bg(rgb(t.tab_active)).text_color(rgb(t.accent))
            })
            .map(|b| match look {
                Look::Primary => b.px(px(16.)),
                Look::Accent => b.text_color(rgb(t.accent)),
                Look::Tab => b.px(px(4.)).when(on, |b| b.shadow_sm()),
                Look::Crumb => b.px(px(6.)).font_family(MONO).text_size(px(11.)),
                Look::Palette(colors) => b.px(px(0.)).border_2().when(colors.is_some(), |b| {
                    b.text_size(px(16.)).font_weight(FontWeight::SEMIBOLD)
                }),
                Look::Swatch(_) => b.w(px(height)).px(px(0.)).rounded_full().border_2(),
                Look::Font(Typeface::Serif) => b.font_family("Georgia"),
                Look::Font(Typeface::Mono) => b.font_family(MONO),
                _ => b,
            })
            .hover(move |s| match look {
                // 色板保留自己的颜色，只用边框反馈。
                Look::Palette(_) | Look::Swatch(_) => s.border_color(rgb(t.accent)),
                Look::Primary => s.opacity(0.88),
                _ => s.bg(rgb(t.tab_hover)).text_color(rgb(t.accent)),
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                // 列表行自身也可点击，行内按钮不再触发它。
                cx.stop_propagation();
                this.boost_action(action, window, cx);
            }))
            .children(button.icon.map(|icon| {
                let ink = if look == Look::Accent {
                    t.accent
                } else {
                    t.muted
                };
                render_icon(icon, 14., ink)
            }))
            .when(!button.title.is_empty(), |b| b.child(button.title))
            .when(look == Look::Toggle, |b| {
                let dot = if on { t.positive } else { t.muted };
                b.child(div().size(px(7.)).rounded_full().bg(rgb(dot)))
            })
    }

    fn caption(&self, text: impl Into<SharedString>) -> Div {
        div()
            .text_xs()
            .text_color(rgb(self.theme.muted))
            .child(text.into())
    }

    fn cells(&self, cells: Vec<Cell>, cx: &mut Context<BrowserWindow>) -> Div {
        row().children(cells.into_iter().map(|cell| {
            match cell {
                Cell::Button(button) => self.button(button, cx).into_any_element(),
                Cell::Caption(text) => self
                    .caption(text)
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .into_any_element(),
                Cell::Value(text) => div()
                    .w(px(54.))
                    .text_center()
                    .child(text)
                    .into_any_element(),
                Cell::Space => div().flex_1().into_any_element(),
                Cell::Arrow => {
                    render_icon(ChromeIcon::Chevron, 9., self.theme.muted).into_any_element()
                }
            }
        }))
    }

    fn header(
        &self,
        (title, site): (String, String),
        (toggle, close): (Option<Button>, Button),
        cx: &mut Context<BrowserWindow>,
    ) -> Div {
        let t = self.theme;
        let title = div()
            .flex_1()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate()
                    .child(title),
            )
            .child(self.caption(site).truncate());
        row()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(12.))
                    .bg(rgb(t.address))
                    .size(px(38.))
                    .child(render_icon(ChromeIcon::Palette, 20., t.accent)),
            )
            .child(title)
            .children(toggle.map(|toggle| self.button(toggle, cx)))
            .child(self.button(close, cx))
    }

    fn block(&self, block: Block, cx: &mut Context<BrowserWindow>) -> AnyElement {
        let t = self.theme;
        match block {
            Block::Caption(text) => self
                .caption(text)
                .flex_shrink_0()
                .truncate()
                .into_any_element(),
            Block::Note(text) => self.caption(text).flex_shrink_0().into_any_element(),
            Block::Row(cells) => self.cells(cells, cx).into_any_element(),
            Block::Wrap(cells) => self.cells(cells, cx).flex_wrap().into_any_element(),
            Block::Divider => div()
                .flex_shrink_0()
                .h(px(1.))
                .bg(rgb(t.border))
                .into_any_element(),
            Block::Sample {
                paper,
                ink,
                link,
                font,
            } => row()
                .h(px(50.))
                .px(px(12.))
                .rounded(px(10.))
                .bg(rgb(paper.unwrap_or(t.page)))
                .text_color(rgb(ink.unwrap_or(t.text)))
                .when(!font.is_empty(), |row| row.font_family(font))
                .child(SAMPLE.0)
                .child(
                    div()
                        .text_color(rgb(link.unwrap_or(t.accent)))
                        .child(SAMPLE.1),
                )
                .into_any_element(),
            Block::Editor { name, .. } => div()
                .id("boosts-editor")
                .aria_label(name)
                .w_full()
                .flex_shrink_0()
                .children(self.edit.code.clone())
                .into_any_element(),
            Block::Entry(entry) => self.entry(entry, cx).into_any_element(),
            Block::Alert(title) => div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(12.))
                .pt(px(14.))
                .child(render_icon(ChromeIcon::Lock, 22., t.accent))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(16.))
                        .child(title),
                )
                .into_any_element(),
            Block::Text(text) => div().flex_shrink_0().child(text).into_any_element(),
            Block::Site(site) => div()
                .flex_shrink_0()
                .text_color(rgb(t.accent))
                .child(site)
                .into_any_element(),
        }
    }

    fn entry(&self, entry: Entry, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
        let t = self.theme;
        div()
            .id(SharedString::from(entry.key))
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .gap(px(8.))
            .pl(px(10.))
            .pr(px(4.))
            .py(px(6.))
            .rounded(px(9.))
            .bg(rgb(t.address))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_xs()
                            .font_family(MONO)
                            .truncate()
                            .child(entry.title.clone()),
                    )
                    .child(self.caption(entry.detail).truncate()),
            )
            .child(self.button(entry.remove, cx).px(px(7.)).bg(rgb(t.address)))
            .when_some(entry.open, |row, open| {
                row.role(gpui::Role::Button)
                    .aria_label(format!("Edit {}", entry.title))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.tab_hover)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.boost_action(open, window, cx);
                    }))
            })
    }
}
