//! Rune 只负责把浏览器模型映射到窗口控件。页面内容来自 Verve 的显示清单。

use rune::{Color, Cx, El, PointerButton, ScrollSpec, TextStyle, col, el, row, text};
use verve_browser::shell::components::Dock;
#[cfg(feature = "devtools")]
use verve_browser::shell::console::ConsoleDock;
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::{
    FRAME_PAD, FRAME_RADIUS, TitlebarStyle as Bar, WindowLayout, truncate_title,
};
use verve_browser::shell::navigation::StatusPill;
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::{
    boosts, browser::Browser, customize, dialogs, find, icons::icon, journal, little, menu, panes,
    prompt, select, settings, sidebar, sidebar_layout, switcher, titlebar,
};

pub(super) fn status_pill(s: &Browser, t: Theme, container: (f32, f32)) -> Option<El> {
    let tab = s.tabs.get(s.active)?;
    let pill = StatusPill::from_state(&tab.hover_url, tab.session.url(), tab.session.load_stage())?;
    let progress = pill.progress();
    let height = if progress.is_some() { 28. } else { 26. };
    let mut line = row().h(26.).px(12.).gap(6.).center_y();
    if progress.is_some() {
        line = line.child(el().size(6., 6.).radius(3.).fill(Color::srgb(t.accent)));
    }
    line = line.child(
        label(truncate_title(&pill.text, 88), 12., 450., t.text)
            .min_w(0.)
            .shrink(),
    );
    let mut card = col()
        .key("status-pill")
        .absolute(10., (container.1 - height - 10.).max(0.))
        .max_w((container.0 - 20.).clamp(1., 560.))
        .radius(9.)
        .clip_rounded(9.)
        .border(1., Color::srgb(t.border))
        .fill(Color::srgb(t.toolbar))
        .shadow(2., 8., Color::BLACK.alpha(0.12))
        .child(line);
    if let Some(ratio) = progress {
        card = card.child(
            row()
                .w_full()
                .h(2.)
                .fill(Color::srgb(t.border))
                .child(el().h_full().grow(ratio).fill(Color::srgb(t.accent)))
                .child(el().h_full().grow((1. - ratio).max(0.))),
        );
    }
    Some(card)
}

pub(super) fn label(value: impl Into<String>, size: f32, weight: f32, color: u32) -> El {
    text(value.into())
        .font(TextStyle::new(size, weight))
        .color(Color::srgb(color))
        .truncate()
}

pub(super) fn button(
    t: Theme,
    key: &'static str,
    title: &'static str,
    img: Icon,
    enabled: bool,
    press: fn(&mut Browser),
) -> El {
    let ink = Color::srgb(
        if enabled && !matches!(img, Icon::Sidebar | Icon::SidebarRight) {
            t.text
        } else {
            t.muted
        },
    );
    let b = el()
        .key(key)
        .role("button")
        .label(title)
        .disabled(!enabled)
        .no_window_drag()
        .size(Bar::BUTTON_SIZE, Bar::BUTTON_SIZE)
        .radius(Bar::BUTTON_RADIUS)
        .center()
        .child(icon(img, Bar::ICON_SIZE, ink));
    if enabled {
        b.hover(Color::srgb(t.tab_hover)).on_press(press)
    } else {
        b
    }
}

pub(super) fn window(s: &Browser, cx: &mut Cx<Browser>) -> El {
    s.follow_appearance(cx.system_dark());
    // CPU 快速启动、设备切换都会使 Rune 重新求值。下一次 poll 重建可见页面。
    let gpu = !s.cpu_only && cx.renderer_kind().is_gpu();
    if s.gpu.replace(gpu) != gpu {
        (s.wake)();
    }
    let t = match &s.sidebar_menu {
        Some(menu) if menu.kind == verve_browser::shell::sidebar::MenuKind::Theme => {
            Theme::for_glass(menu.color, menu.glass, s.dark.get())
        }
        _ => Theme::for_space(s.workspace.current(), s.dark.get()),
    };
    let size = cx.window_size();
    let mut root = if s.fullscreen {
        page(s, s.active, t, 0.)
    } else if s.is_little() {
        little::window(s, cx, t)
    } else {
        desktop(s, cx, t)
    };
    root = el()
        .key("browser-window")
        .w_full()
        .h_full()
        .on_layout_tx(Browser::resize_window)
        .child(root);
    if s.editing {
        root = root.on_paste(Browser::paste_address);
    }
    for overlay in [
        panes::peek(s, t, size),
        sidebar_layout::floating(s, t, cx),
        sidebar::overlay(s, t, cx),
        journal::overlay(s, t, size),
        boosts::overlay(s, t, size),
        prompt::overlay(s, t, size),
        switcher::overlay(s, t, size),
        select::overlay(s, t),
        menu::overlay(s, t, size),
        customize::overlay(s, t, cx),
        dialogs::overlay(s, t, size),
    ]
    .into_iter()
    .flatten()
    {
        root = root.child(overlay);
    }
    if let Some(toast_el) = render_toast(s, t, size) {
        root = root.child(toast_el);
    }
    root
}

