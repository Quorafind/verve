//! 所有侧栏菜单都在窗口层绘制，以免被虚拟行或侧栏宽度裁剪。
mod theme;
use super::{Action, Browser, MenuKind, Theme, icon, label};
use rune::{Color, Cx, El, ScrollSpec, Tx, col, el, row};
use verve_browser::shell::{
    components::{Component, Dock},
    keys::KeyInput,
    sidebar::{MenuKey, SidebarMenu},
};

impl Browser {
    pub(super) fn toggle_sidebar_menu(&mut self, kind: MenuKind, anchor: Option<(f32, f32)>) {
        if self.sidebar_menu.is_some() {
            self.close_sidebar_menu();
            return;
        }
        if self.is_little() || self.basic_interaction_blocked() || self.switcher_open() {
            return;
        }
        let mut menu = SidebarMenu::new(kind, &self.model());
        menu.anchor = anchor;
        if menu.valid(&self.model()) {
            self.sidebar_menu = Some(menu);
            self.focus_page();
        }
    }

    pub(crate) fn close_sidebar_menu(&mut self) {
        if self.sidebar_menu.take().is_some() && !self.workspace.sidebar_open {
            self.sidebar_hover = false;
            self.hover_due = None;
        }
    }

    fn choose_sidebar_item(&mut self, choice: MenuKey) {
        let Some(menu) = self.sidebar_menu.as_ref() else {
            return;
        };
        if !menu.valid(&self.model()) {
            self.close_sidebar_menu();
            return;
        }
        let action = match choice {
            MenuKey::None => return,
            MenuKey::Dismiss => None,
            MenuKey::Run(action) => Some(action),
            MenuKey::Commit => menu
                .apply(&mut self.workspace)
                .then_some(Action::Color(menu.color)),
        };
        self.close_sidebar_menu();
        if let Some(action) = action {
            self.command(action);
        }
        self.sync_focus();
    }

    pub(crate) fn sidebar_key(&mut self, key: KeyInput<'_>, tx: &mut Tx) {
        let Some(menu) = self.sidebar_menu.as_mut() else {
            return;
        };
        let result = menu.key(key.key, key.shift);
        if result == MenuKey::None
            && let Some(entry) = menu.entries.get(menu.selected)
        {
            tx.scroll_into_view(entry.key);
        }
        self.choose_sidebar_item(result);
    }
}

fn entries(t: Theme, menu: &SidebarMenu) -> El {
    let mut rows = col().w_full().padding(7.);
    for (index, &item) in menu.entries.iter().enumerate() {
        if item.separator {
            rows = rows.child(
                row()
                    .w_full()
                    .h(9.)
                    .px(6.)
                    .center_y()
                    .child(el().w_full().h(1.).fill(Color::srgb(t.muted).alpha(0.17))),
            );
        }
        let mut entry = row()
            .key(item.key)
            .role("menuitem")
            .label(item.title)
            .w_full()
            .h(34.)
            .center_y()
            .radius(8.)
            .px(9.)
            .gap(9.)
            .child(icon(item.icon, 16., Color::srgb(t.text)))
            .child(
                label(item.title, 13., 490., t.text)
                    .min_w(0.)
                    .grow(1.)
                    .shrink(),
            )
            .on_hover(move |b: &mut Browser| {
                if let Some(m) = &mut b.sidebar_menu {
                    m.selected = index;
                }
            })
            .on_press(move |b: &mut Browser| b.choose_sidebar_item(MenuKey::Run(item.action)));
        if !item.hint.is_empty() {
            entry = entry.child(label(
                verve_browser::shell::components::chord(item.hint),
                11.,
                500.,
                t.muted,
            ));
        }
        if menu.selected == index {
            entry = entry.fill(Color::srgb(t.accent).alpha(0.16));
        }
        rows = rows.child(entry);
    }
    rows
}

pub(crate) fn overlay(s: &Browser, t: Theme, cx: &mut Cx<Browser>) -> Option<El> {
    let menu = s.sidebar_menu.as_ref()?;
    let source = match menu.kind {
        MenuKind::Theme => Component::Pinned,
        MenuKind::Create | MenuKind::Library => Component::Spaces,
    };
    let config = s.component_config();
    let dock = config.dock(source);
    let size = cx.window_size();
    let frame = config.resolve(size);
    let width = match dock {
        Dock::Left => frame.left.unwrap_or(config.left_width),
        Dock::Right => frame.right.unwrap_or(config.right_width),
        Dock::Top => verve_browser::shell::components::DEFAULT_SIDEBAR_WIDTH,
    };
    let [x, y, w, h] = menu.docked_bounds(width, size, dock);
    let (key, title, content) = match menu.kind {
        MenuKind::Theme => (
            "space-theme-panel",
            "Space theme",
            theme::content(s, t, menu, w),
        ),
        MenuKind::Create => ("sidebar-create-menu", "Create", entries(t, menu)),
        MenuKind::Library => ("sidebar-library-menu", "Library", entries(t, menu)),
    };
    let blur = !cx.system_reduced_transparency() && !cx.system_increased_contrast();
    let mut panel = col()
        .key(key)
        .transition(rune::Transition::none())
        .role(if menu.kind == MenuKind::Theme {
            "dialog"
        } else {
            "menu"
        })
        .label(title)
        .absolute(x, y)
        .size(w, h)
        .radius(14.)
        .fill(Color::srgb(t.toolbar).alpha(if blur { 0.85 } else { 1. }))
        .border(1., Color::srgb(t.text).alpha(0.12))
        .shadow(5., 19., Color::BLACK.alpha(0.17))
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .scroll(ScrollSpec::default())
        .child(content);
    if blur {
        panel = panel.backdrop_blur(14.);
    }
    let dismiss = el()
        .key("dismiss-sidebar-menu")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .hit()
        .on_background_press(Browser::close_sidebar_menu)
        .on_secondary_press(|b: &mut Browser, _, _| b.close_sidebar_menu());
    Some(
        super::super::glass::overlay_root()
            .child(dismiss)
            .child(panel),
    )
}
