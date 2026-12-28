//! 收藏格以整行为拖入目标，单格仍由已有的标签实例提供拖出和右键菜单。
use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, Div, MouseButton, Role, Stateful, div, px, rgb, rgba};

use super::{
    Action, BrowserTheme, BrowserWindow, Icon, Mode, Section, drag, hint, render_icon, site_symbol,
    target,
};
use crate::shell::sidebar::favorite_label;
use crate::url_bar::{InternalPage, START_URL};
use crate::workspace::{Favorite, Tier};

fn tile_row(index: usize) -> Stateful<Div> {
    div()
        .id(("favorites", index))
        .debug_selector(move || format!("favorites-{index}"))
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded(px(10.))
}

fn tile(element: Stateful<Div>, theme: BrowserTheme, active: bool) -> Stateful<Div> {
    element
        .flex_1()
        .min_w(px(0.))
        .h(px(38.))
        .rounded(px(10.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(active, |s| {
            s.bg(rgb(theme.tab_active))
                .shadow_sm()
                .border_1()
                .border_color(rgba((theme.accent << 8) | 0x99))
        })
        .when(!active, |s| {
            s.bg(rgba((theme.text << 8) | 0x10))
                .hover(move |s| s.bg(rgba((theme.text << 8) | 0x1d)))
        })
}

fn favorite_icon(f: &Favorite, dark: bool, theme: BrowserTheme) -> AnyElement {
    if f.url == START_URL {
        return crate::ui::icons::logo(crate::shell::brand::Logo::Mark, theme.brand(), 20.);
    }
    if let Some(page) = InternalPage::parse(&f.url) {
        let symbol = if page == InternalPage::Flags {
            Icon::Sparkles
        } else {
            Icon::Settings
        };
        return render_icon(symbol, 19., theme.accent).into_any_element();
    }
    site_symbol(&f.url, &f.title, dark, 20.)
}

impl BrowserWindow {
    pub(super) fn quick_tiles(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut row = tile_row(0);
        if let Some(tab) = self.tabs.get(self.active) {
            for (key, title, icon, action) in [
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
                    Action::Favorite(tab.id),
                ),
            ] {
                row = row.child(
                    tile(
                        hint(
                            div()
                                .id(key)
                                .role(Role::Button)
                                .debug_selector(move || key.to_owned()),
                            title,
                            theme,
                        ),
                        theme,
                        false,
                    )
                    .child(render_icon(icon, 18., theme.muted))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.run_action(action, "", window, cx);
                    })),
                );
            }
        }
        target(row, Section::Favorites, None, theme, cx)
    }

    pub(super) fn favorite_tiles(
        &self,
        start: usize,
        instances: &[Option<usize>],
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut group = tile_row(start);
        for (at, &index) in instances
            .iter()
            .take(self.tab_scope().favorite_columns())
            .enumerate()
        {
            if let Some(favorite) = self.workspace.favorites.get(start + at) {
                group = group.child(self.app_tile(favorite, index, theme, cx));
            } else {
                group = group.child(div().flex_1());
            }
        }
        target(group, Section::Favorites, None, theme, cx)
    }

    fn app_tile(
        &self,
        f: &Favorite,
        index: Option<usize>,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = index.is_some_and(|i| self.tab_scope().sidebar_active(i));
        let id = f.id;
        let label = favorite_label(f);
        let button = hint(
            div()
                .id(("favorite", id))
                .role(Role::Button)
                .debug_selector(move || format!("favorite-{id}")),
            label.clone(),
            theme,
        );
        let tile = tile(button, theme, active)
            .child(favorite_icon(f, self.dark, theme))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.select_favorite(id, window, cx);
                // 选中过程可能关闭 Peek 并重排索引，重新校验当前实例。
                if event.click_count() == 2
                    && this.tabs[this.active].tier == Tier::Favorite(id)
                    && let Some(favorite) = this.workspace.favorites.iter().find(|f| f.id == id)
                {
                    if this.tabs[this.active].session.borrow().url() == favorite.url {
                        return;
                    }
                    let url = favorite.url.clone();
                    this.navigate_active(&url, window, cx);
                }
            }));
        if let Some(index) = index {
            let tab = self.tabs[index].id;
            drag(tile, tab, label, active, theme).on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    this.prompt(Mode::Tab(tab), window, cx);
                    cx.stop_propagation();
                }),
            )
        } else {
            tile
        }
    }
}
