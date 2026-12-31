use rune::{Color, El, row};
use verve_browser::address_bar::AddressStyle as Style;
use verve_browser::shell::commands::Action;
use verve_browser::shell::components::Component;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::zoom::Step;

use super::{
    browser::Browser,
    icons::icon,
    line::{self, Line, Look},
    view::label,
};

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
        .on_secondary_press(|s: &mut Browser, p, _| {
            s.open_layout_menu(Some(Component::Address), (p.x, p.y));
        })
        .a11y_value(s.address.preview().unwrap_or_default().to_owned())
        .child(icon(
            style.icon,
            Style::ICON_SIZE,
            Color::srgb(style.icon_color),
        ));

    let mut field = field.child(address_content(s, t));
    let zoom = s.current().session.zoom();
    if !s.editing && zoom != 100 {
        let badge = row()
            .key("page-zoom")
            .label("Reset page zoom")
            .px(6.)
            .radius(6.)
            .on_press(|b: &mut Browser| b.command(Action::Zoom(Step::Reset)));
        field = field.child(badge.child(label(format!("{zoom}%"), 11., 400., t.muted)));
    }
    // 编辑时的点击用于移动光标。
    if !s.editing {
        field = field.on_press(Browser::focus_address);
    }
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

fn address_content(s: &Browser, t: Theme) -> El {
    if s.editing {
        let look = Look {
            size: Style::TEXT_SIZE,
            height: Style::CARET_HEIGHT,
            text: t.text,
            muted: t.muted,
            accent: t.accent,
            focused: true,
        };
        let field = line::field(s.address.line(), Line::Address, &look, Style::PLACEHOLDER);
        if s.address.completion().is_empty() {
            field
        } else {
            field.child(
                label(s.address.completion(), Style::TEXT_SIZE, 400., t.page)
                    .key("address-completion")
                    .fill(Color::srgb(t.accent)),
            )
        }
    } else {
        let (text, color) = match s.address.preview() {
            Some(text) => (text, t.text),
            None => (Style::PLACEHOLDER, t.muted),
        };
        label(text, Style::TEXT_SIZE, 400., color)
            .min_w(0.)
            .shrink()
    }
}
