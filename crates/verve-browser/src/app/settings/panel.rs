//! 原生设置与实验页。布局以标签实际可用宽度为准，分屏与窄窗口共用紧凑导航。

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, Role, Stateful, Toggled, div, px, rgb, rgba,
};

use super::model::{Control, ControlKind, Row};
use super::{Action, BrowserWindow, Change, Page, Section};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::theme::BrowserTheme;

fn line() -> Div {
    div().flex().items_center().gap(px(8.)).flex_shrink_0()
}

struct SettingsView<'a> {
    id: u64,
    page: &'a Page,
    theme: BrowserTheme,
    width: f32,
}

impl BrowserWindow {
    pub(in crate::app) fn render_settings(
        &self,
        index: usize,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = &self.tabs[index];
        let page = tab.settings.as_ref().expect("settings page");
        let view = SettingsView {
            id: tab.id,
            page,
            theme,
            width,
        };
        let wide = width >= 820.;
        let pad = if wide {
            32.
        } else if width >= 450. {
            18.
        } else {
            8.
        };
        let busy = self.settings.busy();
        let profile = self.workspace.profile_name(self.active_profile());
        let title = view.heading(index, wide, profile);
        let list = view.list(self.settings_rows(index, page.section), busy, cx);
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(title)
            .child(list)
            .child(view.footer(busy));
        div()
            .id(("settings-page", tab.id))
            .debug_selector(|| "settings-page".into())
            .role(Role::Main)
            .aria_label(page.section.name())
            .track_focus(&page.focus)
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .overflow_hidden()
            .flex()
            .justify_center()
            .bg(rgb(theme.page))
            .text_color(rgb(theme.text))
            .child(
                div()
                    .w_full()
                    .max_w(px(1060.))
                    .h_full()
                    .flex()
                    .px(px(pad))
                    .pt(px(if wide { 26. } else { pad.min(12.) }))
                    .when(wide, |d| d.gap(px(30.)))
                    .when(!wide, |d| d.flex_col())
                    .child(view.navigation(wide, cx))
                    .child(body),
            )
            .into_any_element()
    }
}

