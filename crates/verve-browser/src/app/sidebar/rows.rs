use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, DragMoveEvent, FontWeight, MouseButton, MouseDownEvent,
    Role, Stateful, div, px, rgb,
};

use super::{
    Action, BrowserTheme, BrowserWindow, Icon, Mode, Name, button, clip, hint, render_icon,
};
use crate::shell::sidebar::{Row, Section, TabDrop, favorite_label, tab_drop};
use crate::ui::chrome::{DraggedTab, DraggedTabPreview};
use crate::url_bar::START_URL;
use crate::workspace::Tier;

#[cfg(test)]
mod tests;

fn drag(
    row: Stateful<Div>,
    id: u64,
    title: String,
    active: bool,
    theme: BrowserTheme,
) -> Stateful<Div> {
    row.on_drag(DraggedTab { id, title, active }, move |d, _, _, cx| {
        cx.new(|_| DraggedTabPreview {
            title: d.title.clone(),
            active: d.active,
            theme,
        })
    })
}

fn target(
    row: Stateful<Div>,
    section: Section,
    folder: Option<u64>,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Stateful<Div> {
    row.drag_over::<DraggedTab>(move |style, _, _, _| style.bg(rgb(theme.tab_hover)))
        .on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                if event.bounds.contains(&event.event.position) {
                    this.set_tab_drop_slot(None, cx);
                }
            }),
        )
        .on_drop(cx.listener(move |this, d: &DraggedTab, window, cx| {
            this.set_tab_drop_slot(None, cx);
            if let Some(action) = this.tab_scope().section_drop(d.id, section, folder) {
                this.run_action(action, "", window, cx);
            }
        }))
}

fn item() -> Div {
    div()
        .h(px(32.))
        .w_full()
        .flex()
        .items_center()
        .gap(px(7.))
        .rounded(px(8.))
        .pl(px(9.))
        .pr(px(4.))
        .text_size(px(13.))
}

impl BrowserWindow {
    pub(in crate::app) fn sidebar_rows(&self) -> Vec<Row> {
        self.tab_scope().sidebar_rows()
    }

    pub(super) fn sidebar_row(&self, row: Row, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        let contents = match row {
            Row::Header(section, count) => self
                .section_row(section, count, theme, cx)
                .into_any_element(),
            Row::Apps(i, instances) => {
                let mut group = div().w_full().flex().items_center().gap(px(5.));
                for (at, index) in instances
                    .into_iter()
                    .take(self.tab_scope().favorite_columns())
                    .enumerate()
                {
                    if let Some(favorite) = self.workspace.favorites.get(i + at) {
                        group = group.child(self.app_tile(favorite, index, theme, cx));
                    } else {
                        group = group.child(div().flex_1());
                    }
                }
                group.into_any_element()
            }
            Row::Folder(i, count) => self.folder_row(i, count, theme, cx).into_any_element(),
            Row::Tab(i) => self.tab_row(i, theme, cx),
        };
        div()
            .w_full()
            .h(px(36.))
            .px(px(8.))
            .flex()
            .items_center()
            .child(contents)
    }

