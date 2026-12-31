use gpui::prelude::*;
use gpui::{Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, Window, div, px, rgb};

use crate::address_bar::{AddressStyle as Style, UrlEditor};
use crate::shell::components::Component;
use crate::ui::components::{LayoutHost, context};
use crate::ui::icons::render_icon;
use crate::ui::line_input::{self, LineHost, LineStyle};
use crate::ui::theme::BrowserTheme;

/// 地址栏中正在编辑的一行。
#[derive(Clone, Copy)]
pub struct Address;

/// `badge` 显示在地址右侧，编辑时隐藏。
/// `on_focus` 在没有焦点的地址栏被点击时调用，之后的点击用于移动光标。
#[allow(clippy::too_many_arguments)]
pub fn render<V: LineHost<Address> + LayoutHost>(
    editor: &UrlEditor,
    active_url: &str,
    show_loader: bool,
    focus: &FocusHandle,
    window: &Window,
    theme: BrowserTheme,
    badge: Option<gpui::AnyElement>,
    on_focus: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    on_key: impl Fn(&mut V, &KeyDownEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let focused = focus.is_focused(window);
    let style = Style::new(active_url, focused, theme);
    let field = context(div().id("address-bar"), Some(Component::Address), cx)
        .role(gpui::Role::TextInput)
        .aria_label(Style::PLACEHOLDER)
        .aria_value(editor.preview().unwrap_or_default().to_owned())
        .flex_1()
        .min_w(px(0.))
        .h(px(Style::HEIGHT))
        .px(px(Style::PADDING))
        .rounded(px(Style::RADIUS))
        .bg(rgb(style.background))
        .border_1()
        .border_color(rgb(style.border))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Style::GAP))
        .overflow_hidden()
        .cursor_text()
        .track_focus(focus)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, _: &MouseDownEvent, window, cx| {
                if !focused {
                    on_focus(view, window, cx);
                }
                window.prevent_default();
                cx.stop_propagation();
            }),
        )
        .on_key_down(cx.listener(on_key))
        .child(render_icon(style.icon, Style::ICON_SIZE, style.icon_color))
        .text_size(px(Style::TEXT_SIZE));
    if focused {
        let style = LineStyle {
            size: Style::TEXT_SIZE,
            height: Style::CARET_HEIGHT + 2.,
            text: theme.text,
            muted: theme.muted,
            accent: theme.accent,
            placeholder: Style::PLACEHOLDER.into(),
        };
        return field
            .child(line_input::render(
                "address-input",
                Address,
                focus,
                style,
                cx,
            ))
            .into_any_element();
    }
    let (text, color) = match editor.preview() {
        Some(text) => (text.to_owned(), theme.text),
        None => (Style::PLACEHOLDER.to_owned(), theme.muted),
    };
    field
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_color(rgb(color))
                .child(text),
        )
        .children(badge)
        .when(show_loader, |bar| {
            bar.child(crate::ui::icons::logo(
                crate::shell::brand::Logo::Loading,
                theme.brand(),
                17.,
            ))
        })
        .into_any_element()
}
