use super::{
    Action, Browser, Icon, Mode, Name, Row, Section, Theme, action_button, drag, icon, label,
};
use rune::{Color, El, el, row};
use verve_browser::shell::{
    layout::{TitlebarStyle as Bar, truncate_title},
    navigation::Navigation,
    sidebar::favorite_label,
    tabs::TabInfo,
};
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Favorite, Tier};

pub(super) fn render(s: &Browser, t: Theme, item: Row) -> El {
    let content = match item {
        Row::Header(section, count) => header(s, t, section, count),
        Row::Apps(i, instances) => {
            let mut tiles = row().w_full().center_y().gap(5.);
            for (at, index) in instances
                .into_iter()
                .take(s.model().favorite_columns())
                .enumerate()
            {
                let tile = match s.workspace.favorites.get(i + at) {
                    Some(f) => favorite(s, t, f, index),
                    None => el().w(0.).grow(1.),
                };
                tiles = tiles.child(tile);
            }
            tiles
        }
        Row::Folder(i, count) => folder(s, t, i, count),
        Row::Tab(i) => tab(s, t, i),
    };
    row().w_full().h(36.).px(8.).center_y().child(content)
}

fn item() -> El {
    row()
        .w_full()
        .h(32.)
        .center_y()
        .gap(7.)
        .radius(8.)
        .pl(9.)
        .pr(4.)
}

fn header(s: &Browser, t: Theme, section: Section, count: usize) -> El {
    let (key, name, img) = match section {
        Section::Favorites => ("favorites", "Favorites", Icon::Star),
        Section::Pinned => ("pinned", "Pinned", Icon::Pin),
        Section::Today => ("today", "Today", Icon::Clock),
    };
    let mut line = item()
        .key(key)
        .child(icon(img, 13., Color::srgb(t.muted)))
        .child(label(name, 11.5, 600., t.muted).grow(1.).min_w(0.).shrink());
    if count > 0 {
        line = line.child(label(count.to_string(), 11., 500., t.muted));
    }
    let meta = s.current().meta();
    let id = meta.id;
    line = match section {
        Section::Favorites => {
            let app = matches!(meta.tier, Tier::Favorite(_));
            line.child(action_button(
                t,
                "toggle-favorite",
                if app {
                    "Remove from Favorites"
                } else {
                    "Add this page to Favorites"
                },
                if app { Icon::Check } else { Icon::Plus },
                Action::Favorite(id),
            ))
        }
        Section::Pinned => line
            .child(action_button(
                t,
                "new-folder",
                "New folder",
                Icon::Folder,
                Action::Mode(Mode::Name(Name::NewFolder(None))),
            ))
            .child(action_button(
                t,
                "pin-current",
                "Pin this tab",
                Icon::Plus,
                Action::Tier(id, Tier::Pinned(None)),
            )),
        Section::Today => line.child(
            row()
                .key("auto-archive")
                .role("button")
                .label("Choose when to archive inactive tabs")
                .center_y()
                .h(26.)
                .px(5.)
                .gap(4.)
                .radius(7.)
                .hover(Color::srgb(t.tab_hover))
                .child(icon(Icon::Archive, 14., Color::srgb(t.muted)))
                .child(label(
                    s.workspace.archive_after.label(),
                    10.5,
                    400.,
                    t.muted,
                ))
                .on_press(|b: &mut Browser| b.command(Action::Mode(Mode::Expiry))),
        ),
    };
    drag::section(line, s, t, section, None)
}

fn folder(s: &Browser, t: Theme, i: usize, count: usize) -> El {
    let f = &s.workspace.current().folders[i];
    let id = f.id;
    let (folder, arrow) = if f.collapsed {
        (Icon::Folder, Icon::Chevron)
    } else {
        (Icon::FolderOpen, Icon::ChevronDown)
    };
    let line = item()
        .key(format!("folder-{id}"))
        .role("button")
        .label(f.name.clone())
        .hover(Color::srgb(t.tab_hover))
        .child(icon(folder, 15., Color::srgb(t.muted)))
        .child(
            label(&f.name, 13., 500., t.text)
                .grow(1.)
                .min_w(0.)
                .shrink(),
        )
        .child(label(count.to_string(), 11., 450., t.muted))
        .child(icon(arrow, 14., Color::srgb(t.muted)))
        .on_press(move |b: &mut Browser| {
            if let Some(f) = b
                .workspace
                .current_mut()
                .folders
                .iter_mut()
                .find(|f| f.id == id)
            {
                f.collapsed = !f.collapsed;
                b.persist_workspace();
            }
        })
        .on_secondary_press(move |b: &mut Browser, _, _| {
            b.command(Action::Mode(Mode::Name(Name::Folder(id))))
        });
    drag::section(line, s, t, Section::Pinned, Some(id))
}

