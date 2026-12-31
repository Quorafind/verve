//! 窗口层只处理焦点与提交时机。组件顺序、显隐、菜单和键盘导航共用同一份编辑模型。

use rune::Tx;
use verve_browser::shell::components::{Component, Config, Dock, Edit, Resolved};
use verve_browser::shell::keys::KeyInput;

use super::browser::Browser;

/// 顶部的工具可借用原生标题栏，其他组件必须有实际挂载的滚动行。
pub(super) fn mounted(config: &Config, frame: &Resolved, c: Component, hover: bool) -> bool {
    config.is_visible(c)
        && match config.dock(c) {
            Dock::Left => frame.left.is_some() || hover,
            Dock::Right => frame.right.is_some(),
            Dock::Top => {
                (c == Component::Tools && frame.tools)
                    || (frame.top_extra() > 0. && frame.top.contains(&c))
            }
        }
}

impl Browser {
    /// 编辑器持有单独的草稿。背景页面保持原来的视口，避免每次拖放都触发网页重排。
    pub(super) fn component_config(&self) -> &Config {
        self.sidebar_drag
            .as_ref()
            .map_or(&self.workspace.components, |drag| &drag.preview)
    }

    pub(super) fn resolved_components(&self) -> Resolved {
        self.component_layout(self.window_size).0
    }

    pub(super) fn component_visible(&self, component: Component) -> bool {
        if self.fullscreen || self.is_little() {
            return false;
        }
        mounted(
            self.component_config(),
            &self.resolved_components(),
            component,
            self.sidebar_hover,
        )
    }

    pub(super) fn layout_open(&self) -> bool {
        !self.fullscreen && (self.layout_editor.editing() || self.layout_editor.menu.is_some())
    }

    pub(super) fn open_layout_menu(&mut self, target: Option<Component>, position: (f32, f32)) {
        if target == Some(Component::Address)
            && self.window_active
            && !self.fullscreen
            && !self.switcher_open()
            && !self.basic_interaction_blocked()
            && !self.address.line().is_composing()
        {
            let config = (!self.is_little()).then_some(&self.workspace.components);
            self.layout_editor.open_address_menu(position, config);
        } else if self.can_edit_layout() {
            self.layout_editor
                .open_menu(target, position, &self.workspace.components);
        } else {
            return;
        }
        self.sync_focus();
    }

    pub(super) fn choose_layout_item(&mut self, action: Edit, tx: &mut Tx) {
        if action != Edit::PasteAddress {
            self.apply_layout(action);
            return;
        }
        if !self.layout_editor.take_address_paste() {
            return;
        }
        if self.editing {
            self.sync_focus();
        } else {
            self.focus_address();
        }
        self.paste(tx, None);
    }

    fn can_edit_layout(&self) -> bool {
        self.window_active
            && !self.is_little()
            && !self.fullscreen
            && !self.switcher_open()
            && (self.layout_open() || !self.basic_interaction_blocked())
    }

    pub(super) fn apply_layout(&mut self, action: Edit) {
        if !(self.can_edit_layout() || action == Edit::CloseMenu && self.layout_open()) {
            return;
        }
        if self.layout_editor.menu.is_some() {
            self.sidebar_hover = false;
            self.hover_due = None;
        }
        if let Some(config) = self.layout_editor.apply(action, &self.workspace.components) {
            self.commit_layout(config);
        }
        if !self.layout_editor.editing() {
            self.layout_ui = Default::default();
        }
        self.sync_focus();
    }

    pub(super) fn commit_layout(&mut self, config: Config) {
        self.sidebar_hover = false;
        self.hover_due = None;
        self.workspace.set_component_config(config);
        // 地址栏隐藏后，按键应立即回到网页。Ctrl+L 仍能临时唤起地址输入。
        if self.editing && !self.workspace.components.is_visible(Component::Address) {
            self.focus_page();
        }
        self.refresh_visibility();
        self.persist_workspace();
    }

    pub(super) fn capture_layout_key(
        &mut self,
        event: &rune::KeyEvent,
        key: KeyInput<'_>,
        tx: &mut Tx,
    ) -> bool {
        // 按下时可能已经关闭了菜单或提交了草稿。松手前的重复键不能传给地址栏或网页。
        if key.repeats_layout_action()
            && (self.layout_open() || self.layout_ui.consumed_key.as_ref() == Some(&event.key))
        {
            return true;
        }
        let handled = self.layout_key(key, tx);
        if handled {
            self.layout_ui.consumed_key = Some(event.key.clone());
        }
        handled
    }

    fn layout_key(&mut self, key: KeyInput<'_>, tx: &mut Tx) -> bool {
        if !self.layout_open() {
            if key.accel()
                && key.shift
                && !key.alt
                && key.key.eq_ignore_ascii_case("u")
                && self.can_edit_layout()
            {
                if !key.held {
                    self.apply_layout(Edit::Start);
                }
                return true;
            }
            return false;
        }
        let name = if key.shift && key.key == "tab" {
            "shift-tab"
        } else {
            key.key
        };
        if let Some(action) = self.layout_editor.key(name) {
            self.choose_layout_item(action, tx);
        }
        if let Some(menu) = &self.layout_editor.menu {
            if let Some(entry) = menu.entries.get(menu.selected) {
                tx.scroll_into_view(entry.id);
            }
        } else if self.layout_editor.editing()
            && let Some(component) = self.layout_editor.selected()
        {
            tx.scroll_into_view(format!("layout-card-{}", component.id()));
        }
        true
    }
}

#[test]
fn only_committed_layout_changes_adjust_the_page_and_address_focus() {
    use verve_browser::workspace::Tier;
    let mut window = Browser::new(None, false, None).expect("Rune browser");
    window.push_deferred("verve://settings".into(), Tier::Today);
    window.focus_address();
    let old = window.window_layout();
    window.apply_layout(Edit::Start);
    window.apply_layout(Edit::Hide(Component::Address));
    window.apply_layout(Edit::Place(Component::Spaces, Dock::Right, None));
    assert!(window.layout_open());
    assert!(window.basic_interaction_blocked());
    assert!(window.component_visible(Component::Address));
    assert_eq!(window.window_layout().right_sidebar, old.right_sidebar);
    window.apply_layout(Edit::Cancel);
    assert!(window.editing);
    assert!(!window.layout_open());
    window.open_layout_menu(Some(Component::Address), (32., 60.));
    window.apply_layout(Edit::Hide(Component::Address));
    assert!(!window.component_visible(Component::Address));
    assert!(!window.editing);
    window.apply_layout(Edit::Start);
    window.apply_layout(Edit::Place(Component::Spaces, Dock::Right, None));
    window.apply_layout(Edit::Done);
    assert!(window.window_layout().right_sidebar.is_some());
    assert!(!window.basic_interaction_blocked());
}
