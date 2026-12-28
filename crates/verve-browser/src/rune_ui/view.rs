//! Rune 只负责把浏览器模型映射到窗口控件。页面内容来自 Verve 的显示清单。

use rune::{Color, Cx, El, PointerButton, TextStyle, col, el, row, text};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::{FRAME_PAD, FRAME_RADIUS, TitlebarStyle as Bar};
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::{
    boosts, browser::Browser, icons::icon, journal, little, menu, panes, prompt, select, settings,
    sidebar, sidebar_layout, switcher, titlebar,
};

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
    let ink = Color::srgb(if enabled && img != Icon::Sidebar {
        t.text
    } else {
        t.muted
    });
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
    // CPU 快速启动、设备切换都会使 Rune 重新求值。下一次 poll 重建可见页面。
    let gpu = !s.cpu_only && cx.renderer_kind().is_gpu();
    if s.gpu.replace(gpu) != gpu {
        (s.wake)();
    }
    let t = Theme::new(s.dark).tinted(s.workspace.current().color, s.dark);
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
    for overlay in [
        panes::peek(s, t, size),
        sidebar_layout::floating(s, t, cx.chrome_insets().leading),
        journal::overlay(s, t, size),
        boosts::overlay(s, t, size),
        prompt::overlay(s, t, size),
        switcher::overlay(s, t, size),
        select::overlay(s, t),
        menu::overlay(s, t, size),
    ]
    .into_iter()
    .flatten()
    {
        root = root.child(overlay);
    }
    if let Some((message, _)) = &s.message {
        let width = (size.0 - 32.).clamp(1., 480.);
        let bottom = if s.snapshot_open() {
            size.1 * 0.04 + 100.
        } else {
            66.
        };
        root = root.child(
            row()
                .key("toast")
                .absolute((size.0 - width) / 2., (size.1 - bottom).max(0.))
                .size(width, 38.)
                .center()
                .radius(12.)
                .px(12.)
                .fill(Color::srgb(t.text).alpha(0.93))
                .child(label(message, 13., 510., t.page).min_w(0.).shrink()),
        );
    }
    root
}

fn desktop(s: &Browser, cx: &mut Cx<Browser>, t: Theme) -> El {
    cx.caption_color(Color::srgb(t.muted));
    let insets = cx.chrome_insets();
    let mut root = row()
        .key("desktop")
        .w_full()
        .h_full()
        .fill(Color::srgb(t.chrome));
    let layout = s.window_layout();
    if layout.sidebar.is_some() {
        root = root
            .child(sidebar::sidebar(s, t, insets.leading))
            .child(sidebar_layout::grip(t));
    }
    let (w, h) = layout.content_size(cx.window_size());
    let (width, height) = (w + 2., h + 2.);
    let frame = col()
        .key("page-frame")
        .size(width, height)
        .padding(1.)
        .radius(FRAME_RADIUS)
        .border(1., Color::srgb(t.border))
        .fill(Color::srgb(t.page))
        .shadow(2., 6., Color::BLACK.alpha(0.07))
        .child(panes::pages(s, t, cx.window_size(), (w, h), cx.env().scale));
    let content = col()
        .key("browser-content")
        .h_full()
        .pl(if layout.sidebar.is_some() {
            0.
        } else {
            FRAME_PAD
        })
        .pr(FRAME_PAD)
        .child(titlebar::top(s, t, width, insets.leading, insets.trailing))
        .child(frame);
    #[cfg(feature = "devtools")]
    let content = if let Some(panel) = super::console::panel(s) {
        content.child(panel)
    } else {
        content
    };
    root.child(content)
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
    if !s.editing
        && s.window_active
        && !s.console_focused()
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