fn favorite(s: &Browser, t: Theme, f: &Favorite, index: Option<usize>) -> El {
    let id = f.id;
    let active = index.is_some_and(|i| s.model().sidebar_active(i));
    let (name, initial) = favorite_label(f);
    let mut tile = row()
        .key(format!("favorite-{id}"))
        .role("button")
        .label(name.clone())
        .w(0.)
        .grow(1.)
        .min_w(0.)
        .h(32.)
        .gap(6.)
        .center_y()
        .radius(8.)
        .hover(Color::srgb(t.tab_hover))
        .child(
            el().size(19., 19.)
                .center()
                .radius(6.)
                .fill(Color::srgb(t.toolbar))
                .child(label(initial, 11., 700., t.accent)),
        )
        .on_press(move |b: &mut Browser| b.command(Action::Launch(id)))
        .on_double_press(move |b: &mut Browser| {
            if b.current().meta().tier == Tier::Favorite(id)
                && let Some(f) = b.workspace.favorites.iter().find(|f| f.id == id)
                && b.current().session.url() != f.url
            {
                let url = f.url.clone();
                b.navigate(Navigation::Address(&url));
            }
        });
    tile = if active {
        tile.fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.07))
            .border(1., Color::srgb(t.accent))
    } else {
        tile.fill(Color::srgb(t.address))
    };
    tile = if s.workspace.experiments.compact_favorites {
        tile.center()
    } else {
        tile.px(7.)
            .child(label(name, 12., 500., t.text).min_w(0.).shrink())
    };
    if let Some(i) = index {
        let tab = s.tabs[i].meta().id;
        drag::source(tile, t, tab).on_secondary_press(move |b: &mut Browser, _, _| {
            b.command(Action::Mode(Mode::Tab(tab)))
        })
    } else {
        tile
    }
}

fn tab(s: &Browser, t: Theme, i: usize) -> El {
    let tab = &s.tabs[i];
    let meta = tab.meta();
    let id = meta.id;
    let model = s.model();
    let active = model.sidebar_active(i);
    let selected = active || model.tab_visible(i);
    let fixed = matches!(meta.tier, Tier::Pinned(_));
    let title = truncate_title(tab.display_title(&s.workspace), Bar::MAX_TITLE_CHARS);
    let mut line = item()
        .key(format!("tab-{id}"))
        .role("button")
        .label(title.clone())
        .hover_group()
        .hover(Color::srgb(t.tab_hover))
        .on_press(move |b: &mut Browser| b.command(Action::Tab(id)))
        .on_middle_press(move |b: &mut Browser| b.command(Action::Close(id)))
        .on_secondary_press(move |b: &mut Browser, _, _| b.command(Action::Mode(Mode::Tab(id))));
    // 临时文档可以移到固定区，但只有可恢复的入口能存储自定义名称。
    if fixed && tab.pin.is_some() {
        line = line.on_double_press(move |b: &mut Browser| {
            b.command(Action::Mode(Mode::Name(Name::Pinned(id))))
        });
    }
    if matches!(meta.tier, Tier::Pinned(Some(_))) {
        line = line.pl(24.);
    }
    if active {
        line = line
            .fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.07));
    } else if selected {
        line = line.fill(Color::srgb(t.address));
    }
    let mut tail = if fixed {
        action_button(
            t,
            format!("more-{id}"),
            "Tab actions",
            Icon::More,
            Action::Mode(Mode::Tab(id)),
        )
    } else {
        action_button(
            t,
            format!("close-{id}"),
            "Close tab",
            Icon::TabClose,
            Action::Close(id),
        )
    };
    if !selected {
        tail = tail.group_opacity(0., 1.);
    }
    line = line
        .child(leading(s, t, i, selected))
        .child(
            label(title, 13., if active { 550. } else { 450. }, t.text)
                .grow(1.)
                .min_w(0.)
                .shrink(),
        )
        .child(tail.size(22., 22.));
    drag::tab(drag::source(line, t, id), s, t, id)
}

fn leading(s: &Browser, t: Theme, i: usize, selected: bool) -> El {
    let tab = &s.tabs[i];
    let session = &tab.session;
    let id = tab.meta().id;
    if tab.pin.as_deref().is_some_and(|p| p.url != session.url()) {
        return action_button(
            t,
            format!("back-to-pin-{id}"),
            "Back to pinned URL",
            Icon::Back,
            Action::BackToPin(id),
        )
        .size(21., 21.);
    }
    let img = if session.internal_page().is_some() {
        Icon::Settings
    } else if session.is_discarded() || session.is_frozen() {
        Icon::Moon
    } else if session.is_loading() {
        Icon::Clock
    } else if session.url() == START_URL {
        return crate::icons::logo(verve_browser::shell::brand::Logo::Mark, t.brand(), 0, 15.);
    } else if selected && s.model().split_active() {
        Icon::Split
    } else {
        Icon::Globe
    };
    icon(
        img,
        15.,
        Color::srgb(if selected { t.accent } else { t.muted }),
    )
}
