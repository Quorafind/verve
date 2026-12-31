use rune::{Color, El, el, row};
use verve_browser::address_bar::{AddressContent, AddressStyle as Style};
use verve_browser::shell::components::Component;
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::{browser::Browser, icons::icon, view::label};

pub(super) fn address(s: &Browser, t: Theme) -> El {
    let style = Style::new(s.current().session.url(), s.editing, t);
    let field = row()
        .key("address")
        .role("textbox")
        .label(Style::PLACEHOLDER)
        .h(Style::HEIGHT)
        .grow(1.)
        .shrink()
        .min_w(0.)
        .center_y()
        .px(Style::PADDING)
        .gap(Style::GAP)
        .radius(Style::RADIUS)
        .fill(Color::srgb(style.background))
        .border(1., Color::srgb(style.border))
        .on_press(Browser::focus_address)
        .on_secondary_press(|s: &mut Browser, p, _| {
            s.open_layout_menu(Some(Component::Address), (p.x, p.y));
        })
        .child(icon(
            style.icon,
            Style::ICON_SIZE,
            Color::srgb(style.icon_color),
        ));

    let mut content = row().min_w(0.).shrink().center_y();
    let caret = el()
        .size(Style::CARET_WIDTH, Style::CARET_HEIGHT)
        .ime_cursor();
    let text = |value: &str, color| label(value, Style::TEXT_SIZE, 400., color);
    match s.address.content(s.editing, &s.preedit) {
        AddressContent::Placeholder => {
            if s.editing {
                content = content.child(caret.fill(Color::srgb(t.accent))).gap(2.);
            }
            content = content.child(text(Style::PLACEHOLDER, t.muted));
        }
        AddressContent::Text(value) => content = content.child(text(value, t.text)),
        AddressContent::Selected(value) => {
            content = content
                .child(
                    text(value, t.page)
                        .px(2.)
                        .radius(3.)
                        .fill(Color::srgb(t.accent)),
                )
                .child(caret);
        }
        AddressContent::Editing {
            before,
            preedit,
            after,
        } => {
            if !before.is_empty() {
                content = content.child(text(before, t.text).truncate_head());
            }
            if !preedit.is_empty() {
                content = content.child(text(preedit, t.accent).truncate_head());
            }
            content = content.child(caret.fill(Color::srgb(t.accent)));
            if preedit.is_empty() && !s.address.completion().is_empty() {
                content = content.child(
                    text(s.address.completion(), t.page)
                        .key("address-completion")
                        .fill(Color::srgb(t.accent)),
                );
            }
            if !after.is_empty() {
                content = content.child(text(after, t.text));
            }
        }
    }
    let mut field = field.child(content);
    if !s.editing
        && !s.workspace.reduce_motion
        && s.current().session.is_loading()
        && !s.component_visible(Component::Navigation)
    {
        field = field.child(
            super::icons::logo(
                verve_browser::shell::brand::Logo::Loading,
                t.brand(),
                s.loader.frame,
                17.,
            )
            .key("verve-loader"),
        );
    }
    field
}
