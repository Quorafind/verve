//! 窗口和网页使用浅色还是深色。设置保存在工作区，默认跟随系统。

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    /// `system` 是系统当前是否为深色。
    pub fn is_dark(self, system: bool) -> bool {
        match self {
            Self::System => system,
            Self::Light => false,
            Self::Dark => true,
        }
    }

    /// 切换按钮的结果：固定为与当前相反的外观。
    pub fn opposite(dark: bool) -> Self {
        if dark { Self::Light } else { Self::Dark }
    }
}
