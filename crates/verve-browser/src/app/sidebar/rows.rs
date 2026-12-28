use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, DragMoveEvent, FontWeight, MouseButton, MouseDownEvent,
    Role, Stateful, div, px, rgb, rgba,
};

use super::{
    Action, BrowserTheme, BrowserWindow, GUTTER, Icon, MenuKind, Mode, Name, button, clip, control,
    hint, render_icon, space_icon,
};
use crate::shell::components::TOP_ROW_HEIGHT;
use crate::shell::sidebar::{ITEM_HEIGHT, ROW_HEIGHT, Row, Section, TabDrop, tab_drop};
use crate::ui::chrome::{DraggedTab, DraggedTabPreview};
use crate::ui::icons::site_symbol;
use crate::url_bar::START_URL;
use crate::workspace::Tier;

mod split;
#[cfg(test)]
mod tests;
mod tiles;

const INDENT: f32 = 12.;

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
        .h(px(ITEM_HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(10.))
        .pl(px(9.))
        .pr(px(4.))
        .text_size(px(13.5))
}

impl BrowserWindow {
    pub(in crate::app) fn sidebar_rows(&self) -> Vec<Row> {
        self.tab_scope().sidebar_rows()
    }

    pub(super) fn sidebar_row(
        &self,
        row: Row,
        width: f32,
        horizontal: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let contents = match row {
            Row::Header(Section::Favorites, _) => self.quick_tiles(theme, cx).into_any_element(),
            Row::Header(Section::Pinned, _) => self.space_title(theme, cx).into_any_element(),
            Row::Header(Section::Today, _) => self.today(horizontal, theme, cx).into_any_element(),
            Row::Apps(i, instances) => self
                .favorite_tiles(i, &instances, theme, cx)
                .into_any_element(),
            Row::Folder(i, count) => self.folder_row(i, count, theme, cx).into_any_element(),
            Row::Split(group) => self.split_row(group, width, theme, cx).into_any_element(),
            Row::Tab(i) => self.tab_row(i, theme, cx),
        };
        div()
            .w_full()
            .h(px(if horizontal {
                TOP_ROW_HEIGHT
            } else {
                ROW_HEIGHT
            }))
            .px(px(GUTTER))
            .flex()
            .items_center()
            .child(contents)
    }

    fn space_title(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Stateful<Div> {
        let space = self.workspace.current();
        let profile = self.workspace.profile_name(space.profile);
        let description = format!("{} · {profile}", space.name);
        let title = control("manage-spaces", description, theme)
            .flex_1()
            .min_w(px(0.))
            .h(px(30.))
            .px(px(8.))
            .gap(px(7.))
            .child(render_icon(space_icon(space), 15., theme.accent))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(rgb(theme.muted))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(space.name.clone()),
            )
            .child(render_icon(Icon::ChevronDown, 12., theme.muted))
            .child(div().flex_1())
            .on_click(cx.listener(|this, _, window, cx| {
                this.prompt(Mode::Spaces, window, cx);
            }));
        let row = item()
            .id("pinned")
            .debug_selector(|| "pinned".into())
            .px(px(0.))
            .gap(px(0.))
            .child(title)
            .child(self.menu_button(MenuKind::Theme, theme, cx))
            .child(button(
                "new-folder",
                "New folder",
                Icon::Folder,
                Action::Mode(Mode::Name(Name::NewFolder(None))),
                theme,
                cx,
            ));
        target(row, Section::Pinned, None, theme, cx)
    }

