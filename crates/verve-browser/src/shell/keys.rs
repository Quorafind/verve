//! 浏览器外壳的按键语义。按键名用于匹配快捷键，实际输入的文字由键盘布局决定。

use verve_dom::{Modifiers, TextKey};

/// 逻辑键名使用小写，如 `"enter"`、`"left"`、`"a"`，不需要分配或复制事件里的文本。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyInput<'a> {
    pub key: &'a str,
    /// 键盘实际产生的文本。输入法通过独立的文本接口提交时应留空。
    pub text: Option<&'a str>,
    pub control: bool,
    /// 平台修饰键，如 macOS 的 Command。
    pub platform: bool,
    pub alt: bool,
    pub shift: bool,
    /// 长按产生的重复事件。
    pub held: bool,
}

/// 只有明确执行复制、剪切或粘贴时才访问系统剪贴板。
pub trait TextClipboard {
    fn read_text(&mut self) -> Option<String>;
    fn write_text(&mut self, text: String);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LittleShortcut {
    Open,
    Keep,
    Close,
    FocusAddress,
    ReloadOrStop,
    /// 消费长按或无侧栏窗口中的保留键，避免传入网页。
    Consume,
}

#[cfg(feature = "devtools")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleShortcut {
    Clear,
    Previous,
    Next,
}

impl<'a> KeyInput<'a> {
    /// 没有平台文字输入接口时，这个键输入的文字。macOS 的 Option 和其他系统的 AltGr 用于输入符号，
    /// 其余组合键不产生文字。
    pub fn typed_text(self) -> Option<&'a str> {
        let types = if cfg!(target_os = "macos") {
            !self.control && !self.platform
        } else {
            self.control == self.alt && !self.platform
        };
        self.text.filter(|_| types)
    }
}

