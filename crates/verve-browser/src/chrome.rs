//! 旧导出入口；外观组件和配色定义位于 `ui` 模块。

pub use crate::ui::chrome::{
    DEFAULT_SIDEBAR_WIDTH, DraggedTab, FRAME_PAD, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, NavButtons,
    SidebarProps, TOP_FRAME_HEIGHT, TabActionCallback, TabHoverSlotCallback, TabIndexCallback,
    TabMoveCallback, TabStripActions, TabStripItem, TopFrameProps, nav_button, render_canvas_frame,
    render_hover_pill, render_sidebar, render_sidebar_resize_handle, render_top_frame,
};
pub use crate::ui::icons::ChromeIcon;
