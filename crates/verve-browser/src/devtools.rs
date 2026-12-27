//! Embedded bottom-docked DevTools Console panel (`Ctrl+Shift+I` / `F12`).
//!
//! Combines Chrome-style interactive JS evaluation, live `[BROWSER]` vs `[PAGE]` attribution
//! call stacks from [`crate::diag`], and `:cmd` browser CLI controls from [`crate::ctl`] inside
//! the browser window. Compiled out completely when `--no-default-features` disables `devtools`.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, ScrollHandle,
    Window, div, px, rgb,
};

use crate::address_bar::UrlEditor;
use crate::diag::DiagEntry;
use crate::ui::icons::{ChromeIcon, render_hover_icon};

use crate::shell::console::LogStyle;
pub use crate::shell::console::{ConsoleFilter, ConsoleState, PANEL_HEIGHT};

/// Live GPUI state owned by `BrowserWindow` for the embedded DevTools console panel.
pub struct DevToolsPanel {
    pub state: ConsoleState,
    pub focus: FocusHandle,
    pub scroll: ScrollHandle,
}

impl DevToolsPanel {
    pub fn new(focus: FocusHandle) -> Self {
        Self {
            state: ConsoleState::default(),
            focus,
            scroll: ScrollHandle::new(),
        }
    }
}

/// Parameterless callback invoked by DevTools header/input controls.
pub type DevToolsCallback<V> = Box<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;
/// Callback invoked when the user clicks a filter tab.
pub type DevToolsFilterCallback<V> =
    Box<dyn Fn(&mut V, ConsoleFilter, &mut Window, &mut Context<V>)>;
/// Callback invoked when the user clicks a quick CLI button (`:mem`, `:tabs`).
pub type DevToolsQuickCmdCallback<V> =
    Box<dyn Fn(&mut V, &'static str, &mut Window, &mut Context<V>)>;
/// Callback invoked on keydown inside the console input prompt.
pub type DevToolsKeyCallback<V> = Box<dyn Fn(&mut V, &KeyDownEvent, &mut Window, &mut Context<V>)>;

/// Callbacks wired from `BrowserWindow` into [`render_panel`].
pub struct DevToolsActions<V: 'static> {
    pub on_filter: DevToolsFilterCallback<V>,
    pub on_clear: DevToolsCallback<V>,
    pub on_quick_cmd: DevToolsQuickCmdCallback<V>,
    pub on_close: DevToolsCallback<V>,
    pub on_focus_input: DevToolsCallback<V>,
    pub on_key: DevToolsKeyCallback<V>,
}

