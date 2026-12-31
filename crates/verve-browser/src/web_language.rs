//! 网站用什么语言回应：`navigator.languages` 和 `Accept-Language` 的来源。
//!
//! 设置保存在工作区，对整个程序生效。更换后打开的页面和发出的请求使用新的语言，
//! 已打开的页面重新加载后更新。

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const ENGLISH: &str = "en-US,en";

/// 系统设置里的语言。测试和无界面检查不读取，结果不随运行它的机器变化。
static SYSTEM: OnceLock<String> = OnceLock::new();

/// 读取系统的语言并开始使用。只有带真实窗口的程序启动时调用。
pub fn use_system() {
    SYSTEM.get_or_init(|| verve_page::languages::for_pages(&verve_page::languages::system()));
    WebLanguage::System.apply();
}

/// 用户选择的网站语言。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebLanguage {
    /// 跟随系统设置中的语言顺序。
    #[default]
    System,
    English,
}

impl WebLanguage {
    pub const ALL: [Self; 2] = [Self::System, Self::English];

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::English => "English",
        }
    }

    /// 逗号分隔的语言标签，按偏好从高到低。
    pub fn list(self) -> &'static str {
        match self {
            Self::System => SYSTEM.get().map_or(ENGLISH, String::as_str),
            Self::English => ENGLISH,
        }
    }

    pub fn apply(self) {
        verve::set_default_languages(self.list());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_window_every_choice_asks_for_english() {
        for choice in WebLanguage::ALL {
            assert_eq!(choice.list(), ENGLISH);
            choice.apply();
            assert_eq!(verve::default_languages(), ENGLISH);
        }
    }
}
