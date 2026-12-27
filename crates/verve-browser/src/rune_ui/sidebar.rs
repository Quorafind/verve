//! Rune 的导航栏与工作空间入口。三层列表和拖放区域由共享模型决定。
mod drag;
mod rows;

use std::rc::Rc;

use super::{
    address::address,
    browser::Browser,
    icons::icon,
    titlebar,
    view::{button, label},
};
use rune::{Color, El, GrowthSpec, ScrollSpec, col, el, row};
use verve_browser::address_bar::AddressStyle;
use verve_browser::shell::{
    commands::{Action, Mode, Name, Section as Settings},
    icons::ChromeIcon as Icon,
    layout::TitlebarStyle as Bar,
    sidebar::{Row, Section},
    tabs::TabInfo,
    theme::BrowserTheme as Theme,
};
use verve_browser::workspace::Tier;

pub(super) use drag::{Sidebar, dragged_tab};

pub(super) fn sidebar(s: &Browser, t: Theme, leading: f32) -> El {
    let mut field = row().w_full().center_y().child(address(s, t));
    if s.current().session.is_loading() {
        field = field.child(
            el().absolute(8., AddressStyle::HEIGHT - 2.)
                .size(s.workspace.sidebar_width - 2. * Bar::PADDING - 16., 2.)
                .radius(1.)
                .fill(Color::srgb(t.accent)),
        );
    }
    let create = row()
        .key("new-tab")
        .role("button")
        .label("New tab")
        .w_full()
        .h(32.)
        .px(9.)
        .gap(8.)
        .center_y()
        .radius(8.)
        .hover(Color::srgb(t.tab_hover))
        .on_press(|b: &mut Browser| b.command(Action::Mode(Mode::Search)))
        .child(icon(Icon::Plus, 17., Color::srgb(t.muted)))
        .child(label("New tab", 13., 500., t.text).grow(1.))
        .child(label(
            if cfg!(target_os = "macos") {
                "⌘ T"
            } else {
                "Ctrl T"
            },
            11.,
            450.,
            t.muted,
        ));
    col()
        .key("workspace-sidebar")
        .w(s.workspace.sidebar_width)
        .h_full()
        .fill(Color::srgb(t.chrome))
        .child(titlebar::sidebar_header(s, t, leading))
        .child(
            col()
                .w_full()
                .pt(4.)
                .px(Bar::PADDING)
                .gap(6.)
                .child(field)
                .child(create),
        )
        .child(list(s, t))
        .child(space_bar(s, t))
}

// Rune 在选中行的键变化时滚动。更换层级或文件夹应跟随标签，同组内拖排保持锚点。
fn tab_row_key(id: u64, tier: Tier) -> String {
    match tier {
        Tier::Pinned(Some(folder)) => format!("folder-{folder}-row-{id}"),
        Tier::Pinned(None) => format!("pinned-row-{id}"),
        _ => format!("row-{id}"),
    }
}

fn row_key(s: &Browser, item: Row) -> String {
    match item {
        Row::Header(section, _) => format!("section-{section:?}"),
        Row::Apps(i, _) => format!("apps-{}", s.workspace.favorites[i].id),
        Row::Folder(i, _) => format!("group-{}", s.workspace.current().folders[i].id),
        Row::Tab(i) => {
            let tab = s.tabs[i].meta();
            tab_row_key(tab.id, tab.tier)
        }
    }
}

fn list(s: &Browser, t: Theme) -> El {
    let model = s.model();
    // 只为视口附近的标签创建控件。滚动定位键落在整行，支持折叠目录和紧凑收藏。
    let rows = Rc::new(model.sidebar_rows());
    let selected = rows
        .iter()
        .find(|r| r.is_active(&model))
        .map(|r| row_key(s, *r));
    let keys = Rc::clone(&rows);
    col()
        .key("workspace-tabs")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .shrink()
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("sidebar-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    rows.len(),
                    36.,
                    move |s: &Browser, i| row_key(s, keys[i]).into(),
                    move |s: &Browser, i| rows::render(s, t, rows[i]),
                )
                .reveal_selected(true)
                .virtual_selected_row(selected.as_deref()),
        )
}

fn action_button(
    t: Theme,
    key: impl Into<String>,
    name: &'static str,
    img: Icon,
    action: Action,
) -> El {
    let key: String = key.into();
    el().key(key)
        .role("button")
        .label(name)
        .size(26., 26.)
        .radius(7.)
        .center()
        .hover(Color::srgb(t.tab_hover))
        .child(icon(img, 15., Color::srgb(t.muted)))
        .on_press(move |b: &mut Browser| b.command(action))
}

