//! 只有编辑器创建和接收组件载荷，普通标签拖拽继续走宿主的标签与分屏逻辑。

use super::{Icon, LayoutHost, Reveal, Theme, context, edit, named, render_icon};
use crate::shell::components::{Component, Config, Dock, Edit};
use gpui::prelude::*;
use gpui::{
    Context, CursorStyle, Div, EntityId, FontWeight, Role, Stateful, Window, div, px, rgb, rgba,
};

const CARD_HEIGHT: f32 = 34.;

struct PanelDrag {
    owner: EntityId,
    item: Component,
}

struct SidebarDrag {
    owner: EntityId,
    side: Dock,
}

struct Preview(Icon, &'static str, Theme);

impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let Self(icon, label, t) = *self;
        div()
            .w(px(146.))
            .h(px(CARD_HEIGHT))
            .px(px(10.))
            .gap(px(8.))
            .flex()
            .items_center()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(t.accent))
            .bg(rgb(t.toolbar))
            .shadow_lg()
            .text_size(px(13.))
            .text_color(rgb(t.text))
            .child(render_icon(icon, 15., t.accent))
            .child(label)
    }
}

fn dots(theme: Theme) -> Div {
    let mut dots = div().relative().w(px(7.)).h(px(12.)).flex_shrink_0();
    for x in [0., 4.] {
        for y in [0., 5., 10.] {
            dots = dots.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .size(px(2.))
                    .rounded_full()
                    .bg(rgb(theme.muted)),
            );
        }
    }
    dots
}

/// 列末尾始终留出着陆点，卡片的上下半区分别代表插在前面和后面。
fn target<V: LayoutHost>(
    element: Stateful<Div>,
    dock: Option<Dock>,
    anchor: Option<Component>,
    after: bool,
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let owner = cx.entity_id();
    element
        .drag_over::<PanelDrag>(move |s, drag, _, _| {
            if drag.owner != owner || Some(drag.item) == anchor {
                return s;
            }
            if anchor.is_none() {
                return s
                    .bg(rgba((t.accent << 8) | 0x1a))
                    .border_1()
                    .border_color(rgb(t.accent));
            }
            let style = if after {
                s.border_b_2()
            } else {
                s.border_t_2()
            };
            style.border_color(rgb(t.accent))
        })
        .on_drop(cx.listener(move |host, drag: &PanelDrag, window, cx| {
            // 每次重新查询草稿；关闭菜单、退出编辑器或窗口切换后不能误投。
            let editor = host.layout_editor();
            if drag.owner == cx.entity_id()
                && editor.menu.is_none()
                && let Some(draft) = &editor.draft
                && let Some(command) = draft.drop_edit(drag.item, dock, anchor, after)
            {
                host.edit_layout(command, window, cx);
            }
        }))
}

