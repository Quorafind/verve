//! 保留键先于网页分发。地址栏和控制台已经处理的键不会再进入冒泡阶段。

use super::{Action, KeyInput, Mode, Section, TabInfo, Tabs, Tier};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserShortcut {
    Command(Action),
    DismissPeek,
    KeepAndFocusAddress,
    FocusAddress,
    ExitPageFullscreen,
    ToggleWindowFullscreen,
    /// Esc 会中止仍在加载的页面，保留原有的事件传播。
    StopLoading,
    /// 已识别的快捷键没有对应目标，如只有两个标签时按 Ctrl+3。
    Consume,
}

impl<T: TabInfo> Tabs<'_, T> {
    /// 仅主窗口调用。小窗先处理自己的保留键，不进入工作区命令。
    pub fn desk_shortcut(&self, key: KeyInput<'_>) -> Option<BrowserShortcut> {
        use BrowserShortcut::*;
        let tab = self.tabs.get(self.active)?.meta();
        let preview = matches!(tab.tier, Tier::Peek { .. });
        if key.key == "escape" && preview && !self.fullscreen {
            return Some(DismissPeek);
        }
        if key.alt && !key.accel() && !key.shift && key.key == "d" {
            return Some(if preview {
                KeepAndFocusAddress
            } else {
                FocusAddress
            });
        }
        if !key.accel() || key.alt {
            return None;
        }
        let action = match (key.shift, key.key) {
            (false, "t") => Action::Mode(Mode::Search),
            (shift, "h") => Action::Mode(Mode::History(shift)),
            (true, "t") => Action::Mode(Mode::Archive),
            (false, ",") => Action::Settings(Section::Settings),
            (true, "s") => Action::Save,
            (true, "c") => Action::CopyUrl,
            (true, "b") => Action::Boosts,
            (true, "enter") | (false, "o") if preview => Action::Keep,
            // Windows 的 GPUI 会把 Shift+= 合成为 "+" 并清除 shift 标记。
            (_, "+") | (true, "=") if !preview => Action::NewPane,
            (true, "left" | "right") => Action::Space(
                self.workspace
                    .adjacent(if key.key == "left" { -1 } else { 1 }),
            ),
            (false, "d") if !preview => {
                let tier = if matches!(tab.tier, Tier::Pinned(_)) {
                    Tier::Today
                } else {
                    Tier::Pinned(None)
                };
                Action::Tier(tab.id, tier)
            }
            (true, "d") if !preview => Action::Favorite(tab.id),
            (false, "w" | "f4") if key.held => return Some(Consume),
            (false, "w" | "f4") => Action::Close(tab.id),
            (false, "l") if preview => return Some(KeepAndFocusAddress),
            (_, "tab") | (false, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9") => {
                let indices = self.current_indices();
                let Some(position) = indices.iter().position(|i| *i == self.active) else {
                    return Some(Consume);
                };
                let choice = match key.key {
                    "tab" if key.shift => (position + indices.len() - 1) % indices.len(),
                    "tab" => (position + 1) % indices.len(),
                    "9" => indices.len() - 1,
                    _ => usize::from(key.key.as_bytes()[0] - b'1'),
                };
                let Some(&index) = indices.get(choice) else {
                    return Some(Consume);
                };
                Action::Tab(self.tabs[index].meta().id)
            }
            _ => return None,
        };
        Some(Command(action))
    }
}

impl KeyInput<'_> {
    /// 在工作区及开发者工具的保留键之后处理全屏和侧栏。
    pub fn window_shortcut(self, fullscreen: bool) -> Option<BrowserShortcut> {
        use BrowserShortcut::*;
        if self.accel()
            && !self.alt
            && !self.shift
            && !fullscreen
            && self.key.eq_ignore_ascii_case("s")
        {
            return Some(Command(Action::Sidebar));
        }
        match self.key {
            "escape" if fullscreen => Some(ExitPageFullscreen),
            "f11" if !self.accel() && !self.alt => Some(if fullscreen {
                ExitPageFullscreen
            } else {
                ToggleWindowFullscreen
            }),
            _ => None,
        }
    }

    /// 冒泡阶段只处理尚未被控件消费的按键。
    pub fn global_shortcut(self) -> Option<BrowserShortcut> {
        use BrowserShortcut::*;
        match (self.key, self.accel(), self.alt) {
            ("l", true, false) => Some(FocusAddress),
            ("r", true, false) | ("f5", _, _) => Some(Command(Action::Reload)),
            ("left", false, true) => Some(Command(Action::Back)),
            ("right", false, true) => Some(Command(Action::Forward)),
            ("escape", _, _) => Some(StopLoading),
            _ => None,
        }
    }
}
