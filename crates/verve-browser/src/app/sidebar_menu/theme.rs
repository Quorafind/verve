//! 颜色和材质先写入侧栏菜单的草稿。关闭、失焦或换页均可直接丢弃预览。
use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, HitboxBehavior, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Role, Stateful, canvas, div, px, relative, rgb,
};

use super::{BrowserTheme, BrowserWindow, MenuKey, MenuKind, SidebarMenu, render_icon};
use crate::app::render::glass::{gradient, grain};
use crate::shell::icons::ChromeIcon as Icon;
use crate::shell::sidebar::Slider;
use crate::workspace::SpaceColor;

impl BrowserWindow {
    fn theme_header(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        line(26.)
            .gap(px(8.))
            .child(render_icon(Icon::Palette, 16., theme.accent))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.workspace.current().name.clone()),
            )
            .child(
                button("theme-close", "Close theme preview")
                    .size(px(26.))
                    .hover(|s| s.bg(rgb(theme.tab_hover)))
                    .child(render_icon(Icon::TabClose, 16., theme.muted))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.dismiss_sidebar_menu(cx);
                    })),
            )
    }

    pub(super) fn theme_controls(
        &self,
        menu: &SidebarMenu,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> [AnyElement; 6] {
        let title = self.theme_header(theme, cx);
        let swatches = line(34.)
            .justify_between()
            .children(SpaceColor::ALL.map(|color| {
                let selected = color == menu.color;
                let accent = color.accent(self.dark);
                div()
                    .id(("theme-color", color as usize))
                    .debug_selector(|| format!("theme-color-{}", color.name()))
                    .role(Role::Button)
                    .aria_label(color.name())
                    .aria_selected(selected)
                    .cursor_pointer()
                    .size(px(30.))
                    .rounded_full()
                    .flex()
                    .justify_center()
                    .items_center()
                    .when(selected, |s| {
                        s.border_2().border_color(rgb(if menu.selected == 0 {
                            accent
                        } else {
                            theme.muted
                        }))
                    })
                    .hover(move |s| s.bg(rgb(theme.tab_hover)))
                    .child(div().size(px(21.)).rounded_full().bg(rgb(accent)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if let Some(menu) = &mut this.sidebar_menu {
                            menu.selected = 0;
                            menu.color = color;
                            cx.notify();
                        }
                    }))
            }));
        let actions = line(30.)
            .justify_between()
            .child(
                button("theme-reset", "Reset theme")
                    .px(px(10.))
                    .hover(|s| s.bg(rgb(theme.tab_hover)))
                    .text_color(rgb(theme.muted))
                    .child("Reset")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if let Some(menu) = &mut this.sidebar_menu {
                            menu.reset_theme();
                            cx.notify();
                        }
                    })),
            )
            .child(
                button("theme-done", "Apply theme")
                    .px(px(17.))
                    .bg(rgb(theme.accent))
                    .text_color(rgb(if self.dark { 0x17181d } else { 0xffffff }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .hover(|s| s.opacity(0.88))
                    .child("Done")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.sidebar_choice(MenuKey::Commit, window, cx);
                    })),
            );
        [
            title.into_any_element(),
            swatches.into_any_element(),
            preview(menu.color, theme).into_any_element(),
            slider(menu, Slider::Intensity, theme, cx),
            slider(menu, Slider::Grain, theme, cx),
            actions.into_any_element(),
        ]
    }
}

fn line(height: f32) -> Div {
    div()
        .w_full()
        .h(px(height))
        .flex_shrink_0()
        .flex()
        .items_center()
}

fn button(key: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(key)
        .debug_selector(|| key.to_owned())
        .role(Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.))
}

fn preview(color: SpaceColor, theme: BrowserTheme) -> Div {
    line(56.)
        .relative()
        .px(px(12.))
        .rounded(px(10.))
        .bg(gradient(theme.glass, false))
        .when(theme.glass.grain_opacity > 0., |d| {
            d.child(grain(theme.glass, None))
        })
        .child(
            div()
                .h(px(31.))
                .px(px(12.))
                .flex()
                .items_center()
                .gap(px(8.))
                .bg(rgb(theme.tab_active))
                .rounded(px(8.))
                .shadow_sm()
                .child(render_icon(Icon::Palette, 15., theme.accent))
                .child(color.name()),
        )
}

