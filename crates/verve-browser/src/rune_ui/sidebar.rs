//! 左右栏按布局顺序装配组件，相邻的收藏、目录和今日标签共享滚动区。
mod drag;
mod popover;
mod rows;
mod tab_bar;
mod tiles;

use std::cell::OnceCell;
use std::rc::Rc;

use super::{address::address, browser::Browser, customize, icons::icon, titlebar, view::label};
use rune::{Color, El, GrowthSpec, ScrollSpec, col, el, row};
use verve_browser::address_bar::AddressStyle;
use verve_browser::shell::{
    commands::{Action, Mode, Name},
    components::{Component, Control, Dock, MIN_SIDEBAR_WIDTH, TOP_ROW_HEIGHT},
    icons::ChromeIcon as Icon,
    layout::TOP_FRAME_HEIGHT,
    sidebar::{
        GUTTER, MenuKind, ROW_HEIGHT, Row, Section, component_rows, space_icon, visible_spaces,
    },
    tabs::TabInfo,
    theme::BrowserTheme as Theme,
};
use verve_browser::workspace::Tier;

pub(super) use drag::{Sidebar, dragged_tab};
pub(super) use popover::overlay;

fn section(c: Component) -> bool {
    matches!(
        c,
        Component::Favorites | Component::Pinned | Component::Tabs
    )
}

fn panels(items: &[Component]) -> impl Iterator<Item = &[Component]> {
    items.chunk_by(|a, b| section(*a) && section(*b))
}

/// 同一帧的左右栏和顶部只按需生成一次空间、目录与分屏行。
pub(super) struct Panels<'a> {
    browser: &'a Browser,
    theme: Theme,
    rows: OnceCell<Vec<Row>>,
}

impl<'a> Panels<'a> {
    pub(super) fn new(browser: &'a Browser, theme: Theme) -> Self {
        Self {
            browser,
            theme,
            rows: OnceCell::new(),
        }
    }

    pub(super) fn side(&self, dock: Dock, width: f32, inset: f32) -> El {
        let key = if dock == Dock::Left {
            "workspace-sidebar"
        } else {
            "workspace-sidebar-right"
        };
        let mut side = col()
            .key(key)
            .w(width)
            .h_full()
            .on_secondary_press(|b: &mut Browser, p, _| b.open_layout_menu(None, (p.x, p.y)));
        if inset > 0. {
            // 交通灯和标题栏系统按钮不参与面板移动，固定占用顶端这一行。
            side = side.child(el().w_full().h(TOP_FRAME_HEIGHT).window_drag());
        }
        let items: Vec<_> = self.browser.component_config().visible(dock).collect();
        for group in panels(&items) {
            side = side.child(self.panel(group, dock, width));
        }
        side
    }

    pub(super) fn top_row(&self, c: Component, width: f32) -> El {
        self.panel(&[c], Dock::Top, width)
    }

    fn panel(&self, items: &[Component], dock: Dock, width: f32) -> El {
        let (s, t) = (self.browser, self.theme);
        let c = items[0];
        let content = match c {
            Component::Navigation => titlebar::sidebar_header(s, t, dock),
            Component::Address => address_panel(s, t, width),
            Component::Spaces => space_bar(s, t, width, dock),
            Component::Tools => titlebar::side_tools(s, t, width),
            Component::TabBar => tab_bar::horizontal(s, t, width),
            Component::Favorites | Component::Pinned | Component::Tabs => {
                let rows = self.rows.get_or_init(|| s.model().sidebar_rows());
                let list = list(s, t, component_rows(rows, items), width, dock == Dock::Top);
                if dock != Dock::Top {
                    // 纵向相邻分组共用一个滚动容器，右键归属在每一行单独绑定。
                    return list;
                }
                list
            }
        };
        let frame = if dock == Dock::Top {
            col().size(width, TOP_ROW_HEIGHT).center_y()
        } else {
            col().w_full()
        };
        customize::component(frame.child(content), c)
    }
}

fn address_panel(s: &Browser, t: Theme, width: f32) -> El {
    let mut field = row().w_full().center_y().child(address(s, t));
    if s.current().session.is_loading() {
        field = field.child(
            el().absolute(8., AddressStyle::HEIGHT - 2.)
                .size((width - 2. * GUTTER - 16.).max(0.), 2.)
                .radius(1.)
                .fill(Color::srgb(t.accent)),
        );
    }
    col().w_full().pt(4.).pb(6.).px(GUTTER).child(field)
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
        Row::Split(group) => match group.anchor() {
            Some(i) => {
                let tab = s.tabs[i].meta();
                format!(
                    "split-{}-{}",
                    s.workspace.active,
                    tab_row_key(tab.id, tab.tier)
                )
            }
            None => format!("split-favorites-{}", s.workspace.active),
        },
        Row::Tab(i) => {
            let tab = s.tabs[i].meta();
            tab_row_key(tab.id, tab.tier)
        }
    }
}