    fn section_row(
        &self,
        section: Section,
        count: usize,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (key, label, icon) = match section {
            Section::Favorites => ("favorites", "Favorites", Icon::Star),
            Section::Pinned => ("pinned", "Pinned", Icon::Pin),
            Section::Today => ("today", "Today", Icon::Clock),
        };
        let mut row = item()
            .id(key)
            .debug_selector(|| key.to_owned())
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme.muted))
            .child(render_icon(icon, 13., theme.muted))
            .child(clip().child(label))
            .when(count > 0, |div| div.child(count.to_string()));
        if let Some(tab) = self.tabs.get(self.active) {
            let id = tab.id;
            row = match section {
                Section::Favorites => {
                    let is_app = matches!(tab.tier, Tier::Favorite(_));
                    row.child(button(
                        "toggle-favorite",
                        if is_app {
                            "Remove from Favorites"
                        } else {
                            "Add this page to Favorites"
                        },
                        if is_app { Icon::Check } else { Icon::Plus },
                        Action::Favorite(id),
                        theme,
                        cx,
                    ))
                }
                Section::Pinned => row
                    .child(button(
                        "new-folder",
                        "New folder",
                        Icon::Folder,
                        Action::Mode(Mode::Name(Name::NewFolder(None))),
                        theme,
                        cx,
                    ))
                    .child(button(
                        "pin-current",
                        "Pin this tab",
                        Icon::Plus,
                        Action::Tier(id, Tier::Pinned(None)),
                        theme,
                        cx,
                    )),
                Section::Today => {
                    let label = self.workspace.archive_after.label();
                    row.child(
                        button(
                            "auto-archive",
                            "Choose when to archive inactive tabs",
                            Icon::Archive,
                            Action::Mode(Mode::Expiry),
                            theme,
                            cx,
                        )
                        .w_auto()
                        .gap(px(4.))
                        .px(px(5.))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::NORMAL)
                        .child(label),
                    )
                }
            };
        }
        target(row, section, None, theme, cx)
    }

    fn folder_row(
        &self,
        i: usize,
        count: usize,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let f = &self.workspace.current().folders[i];
        let id = f.id;
        let icon = if f.collapsed {
            Icon::Folder
        } else {
            Icon::FolderOpen
        };
        let row = hint(
            item()
                .id(("folder", id))
                .role(Role::Button)
                .debug_selector(move || format!("folder-{i}")),
            f.name.clone(),
            theme,
        )
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(theme.tab_hover)))
        .child(render_icon(icon, 15., theme.accent))
        .child(clip().child(f.name.clone()))
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(theme.muted))
                .child(count.to_string()),
        )
        .child(render_icon(
            if f.collapsed {
                Icon::Chevron
            } else {
                Icon::ChevronDown
            },
            13.,
            theme.muted,
        ))
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(folder) = this
                .workspace
                .current_mut()
                .folders
                .iter_mut()
                .find(|f| f.id == id)
            {
                folder.collapsed = !folder.collapsed;
                this.persist_workspace();
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _, window, cx| {
                this.prompt(Mode::Name(Name::Folder(id)), window, cx);
                cx.stop_propagation();
            }),
        );
        target(row, Section::Pinned, Some(id), theme, cx)
    }

    fn app_tile(
        &self,
        f: &crate::workspace::Favorite,
        index: Option<usize>,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = index.is_some_and(|i| self.tab_scope().sidebar_active(i));
        let compact = self.workspace.experiments.compact_favorites;
        let id = f.id;
        let (label, initial) = favorite_label(f);
        let tile = hint(
            div()
                .id(("favorite", id))
                .role(Role::Button)
                .debug_selector(move || format!("favorite-{id}")),
            label.clone(),
            theme,
        )
        .flex_1()
        .min_w(px(0.))
        .h(px(32.))
        .when(compact, |s| s.justify_center())
        .when(!compact, |s| s.px(px(7.)))
        .rounded(px(8.))
        .flex()
        .items_center()
        .gap(px(6.))
        .cursor_pointer()
        .bg(rgb(if active {
            theme.tab_active
        } else {
            theme.address
        }))
        .when(active, |s| {
            s.shadow_sm().border_1().border_color(rgb(theme.accent))
        })
        .hover(move |s| s.bg(rgb(theme.tab_hover)))
        .child(
            div()
                .size(px(19.))
                .flex_shrink_0()
                .rounded(px(6.))
                .bg(rgb(theme.toolbar))
                .text_color(rgb(theme.accent))
                .font_weight(FontWeight::BOLD)
                .flex()
                .justify_center()
                .items_center()
                .text_size(px(11.))
                .child(initial),
        )
        .when(!compact, |s| {
            s.child(clip().text_size(px(12.)).child(label.clone()))
        })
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

    fn tab_row(&self, i: usize, theme: BrowserTheme, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.tabs[i];
        let id = tab.id;
        let tier = tab.tier;
        let active = self.tab_scope().sidebar_active(i);
        let selected = self.tab_visible(i);
        let s = tab.session.borrow();
        let sleeping = s.is_discarded() || s.is_frozen();
        let title = tab.display_title(&s, &self.workspace);
        let title = title[..title.floor_char_boundary(1024)].to_owned();
        let leading = self.tab_leading(i, &s, selected, theme, cx);
        let text = clip()
            .when(sleeping, |r| r.text_color(rgb(theme.muted)))
            .child(title.clone());
        let text = if tab.pin.is_some() {
            text.id(("pin-title", id))
                .debug_selector(move || format!("pin-title-{i}"))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() == 2 {
                        cx.stop_propagation();
                        this.run_action(Action::Mode(Mode::Name(Name::Pinned(id))), "", window, cx);
                    }
                }))
                .into_any_element()
        } else {
            text.into_any_element()
        };
        let group = gpui::SharedString::from(format!("tab-tools-{id}"));
        let row = hint(
            item()
                .id(("tab", id))
                .role(Role::Button)
                .debug_selector(move || format!("tab-{i}")),
            title.clone(),
            theme,
        )
        .group(group.clone())
        .cursor_pointer()
        .when(matches!(tier, Tier::Pinned(Some(_))), |r| r.pl(px(24.)))
        .when(active, |r| r.bg(rgb(theme.tab_active)).shadow_sm())
        .when(!active, |r| r.hover(move |s| s.bg(rgb(theme.tab_hover))))
        .when(selected && !active, |r| r.bg(rgb(theme.address)))
        .when(self.tab_drop_slot == Some(i), |r| {
            r.border_t_2().border_color(rgb(theme.accent))
        })
        .when(self.tab_drop_slot == Some(i + 1), |r| {
            r.border_b_2().border_color(rgb(theme.accent))
        })
        .when_some(
            self.pane_drop.filter(|(host, _)| *host == id),
            |row, (_, left)| {
                row.bg(rgb(theme.address))
                    .when(left, |r| r.border_l_2())
                    .when(!left, |r| r.border_r_2())
                    .border_color(rgb(theme.accent))
                    .child(render_icon(Icon::Split, 14., theme.accent))
            },
        )
        .child(leading)
        .child(text);
        let row = Self::tab_mouse_actions(row, id, cx);
        let (symbol, label, action) = if tier.fixed() {
            (Icon::More, "Tab actions", Action::Mode(Mode::Tab(id)))
        } else {
            (Icon::TabClose, "Close tab", Action::Close(id))
        };
        let control = button("tab-control", label, symbol, action, theme, cx)
            .size(px(21.))
            .when(!active, |s| {
                s.opacity(0.).group_hover(group, |s| s.opacity(1.))
            });
        let row = drag(row.child(control), id, title, active, theme);
        Self::tab_drop_target(row, i, id, tier, cx)
    }

    fn tab_leading(
        &self,
        i: usize,
        s: &crate::page_guest::TabSession,
        selected: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = &self.tabs[i];
        let id = tab.id;
        let away = tab.pin.as_deref().is_some_and(|p| p.url != s.url());
        let icon = if let Some(page) = &tab.settings {
            page.icon()
        } else if s.is_discarded() || s.is_frozen() {
            Icon::Moon
        } else if s.is_loading() {
            Icon::Clock
        } else if s.url() == START_URL {
            return crate::ui::icons::logo(crate::shell::brand::Logo::Mark, theme.brand(), 15.);
        } else if selected && self.split_active() {
            Icon::Split
        } else {
            Icon::Globe
        };
        if away {
            button(
                "back-to-pin",
                "Back to pinned URL",
                Icon::Back,
                Action::BackToPin(id),
                theme,
                cx,
            )
            .size(px(21.))
            .mx(px(-3.))
            .into_any_element()
        } else {
            render_icon(icon, 15., if selected { theme.accent } else { theme.muted })
                .into_any_element()
        }
    }

    fn tab_mouse_actions(row: Stateful<Div>, id: u64, cx: &mut Context<Self>) -> Stateful<Div> {
        row.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                this.prompt(Mode::Tab(id), window, cx);
                cx.stop_propagation();
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _, window, cx| {
                this.run_action(Action::Close(id), "", window, cx);
                cx.stop_propagation();
            }),
        )
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.run_action(Action::Tab(id), "", window, cx);
        }))
    }

    fn tab_drop_target(
        row: Stateful<Div>,
        i: usize,
        id: u64,
        tier: Tier,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        row.on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let bounds = event.bounds;
                let pos = event.event.position;
                if !bounds.contains(&pos) {
                    return;
                }
                match tab_drop(
                    [
                        f32::from(pos.x - bounds.left()),
                        f32::from(pos.y - bounds.top()),
                    ],
                    [f32::from(bounds.size.width), f32::from(bounds.size.height)],
                    event.drag(cx).id != id && this.peek_parent().is_none(),
                ) {
                    TabDrop::Split { left } => this.set_pane_drop(id, left, cx),
                    placement => this
                        .set_tab_drop_slot(Some(i + usize::from(placement == TabDrop::After)), cx),
                }
            }),
        )
        .on_drop(cx.listener(move |this, d: &DraggedTab, window, cx| {
            if let Some(from) = this.tab_index(d.id)
                && let Some(to) = this.tab_index(id)
                && this.tab_in_scope(from)
                && this.tab_in_scope(to)
            {
                if let Some((host, left)) = this.pane_drop.filter(|(host, _)| *host == id) {
                    this.split_with(host, d.id, left, window, cx);
                } else {
                    this.change_tier(d.id, tier, cx);
                    this.drop_tab_on_item(from, to, window, cx);
                }
            }
        }))
        .into_any_element()
    }
}
