//! 主题面板只修改预览副本，保存时由宿主一次提交到打开面板的空间。
use super::{Browser, MenuKey, SidebarMenu, Theme, icon, label};
use crate::rune_ui::glass;
use rune::{Color, Drag, El, Phase, col, el, row};
use verve_browser::shell::{icons::ChromeIcon as Icon, sidebar::Slider};
use verve_browser::workspace::SpaceColor;

pub(super) fn content(s: &Browser, t: Theme, menu: &SidebarMenu, width: f32) -> El {
    let inner = (width - 32.).max(20.);
    col()
        .w_full()
        .padding(16.)
        .gap(6.)
        .child(header(s, t))
        .child(palette(s, t, menu))
        .child(preview(t, menu))
        .child(slider(menu, Slider::Intensity, t, inner))
        .child(slider(menu, Slider::Grain, t, inner))
        .child(buttons(s, t))
}

fn header(s: &Browser, t: Theme) -> El {
    let close = el()
        .key("theme-close")
        .role("button")
        .label("Cancel")
        .size(24., 24.)
        .radius(7.)
        .center()
        .hover(Color::srgb(t.tab_hover))
        .child(icon(Icon::TabClose, 15., Color::srgb(t.muted)))
        .on_press(Browser::close_sidebar_menu);
    row()
        .w_full()
        .h(26.)
        .gap(6.)
        .center_y()
        .child(icon(Icon::Palette, 16., Color::srgb(t.accent)))
        .child(
            label(&s.workspace.current().name, 14., 610., t.text)
                .grow(1.)
                .min_w(0.)
                .shrink(),
        )
        .child(crate::rune_ui::view::button(
            t,
            "theme",
            "Toggle dark appearance",
            if s.dark.get() { Icon::Sun } else { Icon::Moon },
            true,
            Browser::toggle_dark,
        ))
        .child(close)
}

fn palette(s: &Browser, t: Theme, menu: &SidebarMenu) -> El {
    let mut palette = row().key("theme-palette").w_full().h(34.).center_y();
    for color in SpaceColor::ALL {
        let mut swatch = el()
            .key(format!("theme-color-{}", color.name()))
            .role("button")
            .label(color.name())
            .help(color.name())
            .size(30., 30.)
            .radius(15.)
            .center()
            .child(
                el().size(22., 22.)
                    .radius(11.)
                    .fill(Color::srgb(color.accent(s.dark.get()))),
            )
            .hover(Color::srgb(t.tab_hover))
            .on_press(move |b: &mut Browser| {
                if let Some(m) = &mut b.sidebar_menu {
                    m.color = color;
                    m.selected = 0;
                }
            });
        if color == menu.color {
            swatch = swatch.border(
                if menu.selected == 0 { 2. } else { 1. },
                Color::srgb(t.accent),
            );
        }
        palette = palette.child(el().w(0.).grow(1.).center().child(swatch));
    }
    palette
}

fn preview(t: Theme, menu: &SidebarMenu) -> El {
    row()
        .key("theme-preview")
        .w_full()
        .h(56.)
        .radius(10.)
        .clip_rounded(10.)
        .center()
        .child(glass::tint(t.glass, false))
        .child(glass::grain(t.glass).absolute(0., 0.).w_full().h_full())
        .child(
            row()
                .px(12.)
                .h(31.)
                .center_y()
                .radius(8.)
                .gap(7.)
                .shadow(1., 4., Color::BLACK.alpha(0.10))
                .fill(Color::srgb(t.tab_active))
                .child(icon(Icon::Sparkles, 15., Color::srgb(t.accent)))
                .child(label(menu.color.name(), 13., 550., t.text)),
        )
}

fn buttons(s: &Browser, t: Theme) -> El {
    row()
        .w_full()
        .h(30.)
        .center_y()
        .child(
            el().key("theme-reset")
                .role("button")
                .label("Reset")
                .center()
                .h(30.)
                .px(10.)
                .radius(8.)
                .hover(Color::srgb(t.tab_hover))
                .child(label("Reset", 13., 500., t.muted))
                .on_press(|b: &mut Browser| {
                    if let Some(m) = &mut b.sidebar_menu {
                        m.reset_theme();
                    }
                }),
        )
        .child(el().grow(1.))
        .child(
            el().key("theme-done")
                .role("button")
                .label("Done")
                .center()
                .h(30.)
                .px(17.)
                .radius(8.)
                .fill(Color::srgb(t.accent))
                .hover(Color::srgb(t.accent).alpha(0.87))
                .child(label(
                    "Done",
                    13.,
                    570.,
                    if s.dark.get() { 0x12131a } else { 0xffffff },
                ))
                .on_press(|b: &mut Browser| b.choose_sidebar_item(MenuKey::Commit)),
        )
}

fn slider(menu: &SidebarMenu, slider: Slider, t: Theme, width: f32) -> El {
    let (key, title) = match slider {
        Slider::Intensity => ("theme-intensity", "Intensity"),
        Slider::Grain => ("theme-grain", "Grain"),
    };
    let value = slider.value(menu.glass);
    let side = 7.;
    let filled = (width - 2. * side) * f32::from(value) / 100.;
    let thumb = el()
        .absolute(filled, 3.)
        .size(14., 14.)
        .radius(7.)
        .shadow(1., 3., Color::BLACK.alpha(0.16))
        .border(
            1.,
            Color::srgb(if menu.selected == slider.index() {
                t.accent
            } else {
                t.border
            }),
        )
        .fill(Color::srgb(t.tab_active));
    let track = el()
        .key(key)
        .role("slider")
        .label(format!("{title} {value}%"))
        .w_full()
        .h(20.)
        .hit()
        .child(
            el().absolute(side, 8.)
                .size(width - 2. * side, 4.)
                .radius(2.)
                .fill(Color::srgb(t.muted).alpha(0.2)),
        )
        .child(
            el().absolute(side, 8.)
                .size(filled, 4.)
                .radius(2.)
                .fill(Color::srgb(t.accent)),
        )
        .child(thumb)
        .on_drag(move |b: &mut Browser, event: &mut Drag, _| {
            let Some(m) = b.sidebar_menu.as_mut() else {
                return;
            };
            if event.phase == Phase::Down {
                event.data = f32::from(slider.value(m.glass)) / 100.;
            }
            let value = if event.cancelled() {
                event.data
            } else {
                (event.x - side) / (event.w - 2. * side).max(1.)
            };
            m.set_slider(slider, value);
        });
    col()
        .w_full()
        .h(36.)
        .child(
            row()
                .w_full()
                .h(16.)
                .center_y()
                .child(label(title, 12., 500., t.text).grow(1.))
                .child(label(format!("{value}%"), 11.5, 500., t.muted)),
        )
        .child(track)
}