fn list(s: &Browser, t: Theme, rows: Vec<(Component, Row)>, width: f32, top: bool) -> El {
    let Some(&(first, _)) = rows.first() else {
        return el();
    };
    let model = s.model();
    let selected = rows
        .iter()
        .find(|(_, r)| r.is_active(&model))
        .map(|(_, r)| row_key(s, *r));
    let rows = Rc::new(rows);
    let keys = Rc::clone(&rows);
    if top {
        let cell_width = MIN_SIDEBAR_WIDTH;
        return row().w_full().h(TOP_ROW_HEIGHT).scroll_x().child(
            row()
                .h_full()
                .key("section-columns")
                .virtual_cols(
                    rows.len(),
                    cell_width,
                    move |s: &Browser, i| row_key(s, keys[i].1).into(),
                    move |s: &Browser, i| rows::render(s, t, rows[i].1, cell_width, TOP_ROW_HEIGHT),
                )
                .reveal_selected(true)
                .virtual_selected_row(selected.as_deref()),
        );
    }
    // 单个分组的第一行可用于脚本定位，其他行保留同一右键目标。子项菜单优先。
    let fallback = rows[rows.len() - 1].0;
    let scroll = col()
        .key(match first {
            Component::Favorites => "workspace-tabs",
            Component::Pinned => "workspace-pins",
            _ => "workspace-today",
        })
        .w_full()
        .h(0.)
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
                    ROW_HEIGHT,
                    move |s: &Browser, i| row_key(s, keys[i].1).into(),
                    move |s: &Browser, i| {
                        let (c, item) = rows[i];
                        let node = rows::render(s, t, item, width, ROW_HEIGHT);
                        if i == 0 || rows[i - 1].0 != c {
                            col()
                                .w_full()
                                .h(ROW_HEIGHT)
                                .child(customize::component(node, c))
                        } else {
                            customize::context(node, c)
                        }
                    },
                )
                .reveal_selected(true)
                .virtual_selected_row(selected.as_deref()),
        );
    customize::context(scroll, fallback)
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
        .help(name)
        .size(26., 26.)
        .radius(7.)
        .center()
        .hover(Color::srgb(t.tab_hover))
        .child(icon(img, 15., Color::srgb(t.muted)))
        .on_press(move |b: &mut Browser| b.command(action))
}

fn menu_button(s: &Browser, t: Theme, kind: MenuKind) -> El {
    let open = s.sidebar_menu.as_ref().is_some_and(|m| m.kind == kind);
    let (key, name, image, size) = match kind {
        MenuKind::Library => ("sidebar-library", "Library", Icon::Layers, 17.),
        MenuKind::Create if open => ("sidebar-create", "Close menu", Icon::TabClose, 17.),
        MenuKind::Create => ("sidebar-create", "Create", Icon::Plus, 19.),
        MenuKind::Theme => ("space-theme", "Edit space theme", Icon::Palette, 15.),
    };
    let button = el()
        .key(key)
        .role("button")
        .label(name)
        .help(name)
        .size(30., 30.)
        .center()
        .radius(8.)
        .hover(Color::srgb(t.tab_hover))
        .child(icon(image, size, Color::srgb(t.muted)))
        .on_press(move |b: &mut Browser, tx: &mut rune::Tx| {
            let anchor = tx.press_point().map(|p| (p.window_x, p.window_y));
            b.toggle_sidebar_menu(kind, anchor);
        });
    if open {
        button.fill(Color::srgb(t.tab_hover))
    } else {
        button
    }
}

fn space_bar(s: &Browser, t: Theme, width: f32, dock: Dock) -> El {
    let w = &s.workspace;
    let mut spaces = row()
        .key("space-switcher")
        .center()
        .gap(3.)
        .min_w(0.)
        .grow(1.);
    for space in visible_spaces(w, width) {
        let id = space.id;
        let active = id == w.active;
        let color = Color::srgb(if active {
            t.accent
        } else {
            space.color.accent(s.dark.get())
        });
        let entry = el()
            .key(format!("switch-space-{id}"))
            .role("button")
            .label(space.name.clone())
            .help(space.name.clone())
            .size(28., 28.)
            .center()
            .radius(8.)
            .hover(color.alpha(0.19))
            .child(icon(space_icon(space), 16., color))
            .on_press(move |b: &mut Browser| b.command(Action::Space(id)));
        spaces = spaces.child(if active {
            entry.fill(color.alpha(0.13))
        } else {
            entry
        });
    }
    let config = s.component_config();
    let mut bar = row()
        .key("space-bar")
        .w_full()
        .h(if dock == Dock::Top {
            TOP_ROW_HEIGHT
        } else {
            46.
        })
        .px(GUTTER)
        .center_y();
    if config.control_visible(Control::Library) {
        bar = bar.child(menu_button(s, t, MenuKind::Library));
    }
    bar = bar.child(spaces);
    if config.control_visible(Control::Create) {
        bar = bar.child(menu_button(s, t, MenuKind::Create));
    }
    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_adjacent_sections_share_the_same_virtual_scroll_area() {
        use Component::*;
        let items = [Navigation, Address, Favorites, Pinned, Tabs, Spaces];
        let chunks = panels(&items).collect::<Vec<_>>();
        assert_eq!(
            chunks,
            [&items[..1], &items[1..2], &items[2..5], &items[5..]]
        );

        let moved = [Tabs, Pinned, TabBar, Tools, Favorites];
        let chunks = panels(&moved).collect::<Vec<_>>();
        assert_eq!(
            chunks,
            [&moved[..2], &moved[2..3], &moved[3..4], &moved[4..]]
        );
        assert_eq!(panels(&[]).count(), 0);
    }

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
