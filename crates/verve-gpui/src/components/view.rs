//! 复用浏览器控件。Electron 的页面实体和导航权限始终由原来的窗口持有。

mod resize;
mod tabs;
#[cfg(all(test, debug_assertions))]
mod tests;
mod toolbar;
#[cfg(test)]
mod visual;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, Window,
    WindowAppearance, div, px, rgb,
};
use verve_browser::address_bar::AddressKeyOutcome;
use verve_browser::shell::components::{Component, Config, Dock, Edit, Resolved, TOP_ROW_HEIGHT};
use verve_browser::shell::keys::KeyInput;
use verve_browser::shell::line::{LineEditor, LineUpdate};
use verve_browser::ui::address_bar::Address;
use verve_browser::ui::components::{self, LayoutHost, TabAction};
use verve_browser::ui::keys::handle_key;
use verve_browser::ui::line_input::LineHost;
use verve_browser::ui::theme::BrowserTheme as Theme;
use verve_browser::workspace::SpaceColor;
use verve_electron::msg::BrowserAction as Action;

use super::ChromeRoot;
pub(super) use resize::Resize;

fn shown(config: &Config, frame: &Resolved, top: f32, item: Component) -> bool {
    config.is_visible(item)
        && match config.dock(item) {
            Dock::Left => frame.left.is_some(),
            Dock::Right => frame.right.is_some(),
            Dock::Top => top > 0.,
        }
}

impl LineHost<Address> for ChromeRoot {
    fn line(&self, _: Address) -> &LineEditor {
        self.url_editor.line()
    }

    fn edit_line(&mut self, _: Address) -> &mut LineEditor {
        self.url_editor.edit()
    }

    fn line_updated(&mut self, _: Address, _: LineUpdate, _: &mut Window, cx: &mut Context<Self>) {
        self.reveal_address();
        cx.notify();
    }
}

impl LayoutHost for ChromeRoot {
    type TabId = String;

    fn layout_editor(&mut self) -> &mut verve_browser::shell::components::Editor {
        &mut self.editor
    }

    fn edit_layout(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = &self.config else { return };
        if self.editor.editing()
            && matches!(edit, Edit::Cancel | Edit::Done)
            && window.is_window_active()
        {
            cx.stop_active_drag(window);
        }
        if let Some(layout) = self.editor.apply(edit, config) {
            self.commit(layout, cx);
        }
        if self.modal() {
            self.focus_layout(window, cx);
        } else if self.layout_focus.is_focused(window) {
            if std::mem::take(&mut self.resume_address) && self.address_available(window) {
                self.reveal_address();
                window.focus(&self.address_focus, cx);
            } else {
                self.focus_page(window, cx);
            }
        } else {
            self.resume_address = false;
        }
        cx.notify();
    }

    fn layout_menu(
        &mut self,
        target: Option<Component>,
        position: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(config) = &self.config
            && !cx.has_active_drag()
        {
            self.editor.open_menu(target, position, config);
            self.focus_layout(window, cx);
            cx.notify();
        }
    }

    fn tab_action(
        &mut self,
        action: TabAction<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.config.is_none() || self.modal() || self.resizing.is_some() {
            return;
        }
        // 帧绘制后，主进程可能已经替换了标签列表。只接受仍存在的目标。
        if let TabAction::Select(id) | TabAction::Close(id) = &action
            && !(id.is_empty() && self.tabs.tabs.is_empty())
            && !self.tabs.tabs.iter().any(|t| &t.id == id)
        {
            return;
        }
        let action = match action {
            TabAction::Menu(target, _) => {
                let p = window.mouse_position();
                return self.layout_menu(Some(target), (p.x.into(), p.y.into()), window, cx);
            }
            TabAction::New => Action::NewTab,
            // 空 id 只代表没有显式提供标签时当前窗口自己的 WebContents。
            TabAction::Select(id) if id.is_empty() => return self.focus_page(window, cx),
            TabAction::Close(id) if id.is_empty() => Action::Command("close".into()),
            TabAction::Select(id) => Action::SelectTab(id),
            TabAction::Close(id) => Action::CloseTab(id),
        };
        self.focus_page(window, cx);
        self.send(action);
    }
}

impl ChromeRoot {
    fn address_available(&self, window: &Window) -> bool {
        self.config.as_ref().is_some_and(|config| {
            let size = window.viewport_size();
            let frame = config.resolve((size.width.into(), size.height.into()));
            shown(
                config,
                &frame,
                frame.electron_top_height(size.height.into()),
                Component::Address,
            )
        })
    }

