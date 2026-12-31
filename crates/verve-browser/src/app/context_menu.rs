//! 页面线程完成可取消的 DOM 派发后，窗口才显示菜单。菜单保持网页的编辑焦点。

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, KeyDownEvent, MouseDownEvent, MouseMoveEvent, Window, div, px, rgb,
};
use verve_page::ContextMenuParams;

use super::BrowserWindow;
use crate::page_guest::{MenuEdit, TabAction};
pub(super) use crate::shell::context_menu::PageMenu;
use crate::shell::context_menu::{Action, Item, KeyOutcome, MenuContext};
use crate::shell::journal::CopyKind;
use crate::shell::keys::TextClipboard;
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;
use crate::url_bar::is_allowed_navigation;

const WIDTH: f32 = 236.;
const ROW: f32 = 28.;
const MARGIN: f32 = 6.;

impl BrowserWindow {
    pub(super) fn open_page_menu(
        &mut self,
        params: Box<ContextMenuParams>,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        let tab = &self.tabs[self.active];
        if self.interaction_blocked()
            || !tab
                .view
                .read(cx)
                .focus_handle()
                .is_some_and(|f| f.is_focused(window))
        {
            return false;
        }
        let session = tab.session.borrow();
        let context = MenuContext {
            tab: tab.id,
            generation: session.generation(),
            little: self.little.is_some(),
            preview: self.peek_parent().is_some(),
            fullscreen: self.dom_fullscreen,
            can_back: session.can_back(),
            can_forward: session.can_forward(),
            loading: session.is_loading(),
            boosts: crate::boosts::BoostEditor::available(&session),
            search: self.workspace.search_engine,
            #[cfg(feature = "renderer-process")]
            renderer_pid: crate::shell::context_menu::show_renderer_pid()
                .then(|| session.renderer_pid())
                .flatten(),
        };
        self.page_menu = Some(PageMenu::new(params, context));
        true
    }