fn slider(
    menu: &SidebarMenu,
    slider: Slider,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> AnyElement {
    let (key, label) = match slider {
        Slider::Intensity => ("theme-intensity", "Intensity"),
        Slider::Grain => ("theme-grain", "Grain"),
    };
    let active = menu.selected == slider.index();
    let value = slider.value(menu.glass);
    let position = relative(f32::from(value) / 100.);
    let track = div()
        .id(key)
        .debug_selector(|| key.to_owned())
        .role(Role::Slider)
        .aria_label(label)
        .aria_value(format!("{value}%"))
        .cursor_pointer()
        .relative()
        .w_full()
        .h(px(20.))
        .flex()
        .items_center()
        .px(px(7.))
        .child(
            div()
                .w_full()
                .h(px(4.))
                .relative()
                .rounded_full()
                .bg(rgb(theme.border))
                .child(
                    div()
                        .w(position)
                        .h_full()
                        .rounded_full()
                        .bg(rgb(theme.accent)),
                )
                .child(
                    div()
                        .absolute()
                        .left(position)
                        .ml(px(-7.))
                        .top(px(-5.))
                        .size(px(14.))
                        .rounded_full()
                        .shadow_sm()
                        .border_1()
                        .border_color(rgb(if active { theme.accent } else { theme.border }))
                        .bg(rgb(0xffffff)),
                ),
        )
        .child(slider_events(slider, cx));
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .h(px(36.))
        .w_full()
        .child(
            line(16.)
                .text_size(px(12.))
                .text_color(rgb(if active { theme.accent } else { theme.muted }))
                .justify_between()
                .child(label)
                .child(format!("{value}%")),
        )
        .child(track)
        .into_any_element()
}

fn slider_events(slider: Slider, cx: &Context<BrowserWindow>) -> impl IntoElement + use<> {
    let root = cx.weak_entity();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            // 使用当前绘制位置，短窗口滚动后拖动也能与指示点对齐。
            let fraction = move |x: gpui::Pixels| {
                f32::from(x - bounds.left() - px(7.)) / (f32::from(bounds.size.width) - 14.).max(1.)
            };
            let start = root.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase.bubble() && e.button == MouseButton::Left && hitbox.is_hovered(window) {
                    let _ = start.update(cx, |browser, cx| {
                        if let Some(menu) = &mut browser.sidebar_menu
                            && menu.kind == MenuKind::Theme
                        {
                            browser.sidebar_slider = Some(slider);
                            menu.set_slider(slider, fraction(e.position.x));
                            cx.notify();
                            cx.stop_propagation();
                        }
                    });
                }
            });
            // 在窗口捕获阶段跟踪离开滑块区域后的移动和释放，避免误触遮罩关闭菜单。
            let motion = root.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                if phase.capture()
                    && e.pressed_button == Some(MouseButton::Left)
                    && let Some(view) = motion.upgrade()
                    && view.read(cx).sidebar_slider == Some(slider)
                {
                    view.update(cx, |browser, cx| {
                        if let Some(menu) = &mut browser.sidebar_menu {
                            menu.set_slider(slider, fraction(e.position.x));
                            cx.notify();
                        }
                        cx.stop_propagation();
                    });
                }
            });
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                if phase.capture()
                    && e.button == MouseButton::Left
                    && let Some(view) = root.upgrade()
                    && view.read(cx).sidebar_slider == Some(slider)
                {
                    view.update(cx, |browser, cx| {
                        browser.sidebar_slider = None;
                        if let Some(menu) = &mut browser.sidebar_menu {
                            menu.set_slider(slider, fraction(e.position.x));
                            cx.notify();
                        }
                        cx.stop_propagation();
                    });
                }
            });
        },
    )
    .absolute()
    .left_0()
    .top_0()
    .size_full()
}
