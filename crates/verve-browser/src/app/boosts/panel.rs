//! 站点编辑器与单独的脚本信任确认。预览时保留页面左侧可见。

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, FontWeight, Stateful, div, px, relative, rgb,
    rgba,
};

use super::{Action, BrowserWindow, Edit, Field, Palette, Section, Typeface};
use crate::ui::icons::{ChromeIcon, render_icon};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;

impl BrowserWindow {
    pub(in crate::app) fn render_boosts(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let edit = self.boost_panel.edit.as_ref()?;
        let focus = &self.boost_panel.focus;
        let ui = Panel {
            edit,
            theme,
            profile: self.workspace.profile_name(edit.model.profile()),
        };
        if edit.model.section() == Section::Picker {
            return Some(ui.picker(cx).track_focus(focus).into_any_element());
        }
        let mut panel = div()
            .id("boost-panel")
            .role(gpui::Role::Dialog)
            .aria_label(format!("Boosts for {}", edit.model.site()))
            .absolute()
            .right(px(18.))
            .top(px(46.))
            .w(px(406.))
            .max_w(relative(0.92))
            .h(px(456.))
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
            .child(ui.header(cx));
        let mut body = div()
            .id("boost-body")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(12.));
        if edit.model.section() == Section::Confirm {
            body = body.child(ui.confirm());
        } else {
            panel = panel.child(ui.sections(cx));
            body = body.child(match edit.model.section() {
                Section::Design => ui.design(cx),
                Section::Custom(field) => ui.custom(field, cx),
                _ => ui.code(cx),
            });
        }
        panel = panel.child(body).child(ui.footer(cx));
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size_full()
                .track_focus(focus)
                .child(modal_shield())
                .child(ui.backdrop(cx))
                .child(panel)
                .into_any_element(),
        )
    }
}

struct Panel<'a> {
    edit: &'a Edit,
    theme: BrowserTheme,
    profile: &'a str,
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .flex_shrink_0()
}

