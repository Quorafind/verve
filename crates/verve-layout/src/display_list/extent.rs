use verve_dom::Rect;

use super::{GlyphOrientation, PaintItem};

impl PaintItem {
    /// Where the item can draw or take the pointer, in the space of the frame it is in, with room
    /// for what a box shadow, a blur or a wavy line adds; `None` for an item that does neither
    /// (the pushes and pops). A hitbox counts: a box with nothing to paint still takes the
    /// pointer where it is, and a chunk left out of the plan takes none.
    pub fn extent(&self) -> Option<Rect> {
        let grow = |rect: &Rect, by: f32| {
            Rect::new(
                rect.x - by,
                rect.y - by,
                rect.width + 2. * by,
                rect.height + 2. * by,
            )
        };
        match self {
            PaintItem::Box(item) => {
                let by = item
                    .shadows()
                    .iter()
                    .map(|shadow| {
                        // GPUI takes the blur as the deviation of the blur and draws to three of
                        // them past the edge.
                        3. * shadow.blur
                            + shadow.spread.abs()
                            + shadow.offset[0].abs().max(shadow.offset[1].abs())
                    })
                    .fold(0., f32::max);
                Some(grow(&item.bounds, by))
            }
            PaintItem::Glyphs {
                origin,
                size,
                glyphs,
                orientation,
                ..
            } => {
                let reach = glyphs.iter().map(|glyph| glyph.x).fold(0., f32::max) + size * 1.5;
                Some(match orientation {
                    GlyphOrientation::Horizontal => Rect::new(
                        origin[0] - size * 0.5,
                        origin[1] - size * 1.2,
                        reach,
                        size * 1.8,
                    ),
                    GlyphOrientation::VerticalUpright | GlyphOrientation::VerticalSideways => {
                        Rect::new(
                            origin[0] - size * 1.2,
                            origin[1] - size * 0.5,
                            size * 2.4,
                            reach,
                        )
                    }
                    GlyphOrientation::SidewaysLr => Rect::new(
                        origin[0] - size * 1.2,
                        origin[1] - reach,
                        size * 2.4,
                        reach + size * 0.5,
                    ),
                })
            }
            PaintItem::Decoration { bounds, .. } => Some(grow(bounds, 2.)),
            // A control may draw a focus ring beyond its box.
            PaintItem::Image { bounds, .. }
            | PaintItem::Video { bounds, .. }
            | PaintItem::BackdropFilter { bounds, .. } => Some(grow(bounds, 4.)),
            PaintItem::Control(ctrl) => Some(grow(&ctrl.bounds, 4.)),
            PaintItem::BorderImage(img) => Some(grow(&img.bounds, 4.)),
            PaintItem::Scroller { viewport, .. } => Some(*viewport),
            PaintItem::Hitbox { bounds, .. } => Some(*bounds),
            _ => None,
        }
    }
}
