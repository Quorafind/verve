//! 收藏始终按可见行构建。没有收藏时展示本地入口，首次加入收藏后自动让位。
use super::{Action, Browser, Icon, Mode, Section, Theme, drag, icon, rows};
use rune::{Color, El, el, row};
use verve_browser::shell::{brand::Logo, navigation::Navigation, sidebar::favorite_label};
use verve_browser::url_bar::{InternalPage, START_URL};
use verve_browser::workspace::{Favorite, Tier};

fn tile(key: impl Into<String>, title: String, t: Theme, active: bool) -> El {
    let cell = el()
        .key(key.into())
        .role("button")
        .label(title.clone())
        .help(title)
        .w(0.)
        .grow(1.)
        .min_w(0.)
        .h(38.)
        .center()
        .radius(10.);
    if active {
        cell.fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.08))
            .border(1., Color::srgb(t.accent).alpha(0.6))
    } else {
        cell.fill(Color::srgb(t.text).alpha(0.065))
            .hover(Color::srgb(t.text).alpha(0.115))
    }
}

fn strip() -> El {
    row().w_full().center_y().gap(6.).radius(10.)
}

pub(super) fn shortcuts(s: &Browser, t: Theme) -> El {
    let mut group = strip().key("favorites");
    for (key, title, img, action) in [
        (
            "quick-history",
            "Browsing history",
            Icon::History,
            Action::Mode(Mode::History(false)),
        ),
        (
            "quick-snapshots",
            "Saved snapshots",
            Icon::Camera,
            Action::Mode(Mode::History(true)),
        ),
        (
            "toggle-favorite",
            "Add to Favorites",
            Icon::Star,
            Action::Favorite(s.current().meta.id),
        ),
    ] {
        group = group.child(
            tile(key, title.to_owned(), t, false)
                .child(icon(img, 18., Color::srgb(t.muted)))
                .on_press(move |b: &mut Browser| b.command(action)),
        );
    }
    drag::section(group, s, t, Section::Favorites, None)
}

pub(super) fn favorites(
    s: &Browser,
    t: Theme,
    start: usize,
    instances: [Option<usize>; 4],
    width: f32,
) -> El {
    let mut group = strip().key(format!("favorites-{start}"));
    let columns = s.model().favorite_columns();
    for (at, index) in instances.into_iter().take(columns).enumerate() {
        let cell = match s.workspace.favorites.get(start + at) {
            Some(f) => favorite(s, t, f, index, width),
            None => el().w(0.).grow(1.),
        };
        group = group.child(cell);
    }
    drag::section(group, s, t, Section::Favorites, None)
}

fn favorite(s: &Browser, t: Theme, f: &Favorite, index: Option<usize>, width: f32) -> El {
    let id = f.id;
    let active = index.is_some_and(|i| s.model().sidebar_active(i));
    let name = favorite_label(f);
    let image = if f.url == START_URL {
        crate::rune_ui::icons::logo(Logo::Mark, t.brand(), 0, 20.)
    } else if let Some(page) = InternalPage::parse(&f.url) {
        let symbol = if page == InternalPage::Flags {
            Icon::Sparkles
        } else {
            Icon::Settings
        };
        icon(symbol, 19., Color::srgb(t.accent))
    } else {
        rows::site_symbol(&f.url, &f.title, s.dark.get(), 20.)
    };
    let cell = tile(format!("favorite-{id}"), name, t, active)
        .child(image)
        .on_press(move |b: &mut Browser| b.command(Action::Launch(id)))
        .on_double_press(move |b: &mut Browser| {
            if b.current().meta.tier == Tier::Favorite(id)
                && let Some(f) = b.workspace.favorites.iter().find(|f| f.id == id)
                && b.current().session.url() != f.url
            {
                let url = f.url.clone();
                b.navigate(Navigation::Address(&url));
            }
        });
    let Some(i) = index else { return cell };
    let tab = s.tabs[i].meta.id;
    drag::source(cell, t, tab, width - 2. * super::GUTTER)
        .on_secondary_press(move |b: &mut Browser, _, _| b.command(Action::Mode(Mode::Tab(tab))))
}
