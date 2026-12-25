use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, Window, div, px,
    rgb,
};

use crate::address_bar::UrlEditor;
use crate::ui::icons::{ChromeIcon, render_icon};
use crate::ui::theme::BrowserTheme;

#[allow(clippy::too_many_arguments)]
pub fn render<V: 'static>(
    editor: &UrlEditor,
    active_url: &str,
    focus: &FocusHandle,
    window: &Window,
    theme: BrowserTheme,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    on_key: impl Fn(&mut V, &KeyDownEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let focused = focus.is_focused(window);
    let (scheme_icon, scheme_color) = scheme_indicator(active_url, theme);
    let border = if focused { theme.accent } else { theme.border };
    let bg = if focused {
        theme.address_focus
    } else {
        theme.address
    };

    div()
        .id("address-bar")
        .flex_1()
        .min_w(px(0.))
        .h(px(30.))
        .px(px(10.))
        .rounded(px(10.))
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(border))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .overflow_hidden()
        .cursor_text()
        .track_focus(focus)
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(on_click))
        .on_key_down(cx.listener(on_key))
        .child(render_icon(scheme_icon, 14., scheme_color))
        .child(render_url_content(editor, focused, theme))
        .into_any_element()
}

fn render_url_content(editor: &UrlEditor, focused: bool, theme: BrowserTheme) -> gpui::Div {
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
                .child(div().w(px(1.5)).h(px(14.)).bg(rgb(theme.accent)))
                .child(
                    div()
                        .pl(px(2.))
                        .text_color(rgb(theme.muted))
                        .child("Search or enter URL…"),
                )
        } else {
            container
                .text_color(rgb(theme.muted))
                .child("Search or enter URL…")
        };
    }

    if focused && editor.is_selected_all() {
        return container.child(
            div()
                .px(px(2.))
                .rounded(px(3.))
                .bg(rgb(theme.accent))
                .text_color(rgb(theme.page))
                .child(editor.text().to_owned()),
        );
    }

    if focused {
        let (before, after) = editor.split_at_caret();
        return container
            .text_color(rgb(theme.text))
            .child(before.to_owned())
            .child(div().w(px(1.5)).h(px(14.)).bg(rgb(theme.accent)))
            .child(after.to_owned());
    }

    container
        .text_color(rgb(theme.text))
        .child(editor.text().to_owned())
}

fn scheme_indicator(url: &str, theme: BrowserTheme) -> (ChromeIcon, u32) {
    if url.starts_with("https://") {
        (ChromeIcon::Lock, theme.positive)
    } else if url.starts_with("http://") {
        (ChromeIcon::Globe, 0x00d9_9b43)
    } else {
        (ChromeIcon::Sparkles, theme.accent)
    }
}