/// Renders the bottom-docked DevTools console panel (`PANEL_HEIGHT` tall).
pub fn render_panel<V: 'static>(
    panel: &DevToolsPanel,
    entries: &[DiagEntry],
    browser_count: usize,
    page_count: usize,
    actions: DevToolsActions<V>,
    window: &Window,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let header = render_header(
        panel.state.filter,
        browser_count,
        page_count,
        actions.on_filter,
        actions.on_quick_cmd,
        actions.on_clear,
        actions.on_close,
        cx,
    );
    let logs = render_log_list(panel.state.filter, entries, &panel.scroll);
    let prompt = render_prompt_bar(
        &panel.state.input,
        &panel.focus,
        window,
        actions.on_focus_input,
        actions.on_key,
        cx,
    );

    div()
        .id("devtools-panel")
        .h(px(PANEL_HEIGHT))
        .w_full()
        .flex()
        .flex_col()
        .bg(rgb(0x0014_171d))
        .border_t_1()
        .border_color(rgb(0x0032_3846))
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .child(header)
        .child(logs)
        .child(prompt)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_header<V: 'static>(
    active_filter: ConsoleFilter,
    browser_count: usize,
    page_count: usize,
    on_filter: DevToolsFilterCallback<V>,
    on_quick_cmd: DevToolsQuickCmdCallback<V>,
    on_clear: DevToolsCallback<V>,
    on_close: DevToolsCallback<V>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let on_quick = Rc::new(on_quick_cmd);
    let mem_cb = Rc::clone(&on_quick);
    let tabs_cb = Rc::clone(&on_quick);

    let bar = div()
        .id("devtools-header")
        .h(px(30.))
        .w_full()
        .px(px(10.))
        .bg(rgb(0x001e_222a))
        .border_b_1()
        .border_color(rgb(0x002a_303c))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .text_xs()
        .child(
            div()
                .pr(px(6.))
                .text_color(rgb(0x00e2_e8f0))
                .child("Verve Console"),
        );

    let bar = append_filter_buttons(bar, active_filter, on_filter, cx);
    bar.child(div().flex_1())
        .child(render_verdict_badge(
            0x003b_1d24,
            0x00f9_7583,
            format!("BROWSER: {browser_count}"),
        ))
        .child(render_verdict_badge(
            0x003b_2d18,
            0x00ff_ab70,
            format!("PAGE: {page_count}"),
        ))
        .child(header_action_btn(
            "devtools-btn-mem",
            "Mem",
            move |this, window, cx| mem_cb(this, ":mem", window, cx),
            cx,
        ))
        .child(header_action_btn(
            "devtools-btn-tabs",
            "Tabs",
            move |this, window, cx| tabs_cb(this, ":tabs", window, cx),
            cx,
        ))
        .child(header_action_btn(
            "devtools-btn-clear",
            "Clear",
            move |this, window, cx| on_clear(this, window, cx),
            cx,
        ))
        .child(header_close_btn(on_close, cx))
}

fn header_close_btn<V: 'static>(
    on_close: DevToolsCallback<V>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("devtools-btn-close")
        .group("devtools-btn-close")
        .w(px(22.))
        .h(px(22.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(0x0033_4155)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_close(this, window, cx);
        }))
        .child(render_hover_icon(
            ChromeIcon::TabClose,
            12.,
            0x00cb_d5e1,
            "devtools-btn-close",
            0x00ff_ffff,
        ))
}

fn append_filter_buttons<V: 'static>(
    mut bar: gpui::Stateful<gpui::Div>,
    active_filter: ConsoleFilter,
    on_filter: DevToolsFilterCallback<V>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let on_filter = Rc::new(on_filter);
    for (idx, filter) in ConsoleFilter::ALL.into_iter().enumerate() {
        let cb = Rc::clone(&on_filter);
        let selected = filter == active_filter;
        let bg = if selected { 0x0033_4155 } else { 0x001e_222a };
        let fg = if selected { 0x00f8_fafc } else { 0x0094_a3b8 };
        bar = bar.child(
            div()
                .id(("devtools-filter", idx))
                .px(px(8.))
                .py(px(2.))
                .rounded(px(4.))
                .bg(rgb(bg))
                .text_color(rgb(fg))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(0x002d_3748)).text_color(rgb(0x00f8_fafc)))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cb(this, filter, window, cx);
                }))
                .child(filter.label()),
        );
    }
    bar
}

fn render_verdict_badge(bg: u32, fg: u32, label: String) -> gpui::Div {
    div()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .child(label)
}

fn header_action_btn<V: 'static>(
    id: &'static str,
    label: &'static str,
    action: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(px(7.))
        .py(px(2.))
        .rounded(px(4.))
        .text_color(rgb(0x00cb_d5e1))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(0x0033_4155)).text_color(rgb(0x00ff_ffff)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            action(this, window, cx);
        }))
        .child(label)
}

