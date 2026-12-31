//! 组件的右键菜单只列出当前可执行的操作，保留宿主原有的标签和网页菜单。

use super::{Component, Config, Dock, Edit};

pub struct Entry {
    pub id: &'static str,
    pub label: String,
    pub action: Edit,
    pub checked: Option<bool>,
    pub divider: bool,
}

impl Entry {
    fn new(id: &'static str, label: impl Into<String>, action: Edit) -> Self {
        Self {
            id,
            label: label.into(),
            action,
            checked: None,
            divider: false,
        }
    }

    fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }
}

pub struct Menu {
    pub position: (f32, f32),
    pub entries: Vec<Entry>,
    pub selected: usize,
}

impl Menu {
    pub const ROW_HEIGHT: f32 = 30.;
    pub const DIVIDER_HEIGHT: f32 = 9.;

    pub(super) fn address(position: (f32, f32), layout: Option<&Config>) -> Self {
        let mut entries = layout
            .map(|config| Self::new(Some(Component::Address), position, config, false).entries)
            .unwrap_or_default();
        if let Some(first) = entries.first_mut() {
            first.divider = true;
        }
        entries.insert(0, Entry::new("address-paste", "Paste", Edit::PasteAddress));
        Self {
            position,
            entries,
            selected: 0,
        }
    }

    pub(super) fn new(
        target: Option<Component>,
        position: (f32, f32),
        config: &Config,
        editing: bool,
    ) -> Self {
        let mut entries = Vec::new();
        if let Some(c) = target {
            Self::component_items(&mut entries, config, c);
        } else {
            for item in config.hidden_items() {
                if item != Component::TabBar {
                    entries.push(Entry::new(
                        show_id(item),
                        format!("Show {}", item.label()),
                        Edit::Show(item),
                    ));
                }
            }
        }
        let visibility_start = entries.len();
        if target != Some(Component::TabBar) {
            let tab_bar = Component::TabBar;
            let on = config.is_visible(tab_bar);
            let action = if on {
                Edit::Hide(tab_bar)
            } else {
                Edit::Show(tab_bar)
            };
            entries.push(Entry::new("layout-tab-bar", "Tab bar", action).checked(on));
        }
        if config.visible(Dock::Left).next().is_some() {
            entries.push(
                Entry::new(
                    "layout-toggle-left",
                    "Left sidebar",
                    Edit::Toggle(Dock::Left),
                )
                .checked(config.left_open),
            );
        }
        if config.visible(Dock::Right).next().is_some() {
            entries.push(
                Entry::new(
                    "layout-toggle-right",
                    "Right sidebar",
                    Edit::Toggle(Dock::Right),
                )
                .checked(config.right_open),
            );
        }
        let layout_start = entries.len();
        if !config.left.is_empty() || !config.right.is_empty() {
            entries.push(Entry::new("layout-swap", "Swap sidebars", Edit::SwapSides));
        }
        if editing {
            entries.push(Entry::new("layout-done", "Done", Edit::Done));
        } else {
            entries.push(Entry::new(
                "layout-customize",
                "Customize layout…",
                Edit::Start,
            ));
        }
        entries.push(Entry::new("layout-reset", "Reset layout", Edit::Reset));
        // 分隔线附着在下一条命令上，键盘索引和滚动目标始终只计可执行项。
        for index in [visibility_start, layout_start] {
            if index > 0 {
                entries[index].divider = true;
            }
        }
        Self {
            position,
            entries,
            selected: 0,
        }
    }

    fn component_items(entries: &mut Vec<Entry>, config: &Config, c: Component) {
        let visible = config.is_visible(c);
        entries.push(if visible {
            Entry::new("layout-hide", format!("Hide {}", c.label()), Edit::Hide(c))
        } else {
            Entry::new("layout-show", format!("Show {}", c.label()), Edit::Show(c))
        });
        for (dock, id, label) in [
            (Dock::Left, "layout-left", "Move to left sidebar"),
            (Dock::Top, "layout-top", "Move to top"),
            (Dock::Right, "layout-right", "Move to right sidebar"),
        ] {
            if !visible || config.dock(c) != dock {
                entries.push(Entry::new(id, label, Edit::Place(c, dock, None)));
            }
        }
        if let Some(action) = config.reorder(c, true) {
            entries.push(Entry::new("layout-earlier", "Move up", action));
        }
        if let Some(action) = config.reorder(c, false) {
            entries.push(Entry::new("layout-later", "Move down", action));
        }
        for (i, &control) in c.controls().iter().enumerate() {
            let (id, label) = control.menu_item();
            let on = config.control_visible(control);
            let mut entry = Entry::new(id, label, Edit::SetControl(control, !on)).checked(on);
            entry.divider = i == 0;
            entries.push(entry);
        }
    }

    pub fn bounds(&self, (width, height): (f32, f32)) -> [f32; 4] {
        let inset = 6_f32.min(width.min(height).max(0.) * 0.5);
        let w = 228_f32.min((width - inset * 2.).max(0.));
        let dividers = self.entries.iter().filter(|e| e.divider).count() as f32;
        let natural =
            12. + Self::ROW_HEIGHT * self.entries.len() as f32 + Self::DIVIDER_HEIGHT * dividers;
        let h = natural.min((height - inset * 2.).max(0.));
        let x = self
            .position
            .0
            .max(inset)
            .min((width - w - inset).max(inset));
        let y = self
            .position
            .1
            .max(inset)
            .min((height - h - inset).max(inset));
        [x, y, w, h]
    }

    pub(super) fn key(&mut self, key: &str) -> Option<Edit> {
        let count = self.entries.len();
        match key {
            "escape" => return Some(Edit::CloseMenu),
            "enter" | "return" | "space" | " " => {
                return self.entries.get(self.selected).map(|entry| entry.action);
            }
            "up" | "shift-tab" => self.selected = (self.selected + count - 1) % count,
            "down" | "tab" => self.selected = (self.selected + 1) % count,
            "home" => self.selected = 0,
            "end" => self.selected = count - 1,
            _ => {}
        }
        None
    }
}

fn show_id(item: Component) -> &'static str {
    match item {
        Component::Navigation => "layout-show-navigation",
        Component::Address => "layout-show-address",
        Component::Favorites => "layout-show-favorites",
        Component::Pinned => "layout-show-pinned",
        Component::Tabs => "layout-show-tabs",
        Component::Spaces => "layout-show-spaces",
        Component::Tools => "layout-show-tools",
        Component::TabBar => "layout-tab-bar",
    }
}