impl KeyInput<'_> {
    /// 菜单快捷键的修饰键。macOS 只认 Command，Control 组合属于系统的光标键；其他系统是 Ctrl
    /// 或平台修饰键。各快捷键单独决定是否响应 Alt 和 Shift。
    pub fn accel(self) -> bool {
        self.platform || (self.control && !cfg!(target_os = "macos"))
    }

    /// 按住修饰键循环切换标签。macOS 的 Command+Tab 属于系统，因此所有系统都用 Ctrl+Tab。
    pub fn cycles_tabs(self) -> bool {
        self.key == "tab" && !self.alt && (self.control || self.platform)
    }

    /// 这个键对文字的操作，与网页输入框一致。
    pub fn text_key(self) -> Option<TextKey> {
        let name = match self.key {
            "left" => "ArrowLeft",
            "right" => "ArrowRight",
            "up" => "ArrowUp",
            "down" => "ArrowDown",
            "home" => "Home",
            "end" => "End",
            "backspace" => "Backspace",
            "delete" => "Delete",
            key if key.len() == 1 => key,
            _ => return None,
        };
        TextKey::of(
            name,
            Modifiers {
                ctrl: self.control,
                alt: self.alt,
                shift: self.shift,
                meta: self.platform,
            },
        )
    }

    /// 按住菜单快捷键修饰键的 `key`。
    #[cfg(test)]
    pub(crate) fn accel_key(key: &str) -> KeyInput<'_> {
        KeyInput {
            key,
            control: !cfg!(target_os = "macos"),
            platform: cfg!(target_os = "macos"),
            ..Default::default()
        }
    }

    /// 地址栏接受普通粘贴和纯文本粘贴，保留 AltGr 组合输入。
    pub fn paste_shortcut(self) -> bool {
        !self.alt
            && if self.accel() {
                self.key.eq_ignore_ascii_case("v")
            } else {
                !cfg!(target_os = "macos") && self.shift && self.key == "insert"
            }
    }

    /// 长按只能确认、取消或切换一次。方向键可连续移动卡片和菜单选中项。
    pub fn repeats_layout_action(self) -> bool {
        self.held && matches!(self.key, "escape" | "enter" | "return" | "space" | " ")
    }

    /// 从主窗口和轻量窗口都可以打开新的轻量窗口。
    pub fn little_shortcut(self, little: bool) -> Option<LittleShortcut> {
        use LittleShortcut::*;
        if !self.accel() || self.alt {
            return None;
        }
        if self.shift && self.key.eq_ignore_ascii_case("n") {
            return Some(if self.held { Consume } else { Open });
        }
        if !little {
            return None;
        }
        Some(match self.key {
            "enter" if self.shift && self.held => Consume,
            "enter" if self.shift => Keep,
            "f4" if self.shift => return None,
            "w" | "f4" if self.held => Consume,
            "w" | "f4" => Close,
            "l" | "t" => FocusAddress,
            "r" => ReloadOrStop,
            "s" => Consume,
            _ => return None,
        })
    }

    #[cfg(feature = "devtools")]
    pub fn toggles_devtools(self) -> bool {
        // macOS 的浏览器惯用 Command+Option+I。
        let mac = cfg!(target_os = "macos") && self.accel() && !self.shift;
        if self.alt && !mac {
            return false;
        }
        if self.accel() {
            (self.shift || self.alt) && self.key.eq_ignore_ascii_case("i")
        } else {
            !self.shift && self.key == "f12"
        }
    }

    /// 控制台输入框在单行编辑器之前处理清屏和历史导航。
    #[cfg(feature = "devtools")]
    pub fn console_shortcut(self) -> Option<ConsoleShortcut> {
        if self.alt {
            return None;
        }
        match (self.accel(), self.key) {
            (true, "l") if !self.shift => Some(ConsoleShortcut::Clear),
            (false, "up") => Some(ConsoleShortcut::Previous),
            (false, "down") => Some(ConsoleShortcut::Next),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_consumes_reserved_shortcuts_without_repeating_window_operations() {
        use LittleShortcut::*;
        let mut input = KeyInput {
            key: "N",
            platform: true,
            shift: true,
            ..Default::default()
        };
        for little in [false, true] {
            assert_eq!(input.little_shortcut(little), Some(Open));
            assert_eq!(
                KeyInput {
                    held: true,
                    ..input
                }
                .little_shortcut(little),
                Some(Consume)
            );
        }
        input.key = "enter";
        assert_eq!(input.little_shortcut(false), None);
        assert_eq!(input.little_shortcut(true), Some(Keep));
        input.held = true;
        assert_eq!(input.little_shortcut(true), Some(Consume));
        input.alt = true;
        assert_eq!(input.little_shortcut(true), None);
    }

    #[test]
    fn little_only_overrides_main_window_bindings_in_a_preview() {
        use LittleShortcut::*;
        for (key, expected) in [
            ("w", Close),
            ("l", FocusAddress),
            ("t", FocusAddress),
            ("r", ReloadOrStop),
            ("s", Consume),
        ] {
            let input = KeyInput {
                key,
                platform: true,
                ..Default::default()
            };
            assert_eq!(input.little_shortcut(true), Some(expected));
            assert_eq!(input.little_shortcut(false), None);
            assert_eq!(
                KeyInput {
                    platform: false,
                    ..input
                }
                .little_shortcut(true),
                None
            );
        }
    }

    #[cfg(feature = "devtools")]
    #[test]
    fn devtools_capture_and_console_shortcuts_respect_modifiers() {
        let mut input = KeyInput {
            key: "f12",
            ..Default::default()
        };
        assert!(input.toggles_devtools());
        input.shift = true;
        assert!(!input.toggles_devtools());
        input.platform = true;
        input.key = "I";
        assert!(input.toggles_devtools());
        input.alt = true;
        assert!(!input.toggles_devtools());

        input = KeyInput {
            key: "l",
            platform: true,
            ..Default::default()
        };
        assert_eq!(input.console_shortcut(), Some(ConsoleShortcut::Clear));
        input.shift = true;
        assert_eq!(input.console_shortcut(), None);
        input.key = "up";
        assert_eq!(input.console_shortcut(), None);
        input.platform = false;
        assert_eq!(input.console_shortcut(), Some(ConsoleShortcut::Previous));
        input.key = "down";
        assert_eq!(input.console_shortcut(), Some(ConsoleShortcut::Next));
        input.alt = true;
        assert_eq!(input.console_shortcut(), None);
    }
}