fn render_toast(s: &Browser, t: Theme, size: (f32, f32)) -> Option<El> {
    let toast = s.message.as_ref()?;
    let has_snapshot = toast.snapshot.is_some();
    let max_w = if has_snapshot { 700. } else { 480. };
    let width = (size.0 - 32.).clamp(1., max_w);
    let bottom = if s.snapshot_open() {
        size.1 * 0.04 + 100.
    } else {
        66.
    };
    let text_el = label(&toast.text, 13., 510., t.page).min_w(0.).shrink();
    let mut bar = row()
        .key("toast")
        .absolute((size.0 - width) / 2., (size.1 - bottom).max(0.))
        .size(width, 40.)
        .center_y()
        .gap(8.)
        .radius(12.)
        .px(12.)
        .no_window_drag()
        .hit()
        .fill(Color::srgb(t.text).alpha(0.93));
    if has_snapshot {
        let action = |key: &'static str, title: &'static str, press: fn(&mut Browser)| {
            row()
                .key(key)
                .role("button")
                .label(title)
                .h(26.)
                .px(9.)
                .radius(7.)
                .center()
                .border(1., Color::srgb(t.muted))
                .hover(Color::srgb(t.muted).alpha(0.45))
                .child(label(title, 12., 500., t.page))
                .on_press(press)
        };
        bar = bar
            .child(text_el.grow(1.))
            .child(action(
                "toast-snapshot-view",
                "View",
                Browser::open_saved_snapshot,
            ))
            .child(action(
                "toast-snapshot-reveal",
                "Show in folder",
                Browser::reveal_saved_snapshot,
            ));
    } else {
        bar = bar.center().child(text_el);
    }
    Some(bar)
}

fn desktop(s: &Browser, cx: &mut Cx<Browser>, t: Theme) -> El {
    cx.caption_color(Color::srgb(t.muted));
    let insets = cx.chrome_insets();
    let (components, layout) = s.component_layout(cx.window_size());
    let panels = sidebar::Panels::new(s, t);
    let mut root = super::glass::desktop(
        row().key("desktop").w_full().h_full(),
        s,
        cx,
        t.glass,
        layout,
    );
    if let Some(left) = layout.sidebar {
        root = root
            .child(panels.side(Dock::Left, left, insets.leading))
            .child(sidebar_layout::grip(t, Dock::Left));
    }
    let (w, h) = layout.content_size(cx.window_size());
    let card_w = w + 2. + layout.tools_left + layout.tools_right;
    let card_h = h + 2. + layout.tools_top + layout.tools_height;
    let pages = panes::pages(s, t, cx.window_size(), (w, h), cx.env().scale);
    let main_card = page_card(s, t, layout, (w, h), (card_w, card_h), pages);
    // 系统按钮占用的空间只需留一次，侧栏若覆盖了整段按钮区，中间的顶栏不再重复留白。
    let leading = (insets.leading - layout.sidebar.unwrap_or_default()).max(0.);
    let trailing = (insets.trailing - layout.right_sidebar.unwrap_or_default()).max(0.);
    let (title, address) = titlebar::top(s, t, card_w, leading, trailing, &components);
    let mut content = col()
        .key("browser-content")
        .h_full()
        .pl(if layout.sidebar.is_some() {
            0.
        } else {
            FRAME_PAD
        })
        .pr(if layout.right_sidebar.is_some() {
            0.
        } else {
            FRAME_PAD
        })
        .child(title);
    if layout.top_extra > 0. {
        let mut top = col()
            .key("top-components")
            .w(card_w)
            .h(layout.top_extra)
            .scroll(ScrollSpec::default());
        for component in components.top {
            top = top.child(panels.top_row(component, card_w));
        }
        content = content.child(top);
    }
    content = content.child(main_card);
    root = root.child(content);
    if let Some(right) = layout.right_sidebar {
        root = root
            .child(sidebar_layout::grip(t, Dock::Right))
            .child(panels.side(Dock::Right, right, insets.trailing));
    }
    root.children(address)
}

fn page_card(
    s: &Browser,
    t: Theme,
    layout: WindowLayout,
    (page_w, page_h): (f32, f32),
    (card_w, card_h): (f32, f32),
    pages: El,
) -> El {
    #[cfg(feature = "devtools")]
    if let Some((dock, panel)) = super::console::panel(s, layout, card_w, card_h) {
        let frame = docked_page_frame(t, page_w, page_h, dock, pages);
        let stack = match dock {
            ConsoleDock::Bottom => col().child(frame).child(panel),
            ConsoleDock::Top => col().child(panel).child(frame),
            ConsoleDock::Right => row().child(frame).child(panel),
            ConsoleDock::Left => row().child(panel).child(frame),
        };
        return stack
            .key("page-console-stack")
            .size(card_w, card_h)
            .radius(FRAME_RADIUS)
            .shadow(2., 6., Color::BLACK.alpha(0.07));
    }
    #[cfg(not(feature = "devtools"))]
    let _ = (s, layout, card_w, card_h);
    col()
        .key("page-frame")
        .size(page_w + 2., page_h + 2.)
        .padding(1.)
        .radius(FRAME_RADIUS)
        .border(1., Color::srgb(t.border))
        .fill(Color::srgb(t.page))
        .shadow(2., 6., Color::BLACK.alpha(0.07))
        .child(pages)
}

