//! GPUI 控件与平台事件适配。可复用的输入和界面模型位于 [`crate::shell`]。

pub mod address_bar;
pub mod chrome;
pub mod components;
pub(crate) mod corners;
pub mod icons;
pub mod keys;
pub mod line_input;
pub mod palette;
mod surface;
pub use crate::url_bar::start_page;
pub mod theme;
