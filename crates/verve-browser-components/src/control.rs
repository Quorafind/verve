//! 按钮可以独立收起。隐藏面板不重置按钮偏好，也不影响原有命令与快捷键。
use super::{Component, Config};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Control {
    Back,
    Forward,
    Reload,
    Home,
    SaveSnapshot,
    EditBoost,
    SplitView,
    PrivacyShield,
    Library,
    Create,
}

impl Control {
    pub const ALL: [Self; 10] = [
        Self::Back,
        Self::Forward,
        Self::Reload,
        Self::Home,
        Self::SaveSnapshot,
        Self::EditBoost,
        Self::SplitView,
        Self::PrivacyShield,
        Self::Library,
        Self::Create,
    ];

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }

    pub fn id(self) -> &'static str {
        self.info().0
    }

    pub(super) fn menu_item(self) -> (&'static str, &'static str) {
        let (_, key, label) = self.info();
        (key, label)
    }

    fn info(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Back => ("back", "layout-control-back", "Back button"),
            Self::Forward => ("forward", "layout-control-forward", "Forward button"),
            Self::Reload => ("reload", "layout-control-reload", "Reload button"),
            Self::Home => ("home", "layout-control-home", "Home button"),
            Self::SaveSnapshot => (
                "saveSnapshot",
                "layout-control-save-snapshot",
                "Snapshot button",
            ),
            Self::EditBoost => ("editBoost", "layout-control-edit-boost", "Boost button"),
            Self::SplitView => (
                "splitView",
                "layout-control-split-view",
                "Split view button",
            ),
            Self::PrivacyShield => (
                "privacyShield",
                "layout-control-privacy-shield",
                "Privacy shield button",
            ),
            Self::Library => ("library", "layout-control-library", "Library button"),
            Self::Create => ("create", "layout-control-create", "Create button"),
        }
    }
}

impl Component {
    pub fn controls(self) -> &'static [Control] {
        use Control::*;
        match self {
            Self::Navigation => &[Back, Forward, Reload, Home],
            Self::Tools => &[SaveSnapshot, EditBoost, SplitView, PrivacyShield],
            Self::Spaces => &[Library, Create],
            _ => &[],
        }
    }
}

impl Config {
    /// 这是按钮自身的偏好，不受面板所在一侧临时收起的影响。
    pub fn control_visible(&self, control: Control) -> bool {
        !self.hidden_controls.contains(&control)
    }

    pub fn set_control_visible(&mut self, control: Control, visible: bool) {
        if visible {
            self.hidden_controls.retain(|&item| item != control);
        } else if self.control_visible(control) {
            self.hidden_controls.push(control);
        }
    }

    /// 工具组只有按钮。全部收起后让出空间，显式隐藏整个组的意图仍然独立保存。
    pub(super) fn tools_empty(&self) -> bool {
        self.hidden_controls.len() >= Component::Tools.controls().len()
            && Component::Tools
                .controls()
                .iter()
                .all(|&c| !self.control_visible(c))
    }
}
