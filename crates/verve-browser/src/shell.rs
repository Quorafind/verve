//! 与窗口框架无关的浏览器交互。宿主借用自己的标签和页面会话来生成视图和
//! 处理操作，负责执行窗口、焦点、剪贴板和绘制等平台效果。

pub mod app_menu;
pub mod brand;
pub mod browsing_data;
pub mod commands;
pub use verve_browser_components as components;
#[cfg(feature = "devtools")]
pub mod console;
#[cfg(feature = "devtools")]
pub mod console_inspect;
pub mod context_menu;
pub mod default_browser;
pub mod desk;
pub mod dialog;
pub mod downloads;
pub mod find;
pub mod frame;
pub mod icons;
pub mod inbox;
pub mod journal;
pub mod keys;
pub mod launch;
pub mod layout;
pub mod line;
pub mod little;
pub mod navigation;
pub mod palette;
pub mod panes;
pub mod preferences;
pub mod profiles;
pub mod sidebar;
pub mod surface;
pub mod switcher;
pub mod tabs;
pub mod theme;
