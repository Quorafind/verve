//! Per-line horizontal float intrusion queries for inline formatting contexts.

use taffy::FloatBand;

/// Horizontal slot available for a line box at a given vertical coordinate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FloatSlot {
    /// Start x offset from the left edge of the block's content box.
    pub left: f32,
    /// End x offset from the left edge of the block's content box (`>= left`).
    pub right: f32,
    /// Next vertical coordinate strictly greater than `y` where an intruding float ends
    /// (so a line that cannot fit in the current narrowed slot can drop down and retry).
    pub next_y: Option<f32>,
    /// Whether any left or right float narrows this slot relative to `[0, width]`.
    pub intruded: bool,
}

/// Computes the horizontal slot available for a line spanning `[y, y + height)` inside a
/// content box of width `width` given sorted non-overlapping `bands`.
pub(crate) fn slot_at(bands: &[FloatBand], width: f32, y: f32, height: f32) -> FloatSlot {
    if bands.is_empty() || !width.is_finite() {
        return FloatSlot {
            left: 0.,
            right: width,
            next_y: None,
            intruded: false,
        };
    }
    let y_end = y + height.max(0.01);
    let mut left_inset = 0.0_f32;
    let mut right_inset = 0.0_f32;
    let mut next_y: Option<f32> = None;
    for band in bands {
        if band.y_end <= y + 0.001 {
            continue;
        }
        if band.y_start >= y_end - 0.001 {
            break;
        }
        if band.left_inset > 0. || band.right_inset > 0. {
            left_inset = left_inset.max(band.left_inset);
            right_inset = right_inset.max(band.right_inset);
            if band.y_end > y + 0.001 {
                next_y = Some(next_y.map_or(band.y_end, |cur| cur.min(band.y_end)));
            }
        }
    }
    let intruded = left_inset > 0. || right_inset > 0.;
    let left = left_inset.min(width);
    let right = (width - right_inset).max(left);
    FloatSlot {
        left,
        right,
        next_y,
        intruded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_left_right_and_past_float_slots() {
        let bands = [
            FloatBand {
                y_start: 0.,
                y_end: 40.,
                left_inset: 60.,
                right_inset: 200.,
            },
            FloatBand {
                y_start: 40.,
                y_end: 100.,
                left_inset: 0.,
                right_inset: 200.,
            },
        ];
        let s0 = slot_at(&bands, 600., 0., 20.);
        assert_eq!(s0.left, 60.);
        assert_eq!(s0.right, 400.);
        assert_eq!(s0.next_y, Some(40.));
        assert!(s0.intruded);

        // Straddling y=35..55 intersects both bands -> takes max insets, earliest end=40.
        let s1 = slot_at(&bands, 600., 35., 20.);
        assert_eq!(s1.left, 60.);
        assert_eq!(s1.right, 400.);
        assert_eq!(s1.next_y, Some(40.));

        let s2 = slot_at(&bands, 600., 40., 20.);
        assert_eq!(s2.left, 0.);
        assert_eq!(s2.right, 400.);
        assert_eq!(s2.next_y, Some(100.));

        let s3 = slot_at(&bands, 600., 100., 20.);
        assert_eq!(s3.left, 0.);
        assert_eq!(s3.right, 600.);
        assert!(!s3.intruded);
    }
}
