//! 编辑器和菜单位于网页及原生工具栏上方。编辑时只操作草稿。

mod cards;
use super::{LayoutHost, Reveal, context, edit, named};
use crate::shell::components::{Config, Dock, Edit, Editor, Menu};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme as Theme;
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, FontWeight, MouseDownEvent, MouseMoveEvent, Role, Stateful, Window,
    div, px, rgb, rgba,
};

pub fn overlay<V: LayoutHost>(
    editor: &Editor,
    theme: Theme,
    window: &Window,
    cx: &mut Context<V>,
) -> Option<AnyElement> {
    if !editor.editing() && editor.menu.is_none() {
        return None;
    }
    let viewport = window.viewport_size();
    let size = (f32::from(viewport.width), f32::from(viewport.height));
    let mut root = named("layout-overlay")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .child(modal_shield());
    if let Some(config) = &editor.draft {
        root = root
            .child(
                context(named("layout-backdrop"), None, cx)
                    .absolute()
                    .size_full()
                    .occlude()
                    .bg(rgba(0x11152a66)),
            )
            .child(dialog(editor, config, size, theme, cx));
    }
    if let Some(menu) = &editor.menu {
        // 弹出菜单的那次右键释放不应关闭菜单，也不能操作其下的组件。
        root = root
            .child(
                named("dismiss-layout-menu")
                    .absolute()
                    .size_full()
                    .occlude()
                    .on_any_mouse_down(cx.listener(|host, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        host.edit_layout(Edit::CloseMenu, window, cx);
                    })),
            )
            .child(popup(menu, size, theme, cx));
    }
    Some(root.into_any_element())
}

fn popup<V: LayoutHost>(
    menu: &Menu,
    size: (f32, f32),
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let [x, y, w, h] = menu.bounds(size);
    let list = div()
        .id("layout-menu-items")
        .size_full()
        .overflow_y_scroll()
        .children(menu.entries.iter().enumerate().map(|(index, entry)| {
            let id = entry.id;
            let checked = entry.checked == Some(true);
            let selected = index == menu.selected;
            let line = named(id)
                .role(Role::MenuItem)
                .aria_label(entry.label.clone())
                .aria_selected(selected)
                .cursor_pointer()
                .h(px(Menu::ROW_HEIGHT))
                .rounded(px(6.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .when(selected, |s| s.bg(rgba((t.accent << 8) | 0x24)))
                .child(div().size(px(14.)).flex_shrink_0().when(checked, |d| {
                    d.child(render_icon(Icon::Check, 14., t.accent))
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(entry.label.clone()),
                )
                .on_mouse_move(cx.listener(move |host, _: &MouseMoveEvent, _, cx| {
                    if let Some(menu) = &mut host.layout_editor().menu
                        && menu.selected != index
                        && menu.entries.get(index).is_some_and(|e| e.id == id)
                    {
                        menu.selected = index;
                        cx.notify();
                    }
                }))
                .on_click(edit(entry.action, cx));
            div()
                .w_full()
                .when(entry.divider, |row| {
                    row.child(
                        div()
                            .h(px(Menu::DIVIDER_HEIGHT))
                            .flex()
                            .items_center()
                            .px(px(7.))
                            .child(div().w_full().h(px(1.)).bg(rgb(t.border))),
                    )
                })
                .child(line)
        }));
    named("layout-menu")
        .role(Role::Menu)
        .aria_label("Layout")
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .occlude()
        .bg(rgb(t.toolbar))
        .border_1()
        .border_color(rgb(t.border))
        .text_size(px(13.))
        .text_color(rgb(t.text))
        .rounded(px(12.))
        .shadow_lg()
        .p(px(5.))
        .child(Reveal {
            list,
            selected: Some(menu.selected),
        })
}

fn dialog<V: LayoutHost>(
    editor: &Editor,
    config: &Config,
    size: (f32, f32),
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let width = (size.0 - 24.).clamp(1., 876.);
    let height = (size.1 - 24.).clamp(1., 510.);
    let compact = width < 700.;
    let gap = if compact { 5. } else { 10. };
    let columns = div()
        .id("layout-columns")
        .flex()
        .gap(px(gap))
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_x_scroll()
        .children(
            Dock::ALL
                .map(Some)
                .into_iter()
                .chain([None])
                .map(|dock| cards::column(config, dock, editor.selected(), compact, t, cx)),
        );
    let caption = if compact {
        "Drag panels to move them or sidebar titles to swap sides."
    } else {
        "Drag panels to move them or sidebar titles to swap sides. Tab to select, arrows to move, Space to hide or show."
    };
    context(named("layout-editor"), None, cx)
        .role(Role::Dialog)
        .aria_label("Customize layout")
        .absolute()
        .left(px((size.0 - width) * 0.5))
        .top(px((size.1 - height) * 0.5))
        .w(px(width))
        .h(px(height))
        .occlude()
        .flex()
        .flex_col()
        .rounded(px(16.))
        .p(px(if compact { 7. } else { 17. }))
        .bg(rgb(t.toolbar))
        .border_1()
        .border_color(rgb(t.border))
        .shadow_lg()
        .text_color(rgb(t.text))
        .text_size(px(13.))
        .overflow_hidden()
        .child(
            div()
                .h(px(54.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(17.))
                        .child("Customize layout"),
                )
                .child(div().truncate().text_color(rgb(t.muted)).child(caption)),
        )
        .child(columns)
        .child(footer(t, compact, editor.menu.is_some(), cx))
}

fn footer<V: LayoutHost>(
    t: Theme,
    compact: bool,
    menu_open: bool,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let mut button = |id: &'static str, title: &'static str, action| {
        let key = if menu_open {
            format!("dialog-{id}")
        } else {
            id.to_owned()
        };
        named(key)
            .role(Role::Button)
            .aria_label(title)
            .cursor_pointer()
            .h(px(30.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px(px(if compact { 10. } else { 13. }))
            .rounded(px(8.))
            .font_weight(FontWeight::MEDIUM)
            .when(action == Edit::Done, |s| {
                s.bg(rgb(t.accent))
                    .text_color(rgb(t.toolbar))
                    .hover(|s| s.opacity(0.85))
            })
            .when(action != Edit::Done, |s| {
                s.hover(move |s| s.bg(rgb(t.tab_hover)))
            })
            .child(title)
            .on_click(edit(action, cx))
    };
    div()
        .id("layout-footer")
        .h(px(46.))
        .pt(px(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_x_scroll()
        .child(button(
            "layout-reset",
            if compact { "Reset" } else { "Restore defaults" },
            Edit::Reset,
        ))
        .child(button(
            "layout-swap",
            if compact { "Swap" } else { "Swap sides" },
            Edit::SwapSides,
        ))
        .child(div().flex_1())
        .child(button("layout-cancel", "Cancel", Edit::Cancel))
        .child(button("layout-done", "Done", Edit::Done))
}
