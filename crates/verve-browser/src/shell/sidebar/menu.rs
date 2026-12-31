//! 侧栏菜单的项目、按键与主题预览共用一份状态。宿主仅处理焦点和实际绘制。
use crate::shell::{
    commands::{Action, FEEDBACK_LABEL, Mode, Name, Section},
    components::Dock,
    icons::ChromeIcon as Icon,
    tabs::{TabInfo, Tabs},
};
use crate::workspace::{Glass, SpaceColor, Tier, Workspace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    Create,
    Library,
    Theme,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub key: &'static str,
    pub title: &'static str,
    pub icon: Icon,
    pub action: Action,
    pub hint: &'static str,
    pub separator: bool,
}

impl MenuEntry {
    fn new(key: &'static str, title: &'static str, icon: Icon, action: Action) -> Self {
        Self {
            key,
            title,
            icon,
            action,
            hint: "",
            separator: false,
        }
    }

    fn group(mut self) -> Self {
        self.separator = true;
        self
    }

    fn shortcut(mut self, keys: &'static str) -> Self {
        self.hint = keys;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKey {
    None,
    Dismiss,
    Commit,
    Run(Action),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slider {
    Intensity,
    Grain,
}

impl Slider {
    pub fn index(self) -> usize {
        match self {
            Self::Intensity => 1,
            Self::Grain => 2,
        }
    }

    pub fn value(self, glass: Glass) -> u8 {
        match self {
            Self::Intensity => glass.intensity,
            Self::Grain => glass.grain,
        }
    }
}

pub struct SidebarMenu {
    pub kind: MenuKind,
    pub entries: Vec<MenuEntry>,
    pub selected: usize,
    pub color: SpaceColor,
    pub glass: Glass,
    /// 触发控件的窗口逻辑坐标。键盘唤起时按停靠区定位。
    pub anchor: Option<(f32, f32)>,
    space: u64,
    profile: u64,
    tab: Option<u64>,
}

impl SidebarMenu {
    pub fn new(kind: MenuKind, tabs: &Tabs<'_, impl TabInfo>) -> Self {
        let space = tabs.workspace.current();
        let entries = match kind {
            MenuKind::Library => library(),
            MenuKind::Create => create(tabs),
            MenuKind::Theme => Vec::new(),
        };
        Self {
            kind,
            entries,
            selected: 0,
            color: space.color,
            glass: space.glass,
            anchor: None,
            space: space.id,
            profile: space.profile,
            tab: tabs.base_id(),
        }
    }

    /// 失去原始目标的弹层不能将按键或上次点击发送给新页面。
    pub fn valid(&self, tabs: &Tabs<'_, impl TabInfo>) -> bool {
        let space = tabs.workspace.current();
        !tabs.fullscreen
            && tabs.peek_parent().is_none()
            && space.id == self.space
            && space.profile == self.profile
            && self.tab.is_some()
            && self.tab == tabs.base_id()
            && tabs.tab_in_scope(tabs.active)
    }

    pub fn docked_bounds(
        &self,
        sidebar_width: f32,
        (width, height): (f32, f32),
        dock: Dock,
    ) -> [f32; 4] {
        let theme = self.kind == MenuKind::Theme;
        let sidebar_width = if dock == Dock::Top {
            sidebar_width.min(320.)
        } else {
            sidebar_width
        };
        let (w, h) = if theme {
            (292., 284.)
        } else {
            let separators = self.entries.iter().filter(|entry| entry.separator).count();
            (
                (sidebar_width - 16.).max(210.),
                14. + 34. * self.entries.len() as f32 + 9. * separators as f32,
            )
        };
        let w = w.min((width - 16.).max(1.));
        let h = h.min((height - 16.).max(1.));
        let x = if theme { sidebar_width + 4. } else { 8. };
        let y = if theme { 86. } else { height - 48. - h };
        let (x, y) = match dock {
            Dock::Left => (x, y),
            Dock::Right => (width - x - w, y),
            Dock::Top => {
                let x = match self.kind {
                    MenuKind::Create => width - 8. - w,
                    MenuKind::Library => 8.,
                    MenuKind::Theme => (width - w) * 0.5,
                };
                (x, 76.)
            }
        };
        let (x, y) =
            if let Some((ax, ay)) = self.anchor.filter(|(x, y)| x.is_finite() && y.is_finite()) {
                let x = if dock != Dock::Top {
                    x
                } else if self.kind == MenuKind::Create {
                    ax + 16. - w
                } else {
                    ax - 16.
                };
                let below = ay + 22.;
                let above = ay - 22. - h;
                let y = if theme && dock != Dock::Top {
                    ay - 20.
                } else if below + h <= height - 8. || (above < 8. && ay < height / 2.) {
                    below
                } else {
                    above
                };
                (x, y)
            } else {
                (x, y)
            };
        [
            x.clamp(8., (width - w - 8.).max(8.)),
            y.clamp(8., (height - h - 8.).max(8.)),
            w,
            h,
        ]
    }

    pub fn key(&mut self, key: &str, shift: bool) -> MenuKey {
        if key == "escape" {
            return MenuKey::Dismiss;
        }
        let theme = self.kind == MenuKind::Theme;
        let count = if theme { 3 } else { self.entries.len() };
        match key {
            "enter" | "return" | "space" | " " => {
                if theme {
                    return MenuKey::Commit;
                }
                return self
                    .entries
                    .get(self.selected)
                    .map_or(MenuKey::Dismiss, |item| MenuKey::Run(item.action));
            }
            "up" | "down" | "tab" => {
                let back = key == "up" || (key == "tab" && shift);
                let delta = if back { count - 1 } else { 1 };
                self.selected = (self.selected + delta) % count;
            }
            "home" => self.selected = 0,
            "end" => self.selected = count - 1,
            "left" | "right" if theme => {
                let step = if key == "right" { 1 } else { -1 };
                if self.selected == 0 {
                    let colors = SpaceColor::ALL;
                    let at = colors
                        .iter()
                        .position(|c| *c == self.color)
                        .unwrap_or_default() as i32;
                    self.color = colors[(at + step).rem_euclid(colors.len() as i32) as usize];
                } else {
                    let slider = if self.selected == 1 {
                        Slider::Intensity
                    } else {
                        Slider::Grain
                    };
                    let value =
                        i32::from(slider.value(self.glass)) + step * if shift { 1 } else { 5 };
                    self.set_slider(slider, value as f32 / 100.);
                }
            }
            _ => {}
        }
        MenuKey::None
    }

    pub fn set_slider(&mut self, slider: Slider, fraction: f32) {
        if !fraction.is_finite() {
            return;
        }
        self.selected = slider.index();
        let value = (100. * fraction.clamp(0., 1.)).round() as u8;
        match slider {
            Slider::Intensity => self.glass.intensity = value,
            Slider::Grain => self.glass.grain = value,
        }
    }

    pub fn reset_theme(&mut self) {
        self.glass = Glass::default();
        self.color = SpaceColor::Iris;
        self.selected = 0;
    }

    /// 预览与持久工作区分开，拖动时不会触发写盘或更改起始页。
    pub fn apply(&self, workspace: &mut Workspace) -> bool {
        let space = workspace.current_mut();
        if self.kind != MenuKind::Theme
            || self.space != space.id
            || self.profile != space.profile
            || (self.color, self.glass) == (space.color, space.glass)
        {
            return false;
        }
        space.color = self.color;
        space.glass = self.glass;
        true
    }
}

fn create(tabs: &Tabs<'_, impl TabInfo>) -> Vec<MenuEntry> {
    use MenuEntry as Item;
    let mut entries = vec![
        Item::new(
            "new-space",
            "New Space",
            Icon::Spaces,
            Action::Mode(Mode::Name(Name::NewSpace)),
        ),
        Item::new(
            "menu-new-folder",
            "New Folder",
            Icon::Folder,
            Action::Mode(Mode::Name(Name::NewFolder(None))),
        )
        .group(),
        Item::new(
            "menu-split",
            "Split View",
            Icon::Split,
            Action::Mode(Mode::Split),
        ),
    ];
    if tabs.can_add_pane() {
        entries.push(
            Item::new("new-pane", "New Split Pane", Icon::Plus, Action::NewPane)
                .shortcut("Ctrl+Shift+="),
        );
    }
    if let Some(tab) = tabs.tabs.get(tabs.active).map(TabInfo::meta) {
        let pinned = matches!(tab.tier, Tier::Pinned(_));
        let favorite = matches!(tab.tier, Tier::Favorite(_));
        entries.push(
            Item::new(
                "pin-current",
                if pinned { "Unpin to Today" } else { "Pin Tab" },
                Icon::Pin,
                Action::Tier(
                    tab.id,
                    if pinned {
                        Tier::Today
                    } else {
                        Tier::Pinned(None)
                    },
                ),
            )
            .group(),
        );
        entries.push(Item::new(
            "menu-favorite",
            if favorite {
                "Remove Favorite"
            } else {
                "Add to Favorites"
            },
            Icon::Star,
            Action::Favorite(tab.id),
        ));
    }
    entries.push(
        Item::new(
            "menu-new-tab",
            "New Tab",
            Icon::Plus,
            Action::Mode(Mode::Search),
        )
        .group()
        .shortcut("Ctrl+T"),
    );
    entries
}

fn library() -> Vec<MenuEntry> {
    use MenuEntry as Item;
    vec![
        Item::new(
            "history",
            "History",
            Icon::History,
            Action::Mode(Mode::History(false)),
        ),
        Item::new(
            "snapshots",
            "Saved Snapshots",
            Icon::Camera,
            Action::Mode(Mode::History(true)),
        ),
        Item::new(
            "archive",
            "Archived Tabs",
            Icon::Archive,
            Action::Mode(Mode::Archive),
        ),
        Item::new(
            "spaces",
            "Manage Spaces",
            Icon::Spaces,
            Action::Mode(Mode::Spaces),
        )
        .group(),
        Item::new(
            "manage-profiles",
            "Profiles",
            Icon::Profile,
            Action::Mode(Mode::Profiles),
        ),
        Item::new(
            "settings",
            "Settings",
            Icon::Settings,
            Action::Settings(Section::Settings),
        )
        .group()
        .shortcut("Ctrl+,"),
        Item::new(
            "copy-feedback-report",
            FEEDBACK_LABEL,
            Icon::Copy,
            Action::CopyFeedbackReport,
        ),
    ]
}

#[cfg(test)]
mod tests;
