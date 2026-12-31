//! 将共享组件布局接到原生浏览器。只有完成编辑或执行独立菜单命令时才更新工作区。
use gpui::{Context, KeyDownEvent, Window};

use super::commands::{Action, Mode};
use super::{BrowserWindow, Dock, Edit, KeyInput, WindowLayout};
use crate::shell::components::{Component, Config, Resolved};
use crate::shell::keys::TextClipboard;
use crate::ui::components::{LayoutHost, TabAction};

impl BrowserWindow {
    pub(super) fn saved_component_config(&self) -> Config {
        let mut config = self.workspace.component_config();
        config.left_open = self.sidebar_open;
        config.left_width = self.sidebar_width;
        config
    }

    pub(super) fn component_config(&self) -> Config {
        let mut config = self.saved_component_config();
        if let Some(drag) = &self.resizing_sidebar {
            match drag.dock {
                Dock::Left => config.left_width = drag.width,
                Dock::Right => config.right_width = drag.width,
                Dock::Top => {}
            }
        }
        config
    }

    pub(super) fn resolved_components(&self, window: &Window) -> Resolved {
        let size = window.viewport_size();
        let available = (
            size.width.into(),
            (f32::from(size.height) - self.devtools_reserved_height()).max(0.),
        );
        // 页面合成和分屏拖动都会读取几何，常规帧无需复制布局数组。
        let config = &self.workspace.components;
        if self.resizing_sidebar.is_none()
            && config.left_open == self.sidebar_open
            && config.left_width == self.sidebar_width
        {
            config.resolve(available)
        } else {
            self.component_config().resolve(available)
        }
    }

    pub(super) fn window_layout(&self, window: &Window) -> WindowLayout {
        let mut layout = WindowLayout {
            fullscreen: self.dom_fullscreen,
            tools_height: self.devtools_reserved_height(),
            ..Default::default()
        };
        if !self.dom_fullscreen && self.little.is_none() {
            let resolved = self.resolved_components(window);
            layout.sidebar = resolved.left;
            layout.right_sidebar = resolved.right;
            layout.top_extra = resolved.top_extra();
        }
        layout
    }

    pub(super) fn component_overlay_open(&self) -> bool {
        self.component_editor.editing() || self.component_editor.menu.is_some()
    }

    fn layout_available(&self) -> bool {
        self.little.is_none()
            && !self.dom_fullscreen
            && self.peek_parent().is_none()
            && (self.component_overlay_open() || !self.interaction_blocked())
    }

    pub(super) fn dismiss_component_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.component_editor.menu.is_some() {
            self.apply_layout_edit(Edit::CloseMenu, window, cx);
        }
    }

    fn focus_components(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.component_focus.is_focused(window) {
            self.component_return_focus = self
                .tabs
                .get(self.active)
                .zip(window.focused(cx))
                .map(|(tab, focus)| (tab.id, focus.downgrade()));
            window.focus(&self.component_focus, cx);
        }
    }

    fn return_from_components(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 菜单中移动地址栏仍保留输入草稿。已隐藏的控件或已关闭的标签不能接收焦点。
        if let Some((id, focus)) = self.component_return_focus.take()
            && self.tabs.get(self.active).is_some_and(|tab| tab.id == id)
            && let Some(focus) = focus.upgrade()
            && (focus != self.address_focus || self.address_available(window))
        {
            window.focus(&focus, cx);
        } else {
            self.focus_active_page(window, cx);
        }
    }

    pub(super) fn apply_layout_edit(
        &mut self,
        edit: Edit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_open = self.component_overlay_open();
        if edit == Edit::PasteAddress {
            if !self.component_editor.take_address_paste() {
                return;
            }
            self.component_return_focus = None;
            if self.url_editor.is_editing() {
                window.focus(&self.address_focus, cx);
            } else {
                self.focus_address_bar(window, cx);
            }
            if let Some(text) = cx.read_text() {
                self.url_editor.insert(&text);
            }
            cx.notify();
            return;
        }
        let current = self.saved_component_config();
        if let Some(config) = self.component_editor.apply(edit, &current) {
            self.sidebar_open = config.left_open;
            self.sidebar_width = config.left_width;
            self.workspace.set_component_config(config);
            self.sidebar_hover = Default::default();
            self.reveal_tab = true;
            self.set_tab_drop_slot(None, cx);
            self.sync_active_viewport(window, cx);
            self.persist_workspace();
        }
        if self.component_overlay_open() {
            self.focus_components(window, cx);
        } else if was_open {
            cx.stop_active_drag(window);
            self.return_from_components(window, cx);
        }
        cx.notify();
    }

    pub(super) fn capture_layout_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = KeyInput::from(event);
        if key.repeats_layout_action()
            && (self.component_overlay_open() || self.menu_key.as_deref() == Some(key.key))
        {
            window.prevent_default();
            cx.stop_propagation();
            return true;
        }
        if self.component_overlay_open() {
            let input = if key.shift && key.key == "tab" {
                "shift-tab"
            } else {
                key.key
            };
            if let Some(edit) = self.component_editor.key(input) {
                self.apply_layout_edit(edit, window, cx);
            } else {
                // 方向键只更新菜单选择，不产生布局命令。
                cx.notify();
            }
        } else if key.accel()
            && key.shift
            && !key.alt
            && key.key.eq_ignore_ascii_case("u")
            && self.layout_available()
            && !cx.has_active_drag()
        {
            if !key.held {
                self.apply_layout_edit(Edit::Start, window, cx);
            }
        } else {
            return false;
        }
        self.menu_key = Some(event.keystroke.key.clone());
        window.prevent_default();
        cx.stop_propagation();
        true
    }
}

impl LayoutHost for BrowserWindow {
    type TabId = u64;

    fn layout_editor(&mut self) -> &mut crate::shell::components::Editor {
        &mut self.component_editor
    }

    fn edit_layout(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout_available()
            || (self.component_editor.menu.is_some()
                && matches!(edit, Edit::PasteAddress | Edit::CloseMenu))
        {
            self.apply_layout_edit(edit, window, cx);
        }
    }

    fn layout_menu(
        &mut self,
        target: Option<Component>,
        position: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cx.has_active_drag() {
            return;
        }
        if target == Some(Component::Address) && !self.interaction_blocked() && !self.dom_fullscreen
        {
            let config = self
                .layout_available()
                .then(|| self.saved_component_config());
            self.component_editor
                .open_address_menu(position, config.as_ref());
        } else if self.layout_available() {
            let config = self.saved_component_config();
            self.component_editor.open_menu(target, position, &config);
        } else {
            return;
        }
        self.focus_components(window, cx);
        cx.notify();
    }

    fn tab_action(&mut self, action: TabAction<u64>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.layout_available() || self.component_overlay_open() {
            return;
        }
        // 事件可能来自空间切换或关闭页面之前的一帧。按稳定 ID 复核，不操作别的空间。
        let (id, action) = match action {
            TabAction::Select(id) => (id, Action::Tab(id)),
            TabAction::Close(id) => (id, Action::Close(id)),
            TabAction::Menu(_, id) => (id, Action::Mode(Mode::Tab(id))),
            TabAction::New => return self.command_bar(window, cx),
        };
        if self
            .tab_index(id)
            .is_some_and(|index| self.tab_in_scope(index))
        {
            self.run_action(action, "", window, cx);
        }
    }
}