impl SettingsView<'_> {
    fn heading(&self, index: usize, wide: bool, profile: &str) -> Div {
        let width = self.width;
        let theme = self.theme;
        let (icon, scope) = match self.page.section {
            Section::Settings | Section::Flags => (Icon::Spaces, "Workspace"),
            _ => (Icon::Profile, profile),
        };
        line()
            .debug_selector(move || format!("settings-heading-{index}"))
            .py(px(if wide { 18. } else { 10. }))
            .px(px(4.))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(if wide { 25. } else { 18. }))
                    .child(self.page.section.name()),
            )
            .when(width >= 280., |header| {
                header
                    .child(div().flex_1())
                    .child(render_icon(icon, 15., theme.muted))
                    .child(
                        div()
                            .max_w(px((width * 0.36).min(230.)))
                            .truncate()
                            .text_xs()
                            .text_color(rgb(theme.muted))
                            .child(scope.to_owned()),
                    )
            })
    }

    fn list(&self, model: Vec<Row>, busy: bool, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
        let width = self.width;
        let mut controls = 0;
        // 让行和 ScrollHandle 的直接子项一一对应，键盘焦点按行滚动。
        let rows = model.into_iter().map(|row| {
            let buttons = row.controls.iter().map(|control| {
                let button = self.control(&row, control, controls, busy, cx);
                controls += usize::from(control.action.is_some());
                button
            });
            let stacked =
                width < 450. || (row.controls.len() > 1 && width < 650.) || row.controls.len() > 3;
            self.row(&row, stacked).when(!row.controls.is_empty(), |r| {
                r.child(
                    line()
                        .gap(px(5.))
                        .when(stacked, |d| d.w_full())
                        .flex_wrap()
                        .children(buttons),
                )
            })
        });
        div()
            .id("settings-list")
            .debug_selector(|| "settings-list".into())
            .track_scroll(&self.page.scroll)
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.))
            .pb(px(12.))
            .children(rows)
    }

    fn navigation(&self, wide: bool, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
        let theme = self.theme;
        let id = self.id;
        div()
            .id("settings-navigation")
            .role(Role::TabList)
            .aria_label("Settings")
            .debug_selector(|| "settings-navigation".into())
            .flex()
            .flex_shrink_0()
            .gap(px(3.))
            .when(wide, |d| {
                d.flex_col()
                    .w(px(182.))
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(
                        line()
                            .h(px(64.))
                            .px(px(10.))
                            .child(render_icon(Icon::Settings, 20., theme.accent))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Settings"),
                            ),
                    )
            })
            .when(!wide, |d| {
                d.bg(rgb(theme.toolbar))
                    .rounded(px(12.))
                    .p(px(3.))
                    .overflow_x_scroll()
            })
            .children(Section::ALL.map(|item| {
                let active = self.page.section == item;
                let icon = match item {
                    Section::Settings => Icon::Home,
                    Section::Protection => Icon::Shield,
                    Section::Extensions => Icon::Layers,
                    Section::Storage => Icon::Folder,
                    Section::Flags => Icon::Sparkles,
                };
                let color = if active { theme.accent } else { theme.muted };
                line()
                    .id(("settings-section", item as usize))
                    .role(Role::Tab)
                    .aria_label(item.name())
                    .aria_selected(active)
                    .when(self.width < 650., |d| {
                        crate::app::sidebar::hint(d, item.name(), theme)
                    })
                    .debug_selector(move || format!("section-{}", item.name()))
                    .h(px(if wide { 40. } else { 34. }))
                    .rounded(px(9.))
                    .cursor_pointer()
                    .when(wide, |d| d.px(px(12.)).text_size(px(13.)).gap(px(10.)))
                    .when(!wide, |d| {
                        d.flex_1().min_w(px(28.)).justify_center().text_xs()
                    })
                    .when(active, |d| {
                        d.bg(rgb(theme.chrome)).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |d| d.hover(move |s| s.bg(rgb(theme.tab_hover))))
                    .child(render_icon(icon, 16., color))
                    .when(self.width >= 650., |d| d.child(item.name()))
                    .when(wide && item == Section::Flags && !active, |d| {
                        d.child(div().flex_1())
                            .child(render_icon(Icon::External, 13., theme.muted))
                    })
                    .on_click(cx.listener(
                        move |browser: &mut BrowserWindow, _: &ClickEvent, window, cx| {
                            browser.click_section(id, item, window, cx);
                            cx.stop_propagation();
                        },
                    ))
            }))
    }

    fn row(&self, row: &Row, stacked: bool) -> Div {
        let theme = self.theme;
        line()
            .rounded(px(13.))
            .px(px(if self.width < 330. { 9. } else { 16. }))
            .py(px(14.))
            .overflow_hidden()
            .bg(rgb(if row.highlight {
                theme.chrome
            } else {
                theme.toolbar
            }))
            .when(stacked, |d| d.flex_col().items_start().gap(px(12.)))
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .min_w(px(0.))
                    .when(!stacked, |d| d.flex_1())
                    .when(stacked, |d| d.w_full())
                    .when(self.width >= 330., |d| {
                        d.child(div().pt(px(2.)).child(render_icon(
                            row.icon,
                            17.,
                            if row.highlight {
                                theme.accent
                            } else {
                                theme.muted
                            },
                        )))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(19.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_clamp(2)
                                    .child(row.title.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(rgb(theme.muted))
                                    .when(
                                        row.controls
                                            .iter()
                                            .any(|c| matches!(c.action, Some(Action::Copy(_)))),
                                        |d| d.line_clamp(3),
                                    )
                                    .child(row.detail.clone()),
                            ),
                    ),
            )
    }

    fn footer(&self, busy: bool) -> Div {
        let theme = self.theme;
        let (message, color) = if busy {
            ("Updating settings…", theme.muted)
        } else if let Some((text, error)) = &self.page.note {
            (
                text.as_str(),
                if *error { theme.negative } else { theme.text },
            )
        } else if self.width >= 540. {
            (
                "← →  Sections       ↑ ↓  Navigate       Enter  Select",
                theme.muted,
            )
        } else {
            return div();
        };
        div()
            .flex_shrink_0()
            .py(px(10.))
            .px(px(4.))
            .border_t_1()
            .border_color(rgb(theme.border))
            .text_size(px(11.))
            .line_height(px(15.))
            .line_clamp(3)
            .text_color(rgb(color))
            .child(message.to_owned())
    }

    fn control(
        &self,
        row: &Row,
        control: &Control,
        index: usize,
        busy: bool,
        cx: &mut Context<BrowserWindow>,
    ) -> Stateful<Div> {
        let id = self.id;
        let theme = self.theme;
        let selected = control.action.is_some() && self.page.selected == Some(index);
        let disabled = control.action.is_none() || busy;
        let remove = matches!(control.action, Some(Action::Rule(Change::Remove(_))));
        let mut button = line()
            .id((
                if control.action.is_some() {
                    "settings-control"
                } else {
                    "settings-unavailable"
                },
                index,
            ))
            .role(Role::Button)
            .aria_label(format!("{} · {}", control.label, row.title))
            .debug_selector(|| format!("settings-{}-{index}", control.label))
            .aria_description(row.detail.clone())
            .aria_disabled(disabled)
            .justify_center()
            .h(px(30.))
            .px(px(10.))
            .rounded(px(8.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .border_1()
            .border_color(rgba(0))
            .when(selected, |s| {
                s.aria_active_descendant().border_color(rgb(theme.accent))
            })
            .when(disabled, |s| s.opacity(0.52));
        if !disabled && let Some(action) = control.action.clone() {
            button = button
                .cursor_pointer()
                .hover(move |s| {
                    s.border_color(rgb(if remove { theme.negative } else { theme.accent }))
                })
                .on_click(cx.listener(move |browser, _: &ClickEvent, window, cx| {
                    browser.click_setting(id, action.clone(), window, cx);
                    cx.stop_propagation();
                }));
        }
        match control.kind {
            ControlKind::Switch(on) => switch_button(button, row, control.label, on, theme),
            ControlKind::Choice(chosen) => button
                .role(Role::RadioButton)
                .aria_toggled(if chosen {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .bg(rgb(if chosen { theme.chrome } else { theme.page }))
                .when(chosen, |d| {
                    d.font_weight(FontWeight::SEMIBOLD)
                        .gap(px(4.))
                        .child(render_icon(Icon::Check, 13., theme.accent))
                })
                .child(control.label),
            ControlKind::Button => button
                .bg(rgb(if row.highlight {
                    theme.tab_active
                } else {
                    theme.address
                }))
                .text_color(rgb(if remove {
                    theme.negative
                } else if row.highlight {
                    theme.accent
                } else {
                    theme.text
                }))
                .child(control.label),
        }
    }
}

fn switch_button(
    button: Stateful<Div>,
    row: &Row,
    label: &'static str,
    on: bool,
    theme: BrowserTheme,
) -> Stateful<Div> {
    button
        .role(Role::Switch)
        .aria_label(row.title.clone())
        .aria_toggled(if on { Toggled::True } else { Toggled::False })
        .px(px(5.))
        .gap(px(6.))
        .child(
            div()
                .text_color(rgb(theme.muted))
                .text_size(px(11.))
                .child(label),
        )
        .child(
            line()
                .w(px(32.))
                .h(px(18.))
                .px(px(3.))
                .rounded_full()
                .bg(rgb(if on { theme.accent } else { theme.border }))
                .when(on, |d| d.justify_end())
                .child(div().size(px(12.)).rounded_full().bg(rgb(if on {
                    theme.tab_active
                } else {
                    theme.muted
                }))),
        )
}
