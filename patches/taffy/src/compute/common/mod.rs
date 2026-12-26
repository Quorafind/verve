//! Generic code that is shared between multiple layout algorithms
pub(crate) mod alignment;

#[cfg(any(feature = "flexbox", feature = "grid"))]
pub(crate) mod baseline;

pub(crate) mod content_size;

use crate::geometry::Rect;
use crate::style::{CoreStyle, Overflow};

pub(crate) fn scrollbar_gutter(style: &impl CoreStyle, rtl: bool) -> Rect<f32> {
    style.scrollbar_gutter().unwrap_or_else(|| {
        let overflow = style.overflow();
        let width = if overflow.y == Overflow::Scroll { style.scrollbar_width() } else { 0.0 };
        let height = if overflow.x == Overflow::Scroll { style.scrollbar_width() } else { 0.0 };
        Rect {
            left: if rtl { width } else { 0.0 },
            right: if rtl { 0.0 } else { width },
            top: 0.0,
            bottom: height,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::scrollbar_gutter;
    use crate::geometry::{Point, Rect};
    use crate::style::{Overflow, Style};

    #[test]
    fn explicit_gutters_override_legacy_overflow() {
        let mut style: Style = Style::default();
        style.overflow = Point { x: Overflow::Scroll, y: Overflow::Scroll };
        style.scrollbar_width = 12.0;
        assert_eq!(scrollbar_gutter(&style, true), Rect { left: 12.0, right: 0.0, top: 0.0, bottom: 12.0 });
        let physical = Rect { left: 3.0, right: 5.0, top: 7.0, bottom: 11.0 };
        style.scrollbar_gutter = Some(physical);
        assert_eq!(scrollbar_gutter(&style, false), physical);
        assert_eq!(scrollbar_gutter(&style, true), physical);
    }
}

#[cfg(feature = "block_layout")]
pub(crate) mod turned;