fn render_log_list(
    filter: ConsoleFilter,
    entries: &[DiagEntry],
    scroll: &ScrollHandle,
) -> gpui::Stateful<gpui::Div> {
    let mut list = div()
        .id("devtools-log-list")
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .px(px(10.))
        .py(px(6.))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .flex()
        .flex_col()
        .gap(px(3.))
        .text_xs();

    let mut shown = 0usize;
    for entry in entries.iter().filter(|e| filter.matches(e)) {
        shown += 1;
        list = list.child(render_log_row(entry));
    }

    if shown == 0 {
        list = list.child(
            div()
                .py(px(8.))
                .text_color(rgb(0x0064_748b))
                .child("Type JS to evaluate in the active tab, or prefix with ':' for browser CLI (:tabs, :mem, :open <url>, :discard, :help)."),
        );
    }
    list
}

fn render_log_row(entry: &DiagEntry) -> gpui::Div {
    let LogStyle {
        badge_bg,
        badge_fg,
        msg_fg,
        meta,
    } = LogStyle::for_entry(entry);
    let mut row = div()
        .w_full()
        .py(px(2.))
        .border_b_1()
        .border_color(rgb(0x001e_242e))
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(6.))
                .child(
                    div()
                        .px(px(5.))
                        .rounded(px(3.))
                        .bg(rgb(badge_bg))
                        .text_color(rgb(badge_fg))
                        .whitespace_nowrap()
                        .child(entry.verdict.as_str()),
                )
                .child(
                    div()
                        .text_color(rgb(0x0064_748b))
                        .whitespace_nowrap()
                        .child(meta),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_color(rgb(msg_fg))
                        .child(entry.message.clone()),
                ),
        );

    for frame in &entry.stack {
        row = row.child(
            div()
                .pl(px(24.))
                .text_color(rgb(0x008b_949e))
                .child(format!("at {frame}")),
        );
    }
    row
}

fn render_prompt_bar<V: 'static>(
    editor: &UrlEditor,
    focus: &FocusHandle,
    window: &Window,
    on_focus_input: DevToolsCallback<V>,
    on_key: DevToolsKeyCallback<V>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let focused = focus.is_focused(window);
    let border_col = if focused { 0x0038_8bfd } else { 0x002a_303c };
    let content = render_prompt_content(editor, focused);

    div()
        .id("devtools-prompt")
        .h(px(32.))
        .w_full()
        .px(px(10.))
        .bg(rgb(0x001a_1e26))
        .border_t_1()
        .border_color(rgb(border_col))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .cursor_text()
        .track_focus(focus)
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_focus_input(this, window, cx);
        }))
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            on_key(this, event, window, cx);
        }))
        .child(div().text_sm().text_color(rgb(0x0079_c0ff)).child(">"))
        .child(content)
}

fn render_prompt_content(editor: &UrlEditor, focused: bool) -> gpui::Div {
    let container = div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_center()
        .whitespace_nowrap()
        .overflow_hidden()
        .text_xs();

    if editor.text().is_empty() {
        return if focused {
            container
                .child(div().w(px(1.5)).h(px(14.)).bg(rgb(0x0079_c0ff)))
                .child(
                    div()
                        .pl(px(3.))
                        .text_color(rgb(0x0064_748b))
                        .child("JS expression or :tabs / :mem / :open <url> / :discard / :help"),
                )
        } else {
            container
                .text_color(rgb(0x0064_748b))
                .child("JS expression or :tabs / :mem / :open <url> / :discard / :help")
        };
    }

    if focused && editor.is_selected_all() {
        return container.child(
            div()
                .px(px(2.))
                .rounded(px(2.))
                .bg(rgb(0x0026_4f78))
                .text_color(rgb(0x00f8_fafc))
                .child(editor.text().to_owned()),
        );
    }

    if focused {
        let (before, after) = editor.split_at_caret();
        return container
            .text_color(rgb(0x00e2_e8f0))
            .child(before.to_owned())
            .child(div().w(px(1.5)).h(px(14.)).bg(rgb(0x0079_c0ff)))
            .child(after.to_owned());
    }

    container
        .text_color(rgb(0x00cb_d5e1))
        .child(editor.text().to_owned())
}
