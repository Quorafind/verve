//! 保留键先于网页分发。地址栏和控制台已经处理的键不会再进入冒泡阶段。

use super::{Action, KeyInput, Mode, Section, Step, TabInfo, Tabs, Tier};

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
        // macOS 的 Option 加字母用于输入符号。
        if key.alt && !cfg!(target_os = "macos") && !key.accel() && !key.shift && key.key == "d" {
            return Some(if preview {
                KeepAndFocusAddress
            } else {
                FocusAddress
            });
        }
        // Command+Shift 加方向键在 macOS 上用于选中文字，切换空间改用 Command+Option。
        let space = if cfg!(target_os = "macos") {
            key.alt && !key.shift
        } else {
            key.shift && !key.alt
        };
        if key.accel() && space && matches!(key.key, "left" | "right") {
            let step = if key.key == "left" { -1 } else { 1 };
            return Some(Command(Action::Space(self.workspace.adjacent(step))));
        }
        if key.alt || !(key.accel() || key.cycles_tabs()) {
            return None;
        }
        let action = match (key.shift, key.key) {
            (false, "t") => Action::Mode(Mode::Search),
            (shift, "h") => Action::Mode(Mode::History(shift)),
            // macOS 把 Command+H 留给隐藏应用，历史沿用系统浏览器的 Command+Y。
            (false, "y") if key.platform => Action::Mode(Mode::History(false)),
            (true, "t") => Action::Mode(Mode::Archive),
            (_, "j") => Action::Mode(Mode::Downloads),
            (false, ",") => Action::Settings(Section::Settings),
            (true, "backspace") if key.platform => Action::Settings(Section::Storage),
            (true, "delete") if !key.platform => Action::Settings(Section::Storage),
            (true, "s") => Action::Save,
            (true, "c") => Action::CopyUrl,
            (true, "b") => Action::Boosts,
            (true, "enter") | (false, "o") if preview => Action::Keep,
            // Windows 的 GPUI 会把 Shift+= 合成为 "+" 并清除 shift 标记。
            (_, "+") | (true, "=") if !preview => Action::NewPane,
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
        // 主窗口和轻量窗口都能复制。长按时不反复覆盖剪贴板。
        if self.accel() && self.shift && !self.alt && self.key.eq_ignore_ascii_case("p") {
            return Some(if self.held {
                Consume
            } else {
                Command(Action::CopyFeedbackReport)
            });
        }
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
            ("f", true, false) if !self.shift => Some(Command(Action::Find)),
            ("g", true, false) | ("f3", _, _) => Some(Command(Action::FindNext(!self.shift))),
            // Shift 加等号留给新建分栏。
            ("=", true, false) if !self.shift => Some(Command(Action::Zoom(Step::In))),
            ("-", true, false) => Some(Command(Action::Zoom(Step::Out))),
            ("0", true, false) => Some(Command(Action::Zoom(Step::Reset))),
            ("[", true, false) if self.platform => Some(Command(Action::Back)),
            ("]", true, false) if self.platform => Some(Command(Action::Forward)),
            // macOS 的 Option 加方向键按词移动光标。
            ("left", false, true) if !cfg!(target_os = "macos") => Some(Command(Action::Back)),
            ("right", false, true) if !cfg!(target_os = "macos") => Some(Command(Action::Forward)),
            ("escape", _, _) => Some(StopLoading),
            _ => None,
        }
    }
}
