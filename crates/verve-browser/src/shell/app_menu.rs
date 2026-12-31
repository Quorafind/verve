//! 应用菜单的共享描述。命令只记录快捷键，宿主点击菜单时派发同一组按键，
//! 菜单因此与键盘共用一条执行路径，也遵守面板、网页和输入法的优先级。

/// 打开清除浏览数据的设置，沿用其他浏览器的按键。
pub const CLEAR_DATA: &str = if cfg!(target_os = "macos") {
    "Ctrl+Shift+Backspace"
} else {
    "Ctrl+Shift+Delete"
};

/// 由宿主调用系统接口完成的动作。全屏项由 macOS 自动加入 View 菜单。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    About,
    Hide,
    HideOthers,
    ShowAll,
    Minimize,
    Zoom,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    /// 快捷键使用 `Ctrl+Shift+N` 写法，`Ctrl` 代表平台的主修饰键。
    Press(&'static str, &'static str),
    Role(&'static str, Role, &'static str),
    Separator,
}

#[derive(Clone, Copy, Debug)]
pub struct Menu {
    pub title: &'static str,
    pub items: &'static [Item],
}

use super::commands::{FEEDBACK_LABEL, FEEDBACK_SHORTCUT};
use Item::{Press, Separator};

pub const MENUS: &[Menu] = &[
    Menu {
        title: super::navigation::APP_NAME,
        items: &[
            Item::Role("About Verve Browser", Role::About, ""),
            Separator,
            Press("Settings…", "Ctrl+,"),
            Separator,
            Item::Role("Hide Verve Browser", Role::Hide, "Ctrl+H"),
            Item::Role("Hide Others", Role::HideOthers, "Ctrl+Alt+H"),
            Item::Role("Show All", Role::ShowAll, ""),
            Separator,
            Item::Role("Quit Verve Browser", Role::Quit, "Ctrl+Q"),
        ],
    },
    Menu {
        title: "File",
        items: &[
            Press("New Tab", "Ctrl+T"),
            Press("New Little Window", "Ctrl+Shift+N"),
            Press("New Split Pane", "Ctrl+Shift+="),
            Separator,
            Press("Save Snapshot", "Ctrl+Shift+S"),
            Separator,
            Press("Close Tab", "Ctrl+W"),
        ],
    },
    Menu {
        title: "Edit",
        items: &[
            Press("Undo", "Ctrl+Z"),
            Press("Redo", "Ctrl+Shift+Z"),
            Separator,
            Press("Cut", "Ctrl+X"),
            Press("Copy", "Ctrl+C"),
            Press("Paste", "Ctrl+V"),
            Press("Select All", "Ctrl+A"),
            Separator,
            Press("Copy Page URL", "Ctrl+Shift+C"),
            Press(FEEDBACK_LABEL, FEEDBACK_SHORTCUT),
            Separator,
            Press("Find in Page…", "Ctrl+F"),
            Press("Find Next", "Ctrl+G"),
            Press("Find Previous", "Ctrl+Shift+G"),
        ],
    },
    Menu {
        title: "View",
        items: &[
            Press("Open Location…", "Ctrl+L"),
            Press("Reload Page", "Ctrl+R"),
            Separator,
            Press("Actual Size", "Ctrl+0"),
            Press("Zoom In", "Ctrl+="),
            Press("Zoom Out", "Ctrl+-"),
            Separator,
            Press("Show or Hide Sidebar", "Ctrl+S"),
            Press("Customize Layout…", "Ctrl+Shift+U"),
            Press("Boost This Site…", "Ctrl+Shift+B"),
            #[cfg(feature = "devtools")]
            Separator,
            #[cfg(feature = "devtools")]
            Press("Developer Console", "Ctrl+Shift+I"),
        ],
    },
    Menu {
        title: "History",
        items: &[
            Press("Back", "Ctrl+["),
            Press("Forward", "Ctrl+]"),
            Separator,
            Press("Browsing History…", "Ctrl+Y"),
            Press("Saved Snapshots…", "Ctrl+Shift+H"),
            Press("Archived Tabs…", "Ctrl+Shift+T"),
            Separator,
            Press("Downloads…", "Ctrl+J"),
            Separator,
            Press("Clear Browsing Data…", CLEAR_DATA),
        ],
    },
    Menu {
        title: "Window",
        items: &[
            Item::Role("Minimize", Role::Minimize, "Ctrl+M"),
            Item::Role("Zoom", Role::Zoom, ""),
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shortcut_is_unique_and_names_the_primary_modifier() {
        let mut seen = std::collections::BTreeSet::new();
        for item in MENUS.iter().flat_map(|menu| menu.items) {
            let keys = match item {
                Press(_, keys) => keys,
                Item::Role(_, _, keys) if !keys.is_empty() => keys,
                _ => continue,
            };
            assert!(keys.starts_with("Ctrl+"), "{keys}");
            assert!(seen.insert(keys), "{keys} appears twice");
        }
    }
}