fn card<V: LayoutHost>(
    item: Component,
    dock: Option<Dock>,
    selected: bool,
    compact: bool,
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let source = PanelDrag {
        owner: cx.entity_id(),
        item,
    };
    context(named(format!("layout-card-{}", item.id())), Some(item), cx)
        .role(Role::Button)
        .aria_label(item.label())
        .aria_selected(selected)
        .cursor(CursorStyle::OpenHand)
        .relative()
        .w_full()
        .h(px(CARD_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(7.))
        .rounded(px(8.))
        .px(px(if compact { 6. } else { 9. }))
        .text_size(px(if compact { 12. } else { 13. }))
        .font_weight(FontWeight::MEDIUM)
        .bg(rgb(t.toolbar))
        .border_1()
        .border_color(rgb(if selected { t.accent } else { t.border }))
        .hover(move |s| s.bg(rgb(t.tab_hover)))
        .when(!compact, |tile| {
            tile.child(dots(t))
                .child(render_icon(Icon::for_component(item), 15., t.accent))
        })
        .child(div().flex_1().min_w(px(0.)).truncate().child(item.label()))
        .on_click(edit(Edit::Select(item), cx))
        .on_drag(source, move |d, _, _, cx| {
            cx.new(|_| Preview(Icon::for_component(d.item), d.item.label(), t))
        })
        .children([true, false].map(|after| {
            let area = div()
                .id(if after { "after" } else { "before" })
                .absolute()
                .left_0()
                .right_0()
                .h(px(CARD_HEIGHT * 0.5))
                .when(after, |d| d.bottom_0())
                .when(!after, |d| d.top_0());
            target(area, dock, Some(item), after, t, cx)
        }))
}

fn heading<V: LayoutHost>(
    config: &Config,
    dock: Option<Dock>,
    count: usize,
    compact: bool,
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let title = match (dock, compact) {
        (None, _) => "Hidden",
        (Some(Dock::Left), true) => "Left",
        (Some(Dock::Right), true) => "Right",
        (Some(side), _) => side.label(),
    };
    let id = dock.map_or("hidden", Dock::id);
    let sidebar = dock.filter(|side| *side != Dock::Top);
    let owner = cx.entity_id();
    let mut header = named(format!("layout-heading-{id}"))
        .w_full()
        .h(px(26.))
        .px(px(4.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(6.))
        .font_weight(FontWeight::SEMIBOLD)
        .when(sidebar.is_some(), |h| h.child(dots(t)))
        .child(div().flex_1().min_w(px(0.)).truncate().child(title));
    let mut badge = count.to_string();
    if let Some(side) = sidebar {
        let open = if side == Dock::Left {
            config.left_open
        } else {
            config.right_open
        };
        if !open && count > 0 {
            badge = "Off".into();
        }
        header = header
            .cursor(CursorStyle::OpenHand)
            .rounded(px(6.))
            .hover(move |s| s.bg(rgb(t.tab_hover)))
            .on_drag(SidebarDrag { owner, side }, move |_, _, _, cx| {
                let icon = if side == Dock::Left {
                    Icon::Sidebar
                } else {
                    Icon::SidebarRight
                };
                cx.new(|_| Preview(icon, side.label(), t))
            })
            .when(count > 0, |h| {
                h.role(Role::Button)
                    .aria_label(format!("Toggle {}", side.label()))
                    .on_click(edit(Edit::Toggle(side), cx))
            });
    }
    header.child(div().text_xs().text_color(rgb(t.muted)).child(badge))
}

pub(super) fn column<V: LayoutHost>(
    config: &Config,
    dock: Option<Dock>,
    selected: Option<Component>,
    compact: bool,
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let content: Vec<_> = match dock {
        None => config.hidden_items().collect(),
        Some(side) => config.visible(side).collect(),
    };
    let id = dock.map_or("hidden", Dock::id);
    let ink = if dock.is_some() { t.accent } else { t.muted };
    let end = named(format!("layout-drop-{id}"))
        .aria_label(if dock.is_some() {
            "Move here"
        } else {
            "Hide here"
        })
        .w_full()
        .flex_grow(1.)
        .flex_shrink_0()
        .min_h(px(30.))
        .rounded(px(8.))
        .flex()
        .items_center()
        .justify_center()
        .when(content.is_empty(), |slot| {
            slot.text_xs().text_color(rgb(t.muted)).child("Drop here")
        });
    let column = named(format!("layout-column-{id}"))
        .flex_1()
        .min_w(px(92.))
        .h_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .bg(rgba((ink << 8) | 0x0e))
        .rounded(px(12.))
        .p(px(if compact { 4. } else { 7. }))
        .child(heading(config, dock, content.len(), compact, t, cx))
        .when(!content.is_empty(), |d| {
            let list = div()
                .id("layout-cards")
                .w_full()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .overflow_y_scroll()
                .children(
                    content
                        .iter()
                        .map(|&c| card(c, dock, selected == Some(c), compact, t, cx)),
                );
            d.child(Reveal {
                list,
                selected: content.iter().position(|&c| selected == Some(c)),
            })
        })
        .child(target(end, dock, None, false, t, cx));
    match dock {
        Some(Dock::Left | Dock::Right) => sidebar_target(column, dock, t, cx),
        _ => column,
    }
}

/// 独立的载荷类型让整栏命中整列，卡片的上下半区仍只接收单个组件。
fn sidebar_target<V: LayoutHost>(
    column: Stateful<Div>,
    dock: Option<Dock>,
    t: Theme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let owner = cx.entity_id();
    column
        .drag_over::<SidebarDrag>(move |style, drag, _, _| {
            if drag.owner != owner || drag.side.swap_on_drop(dock).is_none() {
                return style;
            }
            style
                .bg(rgba((t.accent << 8) | 0x1a))
                .border_1()
                .border_color(rgb(t.accent))
        })
        .on_drop(cx.listener(move |host, drag: &SidebarDrag, window, cx| {
            let editor = host.layout_editor();
            if drag.owner == cx.entity_id()
                && editor.menu.is_none()
                && editor.editing()
                && let Some(command) = drag.side.swap_on_drop(dock)
            {
                host.edit_layout(command, window, cx);
            }
        }))
}