fn space_identity(s: &Browser, t: Theme) -> El {
    let space = s.workspace.current();
    let profile = s.workspace.profile_name(space.profile);
    row()
        .w_full()
        .center_y()
        .gap(3.)
        .child(
            row()
                .key("manage-spaces")
                .role("button")
                .label("Manage spaces")
                .grow(1.)
                .shrink()
                .min_w(0.)
                .h(28.)
                .center_y()
                .gap(5.)
                .px(4.)
                .radius(7.)
                .hover(Color::srgb(t.tab_hover))
                .child(icon(
                    Icon::Spaces,
                    15.,
                    Color::srgb(space.color.accent(s.dark)),
                ))
                .child(label(&space.name, 13., 600., t.text).min_w(0.).shrink())
                .child(icon(Icon::ChevronDown, 13., Color::srgb(t.muted)))
                .on_press(|b: &mut Browser| b.command(Action::Mode(Mode::Spaces))),
        )
        .child(
            row()
                .key("manage-profiles")
                .role("button")
                .label("Manage profiles")
                .max_w(s.workspace.sidebar_width * 0.35)
                .min_w(0.)
                .h(26.)
                .center_y()
                .gap(4.)
                .px(4.)
                .radius(7.)
                .hover(Color::srgb(t.tab_hover))
                .child(icon(Icon::Profile, 14., Color::srgb(t.muted)))
                .child(label(profile, 11., 500., t.muted).min_w(0.).shrink())
                .on_press(|b: &mut Browser| b.command(Action::Mode(Mode::Profiles))),
        )
        .child(button(
            t,
            "theme",
            "Toggle theme",
            if s.dark { Icon::Sun } else { Icon::Moon },
            true,
            Browser::toggle_dark,
        ))
}

fn space_tools(s: &Browser, t: Theme) -> El {
    row()
        .w_full()
        .gap(2.)
        .center_y()
        .child(space_switcher(s, t))
        .child(action_button(
            t,
            "new-space",
            "New space",
            Icon::Plus,
            Action::Mode(Mode::Name(Name::NewSpace)),
        ))
        .child(action_button(
            t,
            "archive",
            "Archive",
            Icon::Archive,
            Action::Mode(Mode::Archive),
        ))
        .child(action_button(
            t,
            "history",
            "History",
            Icon::History,
            Action::Mode(Mode::History(false)),
        ))
        .child(action_button(
            t,
            "settings",
            "Settings",
            Icon::Settings,
            Action::Settings(Settings::Settings),
        ))
}

fn space_bar(s: &Browser, t: Theme) -> El {
    col()
        .w_full()
        .px(10.)
        .pt(4.)
        .pb(8.)
        .gap(4.)
        .child(el().w_full().h(1.).fill(Color::srgb(t.border)))
        .child(space_identity(s, t))
        .child(space_tools(s, t))
}

fn space_switcher(s: &Browser, t: Theme) -> El {
    let w = &s.workspace;
    let size = ((w.sidebar_width - 20. - 4. * 28.) / 21.).floor().max(2.) as usize;
    let index = w
        .spaces
        .iter()
        .position(|sp| sp.id == w.active)
        .unwrap_or_default();
    let first = index
        .saturating_sub(size / 2)
        .min(w.spaces.len().saturating_sub(size));
    let mut dots = row().center_y().gap(3.).min_w(0.).grow(1.);
    for space in w.spaces.iter().skip(first).take(size) {
        let id = space.id;
        let d = if id == w.active { 10. } else { 6. };
        dots = dots.child(
            el().key(format!("switch-space-{id}"))
                .role("button")
                .label(space.name.clone())
                .size(18., 23.)
                .center()
                .radius(6.)
                .hover(Color::srgb(t.tab_hover))
                .child(
                    el().size(d, d)
                        .radius(d * 0.5)
                        .fill(Color::srgb(space.color.accent(s.dark))),
                )
                .on_press(move |b: &mut Browser| b.command(Action::Space(id))),
        );
    }
    dots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_a_tab_between_sections_changes_the_scroll_target() {
        let keys = [
            Tier::Today,
            Tier::Pinned(None),
            Tier::Pinned(Some(5)),
            Tier::Pinned(Some(6)),
        ]
        .map(|tier| tab_row_key(7, tier));
        assert_eq!(std::collections::HashSet::from(keys).len(), 4);
        assert_ne!(
            tab_row_key(7, Tier::Pinned(Some(5))),
            tab_row_key(8, Tier::Pinned(Some(5)))
        );
    }
}