    fn focus_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.layout_focus.is_focused(window) {
            self.resume_address =
                self.address_focus.is_focused(window) && self.url_editor.is_editing();
            self.focus_control(&self.layout_focus, window, cx);
        }
    }

    fn modal(&self) -> bool {
        self.editor.editing() || self.editor.menu.is_some()
    }

    fn focus_control(
        &self,
        focus: &gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if focus.is_focused(window) {
            return;
        }
        // 网页上打开的表单弹层不能在关闭布局菜单后继续拦截输入。
        self.page.update(cx, |page, cx| {
            if page.close_popup() {
                cx.notify();
            }
        });
        window.focus(focus, cx);
    }

    fn shell_menu(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.layout_menu(None, (e.position.x.into(), e.position.y.into()), window, cx);
        cx.stop_propagation();
    }

    fn reveal_address(&self) {
        let Some(config) = &self.config else { return };
        let dock = config.dock(Component::Address);
        // 每组对应一个直接子项。仅末尾的 Spaces 有弹性占位，不影响地址栏的索引。
        if let Some(row) = config
            .visible(dock)
            .position(|item| item == Component::Address)
        {
            self.address_scroll.scroll_to_item(row);
        }
    }

    fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.url_editor.focus_select_all(&self.page_info.url);
        self.reveal_address();
        self.focus_control(&self.address_focus, window, cx);
        cx.notify();
    }

    fn address_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = handle_key(&mut self.url_editor, event, cx);
        match outcome {
            AddressKeyOutcome::Propagate => return,
            AddressKeyOutcome::Handled => self.reveal_address(),
            AddressKeyOutcome::Submit(_) | AddressKeyOutcome::Cancel => {
                // 主进程可能拒绝导航。在收到已提交地址前，恢复真实页面的 URL。
                self.url_editor.reset_to(&self.page_info.url);
                self.menu_key = Some(event.keystroke.key.clone());
                self.focus_page(window, cx);
                if let AddressKeyOutcome::Submit(input) = outcome
                    && !input.trim().is_empty()
                {
                    self.send(Action::Navigate(input));
                }
            }
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn capture_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = KeyInput::from(event);
        // 首次按键可能已经关闭了菜单。长按不能继续操作下层编辑器或网页。
        if key.repeats_layout_action()
            && (self.modal() || self.menu_key.as_deref() == Some(key.key))
        {
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.resizing.is_some() {
            if key.key == "escape" {
                self.resizing = None;
            }
        } else if self.modal() {
            let key = if key.shift && key.key == "tab" {
                "shift-tab"
            } else {
                key.key
            };
            if let Some(edit) = self.editor.key(key) {
                self.edit_layout(edit, window, cx);
            }
        } else if key.accel()
            && !key.alt
            && key.shift
            && key.key.eq_ignore_ascii_case("u")
            && !cx.has_active_drag()
        {
            if !key.held {
                self.edit_layout(Edit::Start, window, cx);
            }
        } else if key.accel()
            && !key.alt
            && !key.shift
            && key.key == "l"
            && self.address_available(window)
        {
            self.focus_address(window, cx);
        } else {
            self.menu_key = None;
            return;
        }
        self.menu_key = Some(key.key.into());
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }
}

struct Panels<'a> {
    root: &'a ChromeRoot,
    config: &'a Config,
    theme: Theme,
    navigation: bool,
    handle: Option<Component>,
}