impl Panel<'_> {
    fn backdrop(&self, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
        div()
            .id("boost-scrim")
            .absolute()
            .size_full()
            .occlude()
            .bg(rgba(0x10152a14))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.boost_action(Action::Cancel, window, cx);
                cx.stop_propagation();
            }))
    }

    fn picker(&self, cx: &mut Context<BrowserWindow>) -> Div {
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
            .child("Click an element to hide it")
            .child(self.button(
                "boost-picker-cancel",
                "Cancel  Esc",
                Action::Section(Section::Design),
                cx,
            ))
    }

    fn button(
        &self,
        id: impl Into<ElementId>,
        text: &'static str,
        action: Action,
        cx: &mut Context<BrowserWindow>,
    ) -> Stateful<Div> {
        let t = self.theme;
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(match action {
                Action::RunScript => format!("Run script on page load, {text}"),
                Action::Toggle => format!("Enable Boost, {text}"),
                Action::Palette(palette) => format!("{palette:?} palette"),
                Action::Cancel if text.is_empty() => "Close Boosts".to_owned(),
                _ => text.to_owned(),
            })
            .flex()
            .items_center()
            .justify_center()
            .h(px(30.))
            .px(px(10.))
            .rounded(px(9.))
            .text_xs()
            .whitespace_nowrap()
            .cursor_pointer()
            .bg(rgb(t.address))
            .text_color(rgb(t.text))
            .hover(move |s| match action {
                Action::Palette(_) => s.border_color(rgb(t.accent)),
                Action::Save => s.opacity(0.88),
                _ => s.bg(rgb(t.tab_hover)).text_color(rgb(t.accent)),
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.boost_action(action, window, cx);
            }))
            .child(text)
    }

    fn label(&self, text: impl Into<String>) -> Div {
        div()
            .text_xs()
            .text_color(rgb(self.theme.muted))
            .child(text.into())
    }

    fn header(&self, cx: &mut Context<BrowserWindow>) -> Div {
        let t = self.theme;
        let enabled = self.edit.model.draft().enabled;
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
                    .child(format!("Boosts · {}", self.profile)),
            )
            .child(self.label(self.edit.model.site()).truncate());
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
            .when(self.edit.model.section() != Section::Confirm, |row| {
                row.child(
                    self.button(
                        "boost-toggle",
                        if enabled { "On" } else { "Off" },
                        Action::Toggle,
                        cx,
                    )
                    .gap(px(6.))
                    .child(
                        div().size(px(7.)).rounded_full().bg(rgb(if enabled {
                            t.positive
                        } else {
                            t.muted
                        })),
                    ),
                )
            })
            .child(
                self.button("boost-close", "", Action::Cancel, cx)
                    .bg(rgb(t.toolbar))
                    .child(render_icon(ChromeIcon::TabClose, 15., t.muted)),
            )
    }

    fn sections(&self, cx: &mut Context<BrowserWindow>) -> Div {
        let t = self.theme;
        let items = [
            ("Design", Section::Design),
            ("Custom", Section::Custom(Field::Background)),
            ("CSS", Section::Css),
            ("JavaScript", Section::Javascript),
        ];
        row()
            .gap(px(2.))
            .rounded(px(12.))
            .bg(rgb(t.address))
            .p(px(3.))
            .children(items.into_iter().enumerate().map(|(i, (text, section))| {
                let active = self.edit.model.section() == section
                    || matches!(
                        (self.edit.model.section(), section),
                        (Section::Custom(_), Section::Custom(_))
                    );
                self.button(("boost-section", i), text, Action::Section(section), cx)
                    .flex_1()
                    .px(px(4.))
                    .aria_selected(active)
                    .when(active, |b| {
                        b.bg(rgb(t.tab_active))
                            .text_color(rgb(t.accent))
                            .shadow_sm()
                    })
            }))
    }

    fn custom(&self, field: Field, cx: &mut Context<BrowserWindow>) -> AnyElement {
        let theme = self.theme;
        let rule = self.edit.model.draft();
        let input = self.edit.code.as_ref().expect("custom value");
        let buttons = Field::ALL
            .into_iter()
            .enumerate()
            .map(|(i, option)| {
                self.button(
                    ("boost-field", i),
                    option.label(),
                    Action::Section(Section::Custom(option)),
                    cx,
                )
                .px(px(9.))
                .flex_grow_1()
                .when(option == field, |b| {
                    b.border_1()
                        .border_color(rgb(theme.accent))
                        .bg(rgb(theme.tab_active))
                })
            })
            .collect::<Vec<_>>();
        let [paper, ink, link] = rule.colors();
        let preview = row()
            .h(px(50.))
            .px(px(12.))
            .rounded(px(10.))
            .bg(rgb(paper.unwrap_or(theme.page)))
            .text_color(rgb(ink.unwrap_or(theme.text)))
            .when(!rule.custom_font.is_empty(), |row| {
                row.font_family(rule.custom_font.clone())
            })
            .child("The quick brown fox")
            .child(
                div()
                    .text_color(rgb(link.unwrap_or(theme.accent)))
                    .child("Learn more"),
            );
        let hint = if field == Field::Font {
            "Type the name of an installed font, such as Georgia."
        } else {
            "Enter a hex color such as #243658 or #369."
        };
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(12.))
            .child(preview)
            .child(row().children(buttons))
            .child(self.label(hint))
            .child(input.clone())
            .child(
                row()
                    .child(self.button("boost-value-reset", "Clear", Action::ClearField, cx))
                    .child(div().flex_1())
                    .child(self.button(
                        "boost-apply",
                        "Apply & preview",
                        Action::Section(Section::Design),
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn swatches(&self, cx: &mut Context<BrowserWindow>) -> Div {
        let t = self.theme;
        let rule = self.edit.model.draft();
        let palettes = Palette::ALL.into_iter().enumerate().map(|(i, palette)| {
            let (paper, ink, _) = palette.colors().unwrap_or((t.address, t.text, t.accent));
            self.button(
                ("boost-palette", i),
                if i == 0 { "Site" } else { "Aa" },
                Action::Palette(palette),
                cx,
            )
            .h(px(42.))
            .flex_1()
            .px(px(0.))
            .bg(rgb(paper))
            .text_color(rgb(ink))
            .border_2()
            .border_color(rgb(
                if rule.palette == palette && rule.custom_colors == [None; 3] {
                    t.accent
                } else {
                    paper
                },
            ))
            .when(i != 0, |b| {
                b.text_size(px(16.)).font_weight(FontWeight::SEMIBOLD)
            })
        });
        row().children(palettes)
    }

    fn fonts(&self, cx: &mut Context<BrowserWindow>) -> Div {
        let t = self.theme;
        let rule = self.edit.model.draft();
        let fonts = Typeface::ALL.into_iter().enumerate().map(|(i, font)| {
            let label = match font {
                Typeface::Site => "Site",
                Typeface::Sans => "Sans",
                Typeface::Serif => "Serif",
                Typeface::Mono => "Mono",
            };
            self.button(("boost-font", i), label, Action::Font(font), cx)
                .flex_1()
                .when(font == Typeface::Serif, |b| b.font_family("Georgia"))
                .when(font == Typeface::Mono, |b| b.font_family("Consolas"))
                .when(rule.font == font && rule.custom_font.is_empty(), |b| {
                    b.bg(rgb(t.tab_active))
                        .border_1()
                        .border_color(rgb(t.accent))
                })
        });
        row().children(fonts)
    }

    fn design(&self, cx: &mut Context<BrowserWindow>) -> AnyElement {
        let t = self.theme;
        let rule = self.edit.model.draft();
        let size = rule
            .size
            .map_or_else(|| "Site".to_owned(), |px| format!("{px} px"));
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(10.))
            .child(self.label(if rule.custom_colors == [None; 3] {
                "Palette"
            } else {
                "Palette · Custom colors"
            }))
            .child(self.swatches(cx))
            .child(
                self.label(if rule.custom_font.is_empty() {
                    "Typeface".to_owned()
                } else {
                    format!("Typeface · {}", rule.custom_font)
                })
                .truncate(),
            )
            .child(self.fonts(cx))
            .child(
                row()
                    .child(self.label("Text size").flex_1())
                    .child(self.button("boost-smaller", "−", Action::Size(-1), cx))
                    .child(div().w(px(54.)).text_center().child(size))
                    .child(self.button("boost-larger", "+", Action::Size(1), cx))
                    .child(self.button("boost-site-size", "Default", Action::Size(0), cx)),
            )
            .child(
                row()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(rgb(t.border))
                    .child(self.label(format!("{} hidden", rule.hidden.len())).flex_1())
                    .when(!rule.hidden.is_empty(), |row| {
                        row.child(self.button("boost-undo", "Undo hide", Action::Undo, cx))
                    })
                    .when(rule.enabled, |row| {
                        row.child(self.button(
                            "boost-erase",
                            "Eraser",
                            Action::Section(Section::Picker),
                            cx,
                        ))
                    }),
            )
            .into_any_element()
    }

    fn code(&self, cx: &mut Context<BrowserWindow>) -> AnyElement {
        let mut section = div().flex().flex_col().flex_shrink_0().gap(px(10.));
        let input = self.edit.code.as_ref().expect("code section");
        if self.edit.model.section() == Section::Css {
            section = section.child(
                row()
                    .child(
                        self.label("Use !important to override site rules.")
                            .flex_1(),
                    )
                    .child(self.button("boost-preview", "Preview", Action::Preview, cx)),
            );
        } else {
            let active = self.edit.model.draft().run_script;
            section = section.child(
                row().child(self.label("Run on page load").flex_1()).child(
                    self.button(
                        "boost-script",
                        if active { "On" } else { "Off" },
                        Action::RunScript,
                        cx,
                    )
                    .when(active, |b| b.text_color(rgb(self.theme.accent))),
                ),
            );
        }
        section.child(input.clone()).into_any_element()
    }

    fn confirm(&self) -> Div {
        // 源经过 URL 规范化，使用独立行展示末尾域名和非默认端口。
        let site = self
            .edit
            .model
            .site()
            .as_bytes()
            .chunks(32)
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join("\n");
        div().flex().flex_col().flex_shrink_0().gap(px(12.)).pt(px(14.))
            .child(render_icon(ChromeIcon::Lock, 22., self.theme.accent))
            .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(16.)).child("Trust this script?"))
            .child(format!("It will run now and on future visits in the {} profile.", self.profile))
            .child(div().text_color(rgb(self.theme.accent)).child(site))
            .child("It can read and change page data and make requests as you. Only run code you understand.")
    }

    fn footer(&self, cx: &mut Context<BrowserWindow>) -> Div {
        let t = self.theme;
        if self.edit.model.section() == Section::Confirm {
            // 把确认动作放到保存按钮的另一端，避免连续点击误授信。
            return row()
                .child(
                    self.button("boost-trust", "Trust & run", Action::Trust, cx)
                        .text_color(rgb(t.accent))
                        .border_1()
                        .border_color(rgb(t.accent)),
                )
                .child(div().flex_1())
                .child(self.button(
                    "boost-review",
                    "Review script",
                    Action::Section(Section::Javascript),
                    cx,
                ));
        }
        row()
            .child(self.button("boost-reset", "Reset", Action::Reset, cx))
            .child(div().flex_1())
            .child(
                self.button("boost-cancel", "Cancel", Action::Cancel, cx)
                    .bg(rgb(t.toolbar)),
            )
            .child(
                self.button("boost-save", "Save Boost", Action::Save, cx)
                    .px(px(16.))
                    .h(px(34.))
                    .bg(rgb(t.accent))
                    .text_color(rgb(t.page)),
            )
    }
}
