pub(crate) use verve_dom::css::scrollbar::Gutter;
use verve_dom::css::scrollbar::{classic_thickness, set_classic_by_default};

use crate::display_list::{ScrollbarStyle, ScrollbarWidth};

use super::{Clip, Reader};

impl ScrollbarStyle {
    /// 在进程首次样式计算或布局前选择平台默认滚动条。
    pub fn set_classic_by_default(classic: bool) -> bool {
        set_classic_by_default(classic)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClassicScrollbar {
    pub thickness: f32,
    pub gutter: Gutter,
}

pub(super) fn classic(
    reader: &Reader,
    overflow: [Clip; 2],
    scrollbar: Option<ScrollbarStyle>,
) -> Option<ClassicScrollbar> {
    if reader.node != reader.snapshot.dom.html
        && !overflow.into_iter().any(Clip::is_scroll_container)
    {
        return None;
    }
    let scrollbar = scrollbar.unwrap_or_default();
    if scrollbar.width == ScrollbarWidth::None
        || scrollbar.custom_width.is_some()
        || scrollbar.custom_height.is_some()
    {
        return None;
    }
    let thickness = classic_thickness(
        reader.text("scrollbar-width"),
        reader.text("scrollbar-color"),
    )?;
    Some(ClassicScrollbar {
        thickness,
        gutter: Gutter::parse(reader.text_or("scrollbar-gutter", "auto")),
    })
}