impl Panels<'_> {
    fn component(
        &self,
        item: Component,
        dock: Dock,
        window: &Window,
        cx: &mut Context<ChromeRoot>,
    ) -> AnyElement {
        use Component::*;
        match item {
            Navigation | Address | Spaces | Tools => self.toolbar(item, dock, window, cx),
            _ if item == TabBar || dock == Dock::Top => self.horizontal(item, cx),
            _ => self.vertical(item, cx),
        }
    }

    fn side(
        &self,
        dock: Dock,
        width: f32,
        window: &Window,
        cx: &mut Context<ChromeRoot>,
    ) -> AnyElement {
        let id = if dock == Dock::Left {
            "workspace-sidebar"
        } else {
            "workspace-sidebar-right"
        };
        let mut body = div()
            .id(id)
            .debug_selector(move || id.into())
            .flex()
            .flex_col()
            .h_full()
            .min_w(px(0.))
            .flex_1()
            .bg(rgb(self.theme.chrome))
            .overflow_y_scroll()
            .when(self.config.dock(Component::Address) == dock, |column| {
                column.track_scroll(&self.root.address_scroll)
            });
        let mut items = self.config.visible(dock).peekable();
        while let Some(item) = items.next() {
            if item == Component::Spaces && items.peek().is_none() {
                body = body.child(div().flex_1());
            }
            body = body.child(self.component(item, dock, window, cx));
        }
        let grip = components::grip(dock, resize::GRIP, self.theme, ChromeRoot::begin_resize, cx);
        let row = div()
            .flex()
            .h_full()
            .w(px(width))
            .on_mouse_down(MouseButton::Right, cx.listener(ChromeRoot::shell_menu))
            .flex_shrink_0()
            .bg(rgb(self.theme.chrome));
        if dock == Dock::Left {
            row.child(body).child(grip)
        } else {
            row.child(grip).child(body)
        }
        .into_any_element()
    }

    fn center(&self, top: f32, window: &Window, cx: &mut Context<ChromeRoot>) -> gpui::Div {
        let mut center = div().flex().flex_col().flex_1().min_w(px(0.)).h_full();
        if top > 0. {
            let bar = div()
                .id("top-components")
                .w_full()
                .h(px(top))
                .flex()
                .flex_col()
                .flex_shrink_0()
                .overflow_y_scroll()
                .when(self.config.dock(Component::Address) == Dock::Top, |bar| {
                    bar.track_scroll(&self.root.address_scroll)
                })
                .bg(rgb(self.theme.chrome))
                .children(
                    self.config
                        .visible(Dock::Top)
                        .map(|c| self.component(c, Dock::Top, window, cx)),
                );
            center = center.child(bar);
        }
        center.child(
            div()
                .relative()
                .debug_selector(|| "electron-page".into())
                .w_full()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .child(self.root.page.clone()),
        )
    }
}

impl Render for ChromeRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_overlay();
        let Some(config) = &self.config else {
            return self.page.clone().into_any_element();
        };
        let size = window.viewport_size();
        let frame = config.resolve((size.width.into(), size.height.into()));
        let top = frame.electron_top_height(size.height.into());
        // 缩窄窗口可能临时收起正在编辑的地址栏。焦点不能留在被卸载的控件上。
        let address_shown = shown(config, &frame, top, Component::Address);
        self.resume_address &=
            address_shown && self.modal() && self.layout_focus.is_focused(window);
        if self.address_focus.is_focused(window) && !address_shown {
            self.focus_page(window, cx);
        }
        if self.url_editor.is_editing()
            && !self.address_focus.is_focused(window)
            && !self.resume_address
        {
            self.url_editor.reset_to(&self.page_info.url);
        }
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let theme = Theme::new(dark).tinted(SpaceColor::Pine, dark);
        // 把入口安放在真正可见的组件里。全部隐藏时不占用网页，快捷键仍可恢复。
        let handle = [
            Component::Tools,
            Component::Navigation,
            Component::Spaces,
            Component::Address,
            Component::Tabs,
            Component::Favorites,
            Component::Pinned,
            Component::TabBar,
        ]
        .into_iter()
        .find(|&c| shown(config, &frame, top, c));
        let panels = Panels {
            root: self,
            config,
            theme,
            navigation: shown(config, &frame, top, Component::Navigation),
            handle,
        };
        let center = panels.center(top, window, cx);
        div()
            .id("electron-browser")
            .size_full()
            .relative()
            .flex()
            .overflow_hidden()
            .track_focus(&self.layout_focus)
            .capture_key_down(cx.listener(Self::capture_key))
            .capture_key_up(cx.listener(|root, event: &KeyUpEvent, _, cx| {
                if root.menu_key.as_ref() == Some(&event.keystroke.key) {
                    root.menu_key = None;
                    cx.stop_propagation();
                } else if root.modal() || root.url_editor.is_editing() {
                    cx.stop_propagation();
                }
            }))
            .child(self.resize_events(cx))
            .children(frame.left.map(|w| panels.side(Dock::Left, w, window, cx)))
            .child(center)
            .children(frame.right.map(|w| panels.side(Dock::Right, w, window, cx)))
            .children(self.resize_guide(window, theme))
            .children(components::overlay(&self.editor, theme, window, cx))
            .into_any_element()
    }
}
