mod split;

use super::{
    Action, Browser, Icon, MenuKind, Mode, Name, Row, Section, Theme, action_button, drag, icon,
    label, menu_button, space_icon, tiles,
};
use rune::{Color, El, col, el, row};
use verve_browser::shell::{
    components::chord,
    layout::{TitlebarStyle as Bar, truncate_title},
    sidebar::{GUTTER, ITEM_HEIGHT, SiteBadge, site_badge},
    tabs::TabInfo,
};
use verve_browser::url_bar::{InternalPage, START_URL};
use verve_browser::workspace::Tier;

const INDENT: f32 = 12.;

pub(super) fn render(s: &Browser, t: Theme, item: Row, width: f32, height: f32) -> El {
    let content = match item {
        Row::Header(Section::Favorites, _) => tiles::shortcuts(s, t),
        Row::Header(Section::Pinned, _) => space_header(s, t),
        Row::Header(Section::Today, _) => new_tab(s, t, height),
        Row::Apps(i, instances) => tiles::favorites(s, t, i, instances, width),
        Row::Folder(i, count) => folder(s, t, i, count),
        Row::Split(group) => split::render(s, t, group, width),
        Row::Tab(i) => tab(s, t, i, width),
    };
    row()
        .size(width, height)
        .px(GUTTER)
        .center_y()
        .child(content)
}

fn item() -> El {
    row()
        .w_full()
        .h(ITEM_HEIGHT)
        .center_y()
        .gap(8.)
        .radius(10.)
        .pl(9.)
        .pr(4.)
}

fn space_header(s: &Browser, t: Theme) -> El {
    let space = s.workspace.current();
    let title = row()
        .key("manage-spaces")
        .role("button")
        .label(space.name.clone())
        .help(format!(
            "{} · {}",
            space.name,
            s.workspace.profile_name(space.profile)
        ))
        .grow(1.)
        .min_w(0.)
        .shrink()
        .h(30.)
        .center_y()
        .gap(7.)
        .px(8.)
        .radius(8.)
        .hover(Color::srgb(t.text).alpha(0.06))
        .child(icon(space_icon(space), 15., Color::srgb(t.accent)))
        .child(label(&space.name, 12.5, 600., t.muted).min_w(0.).shrink())
        .child(icon(Icon::ChevronDown, 12., Color::srgb(t.muted)))
        .on_press(|b: &mut Browser| b.command(Action::Mode(Mode::Spaces)));
    let line = row()
        .key("pinned")
        .w_full()
        .h(ITEM_HEIGHT)
        .center_y()
        .radius(9.)
        .child(title)
        .child(menu_button(s, t, MenuKind::Theme))
        .child(action_button(
            t,
            "new-folder",
            "New folder",
            Icon::Folder,
            Action::Mode(Mode::Name(Name::NewFolder(None))),
        ));
    drag::section(line, s, t, Section::Pinned, None)
}

fn new_tab(s: &Browser, t: Theme, height: f32) -> El {
    let create = row()
        .key("new-tab")
        .role("button")
        .label("New Tab")
        .help(format!("New Tab · {}", chord("Ctrl+T")))
        .grow(1.)
        .min_w(0.)
        .h(ITEM_HEIGHT)
        .center_y()
        .gap(8.)
        .pl(9.)
        .radius(9.)
        .hover(Color::srgb(t.text).alpha(0.06))
        .child(icon(Icon::Plus, 17., Color::srgb(t.muted)))
        .child(label("New Tab", 13.5, 450., t.muted))
        .on_press(Browser::new_tab);
    let line = col()
        .key("today")
        .w_full()
        .h(height)
        .radius(9.)
        .child(
            el().px(9.)
                .w_full()
                .h(height - ITEM_HEIGHT)
                .center_y()
                .child(el().w_full().h(1.).fill(Color::srgb(t.muted).alpha(0.17))),
        )
        .child(
            row().w_full().center_y().child(create).child(
                action_button(
                    t,
                    "auto-archive",
                    "Auto-archive",
                    Icon::Archive,
                    Action::Mode(Mode::Expiry),
                )
                .help(format!(
                    "Auto-archive · {}",
                    s.workspace.archive_after.label()
                )),
            ),
        );
    drag::section(line, s, t, Section::Today, None)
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
        .pl(9. + INDENT * s.workspace.current().folder_depth(id) as f32)
        .key(format!("folder-{id}"))
        .role("button")
        .label(f.name.clone())
        .hover(Color::srgb(t.tab_hover))
        .child(icon(folder, 16., Color::srgb(t.accent)))
        .child(
            label(&f.name, 13.5, 500., t.text)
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
            b.command(Action::Mode(Mode::ManageFolder(id)))
        });
    drag::section(line, s, t, Section::Pinned, Some(id))
}

