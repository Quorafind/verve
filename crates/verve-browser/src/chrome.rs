//! 旧导出入口；外观组件和配色定义位于 `ui` 模块。

pub use crate::ui::chrome::{
    DEFAULT_SIDEBAR_WIDTH, DraggedTab, FRAME_PAD, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, NavButtons,
    TOP_FRAME_HEIGHT, TabActionCallback, TopFrameProps, nav_button, render_canvas_frame,
    render_hover_pill, render_sidebar_resize_handle, render_status_pill, render_top_frame,
};
pub use crate::ui::icons::ChromeIcon;