    fn today(
        &self,
        horizontal: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let shortcut = if cfg!(target_os = "macos") {
            "New Tab · ⌘ T"
        } else {
            "New Tab · Ctrl T"
        };
        let create = control("new-tab", shortcut, theme)
            .flex_1()
            .min_w(px(0.))
            .h(px(ITEM_HEIGHT))
            .px(px(9.))
            .gap(px(8.))
            .text_size(px(13.5))
            .text_color(rgb(theme.muted))
            .child(render_icon(Icon::Plus, 17., theme.muted))
            .child(clip().child("New Tab"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.prompt(Mode::Search, window, cx);
            }));
        let row = div()
            .id("today")
            .debug_selector(|| "today".into())
            .flex()
            .items_center()
            .w_full()
            .h(px(if horizontal { ITEM_HEIGHT } else { ROW_HEIGHT }))
            .relative()
            .when(!horizontal, |r| {
                r.pt(px(5.)).child(
                    div()
                        .absolute()
                        .left(px(9.))
                        .right(px(9.))
                        .top(px(2.))
                        .h(px(1.))
                        .bg(rgba((theme.muted << 8) | 0x2b)),
                )
            })
            .child(create)
            .child(button(
                "auto-archive",
                format!("Auto-archive · {}", self.workspace.archive_after.label()),
                Icon::Archive,
                Action::Mode(Mode::Expiry),
                theme,
                cx,
            ));
        target(row, Section::Today, None, theme, cx)
    }

    fn folder_row(
        &self,
        i: usize,
        count: usize,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let space = self.workspace.current();
        let f = &space.folders[i];
        let id = f.id;
        let icon = if f.collapsed {
            Icon::Folder
        } else {
            Icon::FolderOpen
        };
        let row = hint(
            item()
                .pl(px(9. + INDENT * space.folder_depth(id) as f32))
                .id(("folder", id))
                .role(Role::Button)
                .debug_selector(move || format!("folder-{i}")),
            f.name.clone(),
            theme,
        )
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(theme.tab_hover)))
        .child(render_icon(icon, 16., theme.accent))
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
                this.prompt(Mode::ManageFolder(id), window, cx);
                cx.stop_propagation();
            }),
        );
        target(row, Section::Pinned, Some(id), theme, cx)
    }

    fn sidebar_title(&self, i: usize, session: &crate::page_guest::TabSession) -> String {
        let title = self.tabs[i].display_title(session, &self.workspace);
        title[..title.floor_char_boundary(1024)].to_owned()
    }

    fn tab_row(&self, i: usize, theme: BrowserTheme, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.tabs[i];
        let id = tab.id;
        let tier = tab.tier;
        let depth = match tier {
            Tier::Pinned(Some(folder)) => self.workspace.current().folder_depth(folder) + 1,
            _ => 0,
        };
        let active = self.tab_scope().sidebar_active(i);
        let selected = self.tab_visible(i);
        let s = tab.session.borrow();
        let sleeping = s.is_discarded() || s.is_frozen();
        let title = self.sidebar_title(i, &s);
        let leading = self.tab_leading(i, &s, selected, theme, cx);
        let text = clip()
            .when(active, |r| r.font_weight(FontWeight::MEDIUM))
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
        .pl(px(9. + INDENT * depth as f32))
        .when(active, |r| r.bg(rgb(theme.tab_active)).shadow_sm())
        .when(!active, |r| r.hover(move |s| s.bg(rgb(theme.tab_hover))))
        .when(selected && !active, |r| {
            r.bg(rgba((theme.accent << 8) | 0x16))
        })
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
        let row = Self::tab_mouse_actions(row, id, false, cx);
        let (symbol, label, action) = if tier.fixed() {
            (Icon::More, "Tab actions", Action::Mode(Mode::Tab(id)))
        } else {
            (Icon::TabClose, "Close tab", Action::Close(id))
        };
        let control = button("tab-control", label, symbol, action, theme, cx)
            .size(px(21.))
            .opacity(0.)
            .group_hover(group, |s| s.opacity(1.));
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
        if tab.pin.as_deref().is_some_and(|p| p.url != s.url()) {
            return button(
                "back-to-pin",
                "Back to pinned URL",
                Icon::Back,
                Action::BackToPin(id),
                theme,
                cx,
            )
            .size(px(22.))
            .mx(px(-3.))
            .into_any_element();
        }
        self.site_icon(i, s, selected, theme)
    }

    fn site_icon(
        &self,
        i: usize,
        s: &crate::page_guest::TabSession,
        selected: bool,
        theme: BrowserTheme,
    ) -> AnyElement {
        let icon = if let Some(page) = &self.tabs[i].settings {
            page.icon()
        } else if s.is_loading() {
            Icon::Clock
        } else if s.url() == START_URL {
            return crate::ui::icons::logo(crate::shell::brand::Logo::Mark, theme.brand(), 16.);
        } else if s.url().starts_with("https://") || s.url().starts_with("http://") {
            return site_symbol(s.url(), s.title(), self.dark, 16.);
        } else if s.is_discarded() || s.is_frozen() {
            Icon::Moon
        } else {
            Icon::Globe
        };
        render_icon(icon, 16., if selected { theme.accent } else { theme.muted }).into_any_element()
    }

    fn tab_mouse_actions(
        row: Stateful<Div>,
        id: u64,
        rename_cell: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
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
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            let action = if rename_cell && event.click_count() == 2 {
                Action::Mode(Mode::Name(Name::Pinned(id)))
            } else {
                Action::Tab(id)
            };
            this.run_action(action, "", window, cx);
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