pub(super) fn site_symbol(url: &str, title: &str, dark: bool, size: f32) -> El {
    let (letter, color) = match site_badge(url, title, dark) {
        SiteBadge::Artwork(index) => return crate::rune_ui::icons::quick_link(index, size),
        SiteBadge::Letter(letter, color) => (letter, color),
    };
    el().size(size, size)
        .center()
        .radius(size * 0.28)
        .fill(Color::srgb(color))
        .child(label(letter, size * 0.65, 650., 0xffffff))
}

pub(super) fn tab_actions(line: El, s: &Browser, i: usize, title: &str) -> El {
    let tab = &s.tabs[i];
    let meta = tab.meta();
    let id = meta.id;
    let mut line = line
        .label(title.to_owned())
        .on_press(move |b: &mut Browser, tx: &mut rune::Tx| {
            if b.model().split_active() || b.workspace.current().split.contains(id) {
                tx.instant();
            }
            b.command(Action::Tab(id))
        })
        .on_middle_press(move |b: &mut Browser, tx: &mut rune::Tx| {
            if b.workspace.current().split.contains(id) {
                tx.instant();
            }
            b.command(Action::Close(id))
        })
        .on_secondary_press(move |b: &mut Browser, _, _| b.command(Action::Mode(Mode::Tab(id))));
    // 临时文档可以移到固定区，但只有可恢复的入口能存储自定义名称。
    if matches!(meta.tier, Tier::Pinned(_)) && tab.pin.is_some() {
        line = line.on_double_press(move |b: &mut Browser| {
            b.command(Action::Mode(Mode::Name(Name::Pinned(id))))
        });
    }
    line
}

fn tab(s: &Browser, t: Theme, i: usize, width: f32) -> El {
    let tab = &s.tabs[i];
    let meta = tab.meta();
    let id = meta.id;
    let model = s.model();
    let active = model.sidebar_active(i);
    let selected = active || model.tab_visible(i);
    let sleeping = tab.session.is_discarded() || tab.session.is_frozen();
    let fixed = matches!(meta.tier, Tier::Pinned(_));
    let title = truncate_title(tab.display_title(&s.workspace), Bar::MAX_TITLE_CHARS);
    let mut line = tab_actions(item(), s, i, &title)
        .key(format!("tab-{id}"))
        .role("button")
        .hover_group()
        .hover(Color::srgb(t.tab_hover));
    if let Tier::Pinned(Some(folder)) = meta.tier {
        let depth = s.workspace.current().folder_depth(folder) + 1;
        line = line.pl(9. + INDENT * depth as f32);
    }
    if active {
        line = line
            .fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.07));
    } else if selected {
        line = line.fill(Color::srgb(t.address));
    }
    let tail = if fixed {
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
    line = line.child(leading(s, t, i, selected, true)).child(
        label(
            title,
            13.5,
            if active { 520. } else { 440. },
            if sleeping { t.muted } else { t.text },
        )
        .grow(1.)
        .min_w(0.)
        .shrink(),
    );
    line = line.child(tail.size(21., 21.).group_opacity(0., 1.));
    let inner = width - 2. * GUTTER;
    drag::tab(drag::source(line, t, id, inner), s, t, id, inner)
}

pub(super) fn leading(s: &Browser, t: Theme, i: usize, selected: bool, allow_reset: bool) -> El {
    let tab = &s.tabs[i];
    let session = &tab.session;
    let id = tab.meta().id;
    if allow_reset && tab.pin.as_deref().is_some_and(|p| p.url != session.url()) {
        return action_button(
            t,
            format!("back-to-pin-{id}"),
            "Back to pinned URL",
            Icon::Back,
            Action::BackToPin(id),
        )
        .size(21., 21.);
    }
    let img = if let Some(page) = session.internal_page() {
        if page == InternalPage::Flags {
            Icon::Sparkles
        } else {
            Icon::Settings
        }
    } else if session.is_loading() {
        Icon::Clock
    } else if session.url() == START_URL {
        return crate::rune_ui::icons::logo(
            verve_browser::shell::brand::Logo::Mark,
            t.brand(),
            0,
            16.,
        );
    } else if session.url().starts_with("https://") || session.url().starts_with("http://") {
        return site_symbol(session.url(), session.title(), s.dark.get(), 16.);
    } else if session.is_discarded() || session.is_frozen() {
        Icon::Moon
    } else {
        Icon::Globe
    };
    icon(
        img,
        16.,
        Color::srgb(if selected { t.accent } else { t.muted }),
    )
}