#[cfg(feature = "devtools")]
fn docked_page_frame(t: Theme, page_w: f32, page_h: f32, dock: ConsoleDock, pages: El) -> El {
    let border = Color::srgb(t.border);
    let fill = Color::srgb(t.page);
    let r = FRAME_RADIUS;
    match dock {
        ConsoleDock::Bottom => col()
            .key("page-frame")
            .size(page_w + 2., page_h + 1.)
            .pt(1.)
            .pl(1.)
            .pr(1.)
            .corners([r, r, 0., 0.])
            .border_sides([1., 1., 0., 1.], border)
            .fill(fill)
            .child(pages),
        ConsoleDock::Top => col()
            .key("page-frame")
            .size(page_w + 2., page_h + 1.)
            .pb(1.)
            .pl(1.)
            .pr(1.)
            .corners([0., 0., r, r])
            .border_sides([0., 1., 1., 1.], border)
            .fill(fill)
            .child(pages),
        ConsoleDock::Right => col()
            .key("page-frame")
            .size(page_w + 1., page_h + 2.)
            .pt(1.)
            .pb(1.)
            .pl(1.)
            .corners([r, 0., 0., r])
            .border_sides([1., 0., 1., 1.], border)
            .fill(fill)
            .child(pages),
        ConsoleDock::Left => col()
            .key("page-frame")
            .size(page_w + 1., page_h + 2.)
            .pt(1.)
            .pb(1.)
            .pr(1.)
            .corners([0., r, r, 0.])
            .border_sides([1., 1., 1., 0.], border)
            .fill(fill)
            .child(pages),
    }
}

pub(super) fn page(s: &Browser, index: usize, t: Theme, radius: f32) -> El {
    let tab = &s.tabs[index];
    let active = index == s.active;
    let id = tab.meta.id;
    let mut frame = el()
        .key(format!("viewport-{id}"))
        .w_full()
        .h_full()
        .radius(radius)
        .clip_rounded(radius)
        .fill(Color::srgb(t.page))
        .on_layout_tx(move |b: &mut Browser, rect, tx| b.resize(id, rect, tx));
    // 切换分栏时必须保留实际输入节点的路径，否则按下时激活页面会丢失抬起事件。
    // 截图脚本只读活动分栏的几何和就绪标记，标记不参与命中。
    if active {
        let mut marker = el().key("viewport").absolute(0., 0.).w_full().h_full();
        if !s.capture.pending() && s.window_ready() {
            marker = marker.child(el().key("page-ready").w_full().h_full());
        }
        frame = frame.child(marker);
    }
    if let Some(route) = tab.session.internal_page() {
        return frame.child(settings::page(s, index, t, route));
    }
    if tab.paint_failed {
        return frame.center().child(label(
            "Page exceeds the software renderer’s size limit.",
            14.,
            500.,
            t.muted,
        ));
    }
    let mut content = el()
        .key("page-input")
        .w_full()
        .h_full()
        .hit()
        .pointer_buttons([
            PointerButton::Secondary,
            PointerButton::Middle,
            PointerButton::Back,
            PointerButton::Forward,
        ])
        .on_drag(move |b: &mut Browser, d, tx| b.drag(id, d, tx))
        .on_pointer_move_local(move |b: &mut Browser, e, tx| b.moved(id, e, tx))
        .on_hover_change(move |b: &mut Browser, inside, _| b.hover(id, inside))
        .on_wheel(move |b: &mut Browser, e, _| b.wheel(id, e));
    if tab.pixels.ready() {
        content = tab
            .pixels
            .present(content, id, tab.live.as_ref(), s.gpu.get());
    }
    frame = frame.child(content);
    if !active {
        return frame;
    }
    if let Some(picker) = boosts::picker(s, t) {
        frame = frame.child(picker);
    }
    if let Some(bar) = find::bar(s, t, tab.viewport.0) {
        frame = frame.child(bar);
    }
    if !s.editing
        && s.window_active
        && !s.text_focused()
        && !s.basic_interaction_blocked()
        && !s.switcher_open()
        && let Some(rect) = tab.surface.ime_rect
    {
        frame = frame.child(
            el().absolute(rect.x, rect.y)
                .size(rect.width.max(1.), rect.height.max(1.))
                .ime_cursor(),
        );
    }
    frame
}
