use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, ElementInputHandler, EntityInputHandler, FocusHandle, KeyDownEvent,
    MouseButton, MouseDownEvent, Window, canvas, div, px, rgb,
};

use crate::address_bar::{AddressContent, AddressStyle as Style, UrlEditor};
use crate::shell::components::Component;
use crate::ui::components::{LayoutHost, context};
use crate::ui::icons::render_icon;
use crate::ui::theme::BrowserTheme;

#[allow(clippy::too_many_arguments)]
pub fn render<V: LayoutHost + EntityInputHandler>(
    editor: &UrlEditor,
    active_url: &str,
    show_loader: bool,
    focus: &FocusHandle,
    window: &Window,
    theme: BrowserTheme,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    on_key: impl Fn(&mut V, &KeyDownEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let focused = focus.is_focused(window);
    let style = Style::new(active_url, focused, theme);
    context(div().id("address-bar"), Some(Component::Address), cx)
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
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(on_click))
        .on_key_down(cx.listener(on_key))
        .child(render_icon(style.icon, Style::ICON_SIZE, style.icon_color))
        .child(render_url_content(editor, focused, theme))
        .when(focused, |bar| {
            let entity = cx.entity();
            let focus = focus.clone();
            bar.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .size_full(),
            )
        })
        .when(show_loader && !focused, |bar| {
            bar.child(crate::ui::icons::logo(
                crate::shell::brand::Logo::Loading,
                theme.brand(),
                17.,
            ))
        })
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
        .text_size(px(Style::TEXT_SIZE));
    let caret = div()
        .w(px(Style::CARET_WIDTH))
        .h(px(Style::CARET_HEIGHT))
        .flex_shrink_0()
        .bg(rgb(theme.accent));
    match editor.content(focused, "") {
        AddressContent::Placeholder => container.when(focused, |c| c.child(caret)).child(
            div()
                .when(focused, |d| d.pl(px(2.)))
                .text_color(rgb(theme.muted))
                .child(Style::PLACEHOLDER),
        ),
        AddressContent::Text(value) => container
            .text_color(rgb(theme.text))
            .child(value.to_owned()),
        AddressContent::Selected(value) => container.child(
            div()
                .px(px(2.))
                .rounded(px(3.))
                .bg(rgb(theme.accent))
                .text_color(rgb(theme.page))
                .child(value.to_owned()),
        ),
        AddressContent::Editing { before, after, .. } => container
            .text_color(rgb(theme.text))
            .child(
                div()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .text_ellipsis_start()
                    .child(before.to_owned()),
            )
            .child(caret)
            .when(!editor.completion().is_empty(), |row| {
                row.child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .bg(rgb(theme.accent))
                        .text_color(rgb(theme.page))
                        .child(editor.completion().to_owned()),
                )
            })
            .child(div().min_w(px(0.)).truncate().child(after.to_owned())),
    }
}