    fn menu_is_current(&self, menu: &PageMenu, window: &Window, cx: &Context<Self>) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| {
            menu.belongs_to(tab.id, tab.session.borrow().generation())
                && tab
                    .view
                    .read(cx)
                    .focus_handle()
                    .is_some_and(|f| f.is_focused(window))
        })
    }

    fn choose_menu_item(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        use Action::*;
        let Some(menu) = self.page_menu.take() else {
            return;
        };
        cx.notify();
        if !self.menu_is_current(&menu, window, cx) || self.interaction_blocked() {
            return;
        }
        let Some((action, params)) = menu.choose(index) else {
            return;
        };
        match action {
            Back => self.go_back(window, cx),
            Forward => self.go_forward(window, cx),
            Reload => self.reload_or_stop(window, cx),
            #[cfg(feature = "renderer-process")]
            CopyRendererPid(pid) => cx.write_text(pid.to_string()),
            CopyPageScreenshot => self.copy_page(CopyKind::Screenshot, cx),
            CopyLink | CopyMedia => {
                if let Some(text) = action.address(&params) {
                    cx.write_text(text);
                }
            }
            SaveLink | SaveMedia => {
                let session = &self.tabs[self.active].session;
                let source = action.opening(&params).source;
                let request = action
                    .address(&params)
                    .and_then(|url| session.borrow().save(url, &source));
                if let Some(request) = request {
                    self.page_download(self.active, request, false);
                }
            }
            OpenLink | OpenMedia | Peek | Search(_) => {
                if let Some(url) = action.address(&params).filter(|u| is_allowed_navigation(u)) {
                    let opening = action.opening(&params);
                    let action = if action == Peek {
                        TabAction::Peek { url, opening }
                    } else {
                        TabAction::OpenTab { url, opening }
                    };
                    self.open_from_page(self.tabs[self.active].id, action, window, cx);
                }
            }
            StyleElement => self.style_element_at([params.x, params.y], window, cx),
            #[cfg(feature = "devtools")]
            Console => {
                self.set_devtools_open(Some(true), window, cx);
            }
            Undo | Redo | Delete | Copy | Cut | Paste | SelectAll => {
                let edit = match action {
                    Undo => MenuEdit::Undo,
                    Redo => MenuEdit::Redo,
                    Delete => MenuEdit::Delete,
                    Copy => MenuEdit::Copy,
                    Cut => MenuEdit::Cut,
                    Paste => {
                        let data = verve_webview::clipboard::read(cx);
                        if data == verve_dom::ClipboardData::default() {
                            return;
                        }
                        MenuEdit::Paste(Box::new(data))
                    }
                    _ => MenuEdit::SelectAll,
                };
                self.tabs[self.active]
                    .session
                    .borrow()
                    .edit_from_menu(params, edit);
            }
        }
    }

    pub(super) fn capture_menu_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.prevent_default();
        cx.stop_propagation();
        let Some(menu) = &mut self.page_menu else {
            return;
        };
        match menu.on_key(event.into()) {
            KeyOutcome::Dismiss => self.page_menu = None,
            KeyOutcome::Choose(index) => self.choose_menu_item(index, window, cx),
            KeyOutcome::Refresh => {}
            KeyOutcome::Ignore => return,
        }
        cx.notify();
    }

    fn page_menu_item(
        i: usize,
        item: &Item,
        selected: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let caption = match item.caption() {
            std::borrow::Cow::Borrowed(label) => gpui::SharedString::from(label),
            std::borrow::Cow::Owned(label) => gpui::SharedString::from(label),
        };
        let mut row = div()
            .id(("page-menu-item", i))
            .debug_selector(move || format!("page-menu-item-{i}"))
            .role(gpui::Role::MenuItem)
            .aria_disabled(!item.enabled)
            .aria_label(caption.clone())
            .h(px(ROW))
            .px(px(10.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .child(div().min_w_0().truncate().child(caption));
        if item.enabled {
            row = row
                .when(selected, |row| row.bg(rgb(theme.tab_active)))
                .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
                    if let Some(menu) = &mut this.page_menu
                        && menu.hover(i)
                    {
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.choose_menu_item(i, window, cx);
                    cx.stop_propagation();
                }));
        } else {
            row = row.opacity(0.45);
        }
        row.into_any_element()
    }

    pub(super) fn render_page_menu(
        &mut self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let menu = self.page_menu.as_ref()?;
        if !self.menu_is_current(menu, window, cx) {
            self.page_menu = None;
            return None;
        }
        let [left, top] = self.tabs[self.active]
            .view
            .read(cx)
            .read_handle()
            .window_origin();
        let size = window.viewport_size();
        let width = WIDTH.min((f32::from(size.width) - 2. * MARGIN).max(1.));
        let height = menu
            .items()
            .iter()
            .map(|item| ROW + if item.separator { 9. } else { 0. })
            .sum::<f32>()
            + 2. * MARGIN;
        let position = |at: f32, extent: f32, limit: f32| {
            at.clamp(MARGIN, (limit - extent - MARGIN).max(MARGIN))
        };
        let x = position(left + menu.params().x, width, size.width.into());
        let y = position(top + menu.params().y, height, size.height.into());
        let mut panel = div()
            .id("page-context-menu")
            .debug_selector(|| "page-context-menu".into())
            .role(gpui::Role::Menu)
            .occlude()
            .absolute()
            .top(px(y))
            .left(px(x))
            .w(px(width))
            .max_h(px((f32::from(size.height) - 2. * MARGIN).max(1.)))
            .overflow_y_scroll()
            .p(px(MARGIN - 1.))
            .rounded(px(10.))
            .shadow_lg()
            .border_1()
            .border_color(rgb(theme.border))
            .bg(rgb(theme.toolbar))
            .text_size(px(13.));
        for (i, item) in menu.items().iter().enumerate() {
            if item.separator {
                panel = panel.child(div().my(px(4.)).mx(px(6.)).h(px(1.)).bg(rgb(theme.border)));
            }
            panel = panel.child(Self::page_menu_item(
                i,
                item,
                menu.selected() == Some(i),
                theme,
                cx,
            ));
        }
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size_full()
                .child(modal_shield())
                .child(
                    div()
                        .absolute()
                        .size_full()
                        .occlude()
                        .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.page_menu = None;
                            cx.notify();
                            cx.stop_propagation();
                        })),
                )
                .child(panel)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests;
