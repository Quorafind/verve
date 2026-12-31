//! 组件菜单与拖放使用同一组动作。编辑中的布局与工作区分离，避免自动保存半成品。

use super::{Component, Config, Control, Dock, Menu};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Start,
    Done,
    Cancel,
    Reset,
    Hide(Component),
    Show(Component),
    SetControl(Control, bool),
    Select(Component),
    Place(Component, Dock, Option<Component>),
    Toggle(Dock),
    SwapSides,
    /// 仅地址栏宿主可请求此项，剪贴板读取留在窗口层。
    PasteAddress,
    CloseMenu,
}

#[derive(Default)]
pub struct Editor {
    pub draft: Option<Config>,
    pub menu: Option<Menu>,
    selected: Option<Component>,
}

impl Editor {
    pub fn editing(&self) -> bool {
        self.draft.is_some()
    }

    pub fn selected(&self) -> Option<Component> {
        self.selected
    }

    pub fn open_menu(&mut self, target: Option<Component>, position: (f32, f32), current: &Config) {
        if self.editing() && target.is_some() {
            self.selected = target;
        }
        let layout = self.draft.as_ref().unwrap_or(current);
        self.menu = Some(Menu::new(target, position, layout, self.editing()));
    }

    pub fn dismiss_menu(&mut self) {
        self.menu = None;
    }

    /// 小窗只有地址编辑操作，主窗保留组件的布局命令。
    pub fn open_address_menu(&mut self, position: (f32, f32), layout: Option<&Config>) {
        self.menu = Some(Menu::address(position, layout));
    }

    /// 过期的菜单点击不能触发系统剪贴板读取。
    pub fn take_address_paste(&mut self) -> bool {
        self.menu
            .take_if(|menu| {
                menu.entries
                    .iter()
                    .any(|item| item.action == Edit::PasteAddress)
            })
            .is_some()
    }

    /// Some 表示已提交，宿主据此同步视口并保存。草稿、取消及无变化的提交只需刷新 UI。
    pub fn apply(&mut self, action: Edit, current: &Config) -> Option<Config> {
        self.dismiss_menu();
        match action {
            Edit::Start => {
                if !self.editing() {
                    self.selected = current
                        .visible(Dock::Left)
                        .next()
                        .or_else(|| current.visible(Dock::Top).next())
                        .or_else(|| current.visible(Dock::Right).next())
                        .or(Some(Component::Navigation));
                    self.draft = Some(current.clone());
                }
                return None;
            }
            Edit::Cancel | Edit::Done => {
                self.selected = None;
                return self
                    .draft
                    .take()
                    .filter(|next| action == Edit::Done && next != current);
            }
            Edit::Select(c) => {
                if self.editing() {
                    self.selected = Some(c);
                }
                return None;
            }
            Edit::CloseMenu | Edit::PasteAddress => return None,
            _ => {}
        }
        let mut next = self.draft.as_ref().unwrap_or(current).clone();
        if self.editing()
            && let Edit::Place(c, ..) | Edit::Hide(c) | Edit::Show(c) = action
        {
            self.selected = Some(c);
        }
        match action {
            Edit::Reset => next = Config::default(),
            Edit::Hide(c) => next.set_visible(c, false),
            Edit::Show(c) => next.set_visible(c, true),
            Edit::SetControl(control, visible) => next.set_control_visible(control, visible),
            Edit::Place(c, dock, anchor) => next.place(c, dock, anchor),
            Edit::Toggle(Dock::Left) => next.left_open = !next.left_open,
            Edit::Toggle(Dock::Right) => next.right_open = !next.right_open,
            Edit::SwapSides => next.swap_sides(),
            _ => return None,
        }
        if self.editing() {
            self.draft = Some(next);
            None
        } else {
            (next != *current).then_some(next)
        }
    }

    /// 菜单优先，避免 Esc 一次同时取消菜单和整个编辑。移动始终用稳定 ID。
    pub fn key(&mut self, key: &str) -> Option<Edit> {
        if let Some(menu) = self.menu.as_mut() {
            return menu.key(key);
        }
        let layout = self.draft.as_ref()?;
        let item = self.selected?;
        let dock = layout.dock(item);
        match key {
            "escape" => Some(Edit::Cancel),
            "enter" | "return" => Some(Edit::Done),
            "tab" | "shift-tab" => {
                let order = Dock::ALL
                    .into_iter()
                    .flat_map(|d| layout.visible(d))
                    .chain(layout.hidden_items())
                    .collect::<Vec<_>>();
                let i = order.iter().position(|&c| c == item)?;
                let step = if key == "tab" { 1 } else { order.len() - 1 };
                Some(Edit::Select(order[(i + step) % order.len()]))
            }
            " " | "space" if layout.is_visible(item) => Some(Edit::Hide(item)),
            " " | "space" => Some(Edit::Show(item)),
            "up" | "down" => layout.reorder(item, key == "up"),
            "left" | "right" => {
                let i = Dock::ALL.iter().position(|&d| d == dock)?;
                let step = if key == "right" {
                    1
                } else {
                    Dock::ALL.len() - 1
                };
                Some(Edit::Place(
                    item,
                    Dock::ALL[(i + step) % Dock::ALL.len()],
                    None,
                ))
            }
            _ => None,
        }
    }
}

impl Dock {
    /// 只允许两侧互换。拖动整个分区时，顶部、隐藏区和原侧都不是有效落点。
    pub fn swap_on_drop(self, target: Option<Self>) -> Option<Edit> {
        matches!(
            (self, target),
            (Self::Left, Some(Self::Right)) | (Self::Right, Some(Self::Left))
        )
        .then_some(Edit::SwapSides)
    }
}

impl Config {
    /// 统一三个宿主的拖放命中。相邻项按可见顺序解释，隐藏项保留原来的位置。
    pub fn drop_edit(
        &self,
        source: Component,
        dock: Option<Dock>,
        target: Option<Component>,
        after: bool,
    ) -> Option<Edit> {
        if target == Some(source) {
            return None;
        }
        let Some(dock) = dock else {
            return (self.is_visible(source) && target.is_none_or(|c| self.is_hidden(c)))
                .then_some(Edit::Hide(source));
        };
        let before = if let Some(target) = target {
            let mut items = self.visible(dock);
            items.position(|c| c == target)?;
            if after { items.next() } else { Some(target) }
        } else {
            None
        };
        (before != Some(source)).then_some(Edit::Place(source, dock, before))
    }

    pub(super) fn reorder(&self, item: Component, earlier: bool) -> Option<Edit> {
        let dock = self.dock(item);
        let mut sequence = self.visible(dock);
        let i = sequence.position(|c| c == item)?;
        let anchor = if earlier {
            Some(self.visible(dock).nth(i.checked_sub(1)?)?)
        } else {
            sequence.next()?;
            sequence.next()
        };
        Some(Edit::Place(item, dock, anchor))
    }
}
