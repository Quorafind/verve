//! 浏览器与 Electron 共用的窗口组件。此层只处理布局和编辑意图，
//! 不持有网页、账户、窗口句柄或应用的脚本回调。

mod chord;
mod control;
#[cfg(target_os = "macos")]
pub mod default_app;
#[cfg(target_os = "macos")]
pub mod dock;
mod edit;
pub mod file_name;
mod geometry;
#[cfg(target_os = "macos")]
pub mod keychain;
#[cfg(target_os = "linux")]
#[path = "keychain_linux.rs"]
pub mod keychain;
#[cfg(all(test, not(target_os = "linux")))]
mod keychain_linux;
mod menu;
pub mod mime;
#[cfg(target_os = "macos")]
pub mod pasteboard;

pub use chord::chord;
pub use control::Control;
pub use edit::{Edit, Editor};
pub use geometry::{
    DEFAULT_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, Resolved, TOP_ROW_HEIGHT,
};
pub use menu::{Entry, Menu};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Component {
    Navigation,
    Address,
    Favorites,
    Pinned,
    Tabs,
    Spaces,
    Tools,
    TabBar,
}

impl Component {
    pub const ALL: [Self; 8] = [
        Self::Navigation,
        Self::Address,
        Self::Favorites,
        Self::Pinned,
        Self::Tabs,
        Self::Spaces,
        Self::Tools,
        Self::TabBar,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Navigation => "navigation",
            Self::Address => "address",
            Self::Favorites => "favorites",
            Self::Pinned => "pinned",
            Self::Tabs => "tabs",
            Self::Spaces => "spaces",
            Self::Tools => "tools",
            Self::TabBar => "tabBar",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|item| item.id() == value)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::Address => "Address bar",
            Self::Favorites => "Favorites",
            Self::Pinned => "Pinned tabs",
            Self::Tabs => "Today",
            Self::Spaces => "Spaces",
            Self::Tools => "Tools",
            Self::TabBar => "Tab bar",
        }
    }

    fn home(self) -> Dock {
        match self {
            Self::Tools | Self::TabBar => Dock::Top,
            _ => Dock::Left,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dock {
    Left,
    Right,
    Top,
}

impl Dock {
    pub const ALL: [Self; 3] = [Self::Left, Self::Top, Self::Right];

    pub fn id(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left sidebar",
            Self::Right => "Right sidebar",
            Self::Top => "Top",
        }
    }
}

/// 每组只存一次，隐藏时保留停靠区域和位置。左右栏收起与组件显隐互相独立。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub left: Vec<Component>,
    pub right: Vec<Component>,
    pub top: Vec<Component>,
    pub hidden: Vec<Component>,
    pub hidden_controls: Vec<Control>,
    pub left_open: bool,
    pub right_open: bool,
    pub left_width: f32,
    pub right_width: f32,
}

impl Default for Config {
    fn default() -> Self {
        use Component::*;
        Self {
            left: vec![Navigation, Address, Favorites, Pinned, Tabs, Spaces],
            right: Vec::new(),
            top: vec![Tools, TabBar],
            hidden: vec![TabBar],
            hidden_controls: Vec::new(),
            left_open: true,
            right_open: true,
            left_width: DEFAULT_SIDEBAR_WIDTH,
            right_width: DEFAULT_SIDEBAR_WIDTH,
        }
    }
}

impl Config {
    pub fn items(&self, dock: Dock) -> &[Component] {
        match dock {
            Dock::Left => &self.left,
            Dock::Right => &self.right,
            Dock::Top => &self.top,
        }
    }

    fn items_mut(&mut self, dock: Dock) -> &mut Vec<Component> {
        match dock {
            Dock::Left => &mut self.left,
            Dock::Right => &mut self.right,
            Dock::Top => &mut self.top,
        }
    }

    /// 修复本地恢复数据。丢失的项补回默认区域但保留隐藏，不意外打开用户未选的面板。
    /// 来自主进程的请求在入口处严格校验，防止把拼错的组件静默映射到另一项。
    pub fn normalize(&mut self) {
        let mut seen = Vec::with_capacity(Component::ALL.len());
        for dock in Dock::ALL {
            self.items_mut(dock).retain(|item| {
                if seen.contains(item) {
                    return false;
                }
                seen.push(*item);
                true
            });
        }
        for item in Component::ALL {
            if !seen.contains(&item) {
                self.items_mut(item.home()).push(item);
                self.hidden.push(item);
            }
        }
        seen.clear();
        self.hidden.retain(|c| {
            if seen.contains(c) {
                return false;
            }
            seen.push(*c);
            true
        });
        let mut controls = Vec::new();
        self.hidden_controls.retain(|&item| {
            if controls.contains(&item) {
                return false;
            }
            controls.push(item);
            true
        });
        self.left_width = geometry::width(self.left_width);
        self.right_width = geometry::width(self.right_width);
    }

    pub fn visible(&self, dock: Dock) -> impl DoubleEndedIterator<Item = Component> + '_ {
        self.items(dock)
            .iter()
            .copied()
            .filter(|&c| !self.is_hidden(c))
    }

    fn is_hidden(&self, c: Component) -> bool {
        self.hidden.contains(&c) || c == Component::Tools && self.tools_empty()
    }

    /// 编辑器和菜单使用实际显示状态，确保关闭最后一个工具按钮后仍能找回工具组。
    pub fn hidden_items(&self) -> impl Iterator<Item = Component> + '_ {
        let tools = Component::Tools;
        let empty = self.tools_empty() && !self.hidden.contains(&tools);
        self.hidden.iter().copied().chain(empty.then_some(tools))
    }

    pub fn is_visible(&self, component: Component) -> bool {
        !self.is_hidden(component)
            && Dock::ALL
                .into_iter()
                .any(|dock| self.items(dock).contains(&component))
    }

    pub fn dock(&self, component: Component) -> Dock {
        Dock::ALL
            .into_iter()
            .find(|&dock| self.items(dock).contains(&component))
            .unwrap_or_else(|| component.home())
    }

    pub fn set_visible(&mut self, component: Component, visible: bool) {
        if visible {
            if component == Component::Tools && self.tools_empty() {
                self.hidden_controls
                    .retain(|c| !component.controls().contains(c));
            }
            self.hidden.retain(|&c| c != component);
            let dock = self.dock(component);
            if !self.items(dock).contains(&component) {
                self.items_mut(dock).push(component);
            }
            match dock {
                Dock::Left => self.left_open = true,
                Dock::Right => self.right_open = true,
                Dock::Top => {}
            }
        } else if !self.hidden.contains(&component) {
            self.hidden.push(component);
        }
    }

    /// 锚点使用稳定的组件 ID。拖动到当前卡片时不改变顺序，过期的锚点不产生错误移动。
    pub fn place(&mut self, component: Component, dock: Dock, before: Option<Component>) {
        if let Some(anchor) = before {
            if !self.items(dock).contains(&anchor) {
                return;
            }
            if anchor == component {
                self.set_visible(component, true);
                return;
            }
        }
        self.items_mut(self.dock(component))
            .retain(|&c| c != component);
        let items = self.items_mut(dock);
        let index = before
            .and_then(|anchor| items.iter().position(|&c| c == anchor))
            .unwrap_or(items.len());
        items.insert(index, component);
        self.set_visible(component, true);
    }

    fn swap_sides(&mut self) {
        std::mem::swap(&mut self.left, &mut self.right);
        std::mem::swap(&mut self.left_open, &mut self.right_open);
        std::mem::swap(&mut self.left_width, &mut self.right_width);
    }
}

#[cfg(test)]
mod tests;
