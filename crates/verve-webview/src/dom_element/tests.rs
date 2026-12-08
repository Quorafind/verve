//! Tests of the GPU fast paths and of the quads painted for boxes: which rounded-clip and
//! opacity groups the GPU paints, the backdrop of a border, and the radii of an outer shadow.

use super::fast_path::{command_fits_rounded_gpu, commands_pairwise_disjoint, edge_strip_radii};
use super::*;

#[test]
fn rounded_clip_gpu_accepts_full_bleed_and_edge_strips_and_rejects_partial_corner_bleed() {
    let card = Rect::new(0., 0., 200., 120.);
    let radii = [12.; 4];
    let full_fill = Shape::Fill {
        bounds: card,
        radii: [0.; 4],
        paint: Paint::Solid([1., 0., 0., 1.]),
    };
    assert!(command_fits_rounded_gpu(&full_fill, card, radii));
    let inner_fill = Shape::Fill {
        bounds: Rect::new(20., 20., 160., 80.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 1., 0., 1.]),
    };
    assert!(command_fits_rounded_gpu(&inner_fill, card, radii));
    // Full-width bottom/top edge strips tall enough for the corners inherit the two flush
    // corner radii on the GPU without offscreen software baking (e.g. video card caption bars).
    let bottom_bar = Shape::Fill {
        bounds: Rect::new(0., 82., 200., 38.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 0., 0.8]),
    };
    assert!(command_fits_rounded_gpu(&bottom_bar, card, radii));
    assert_eq!(
        edge_strip_radii(Rect::new(0., 82., 200., 38.), card, radii),
        Some([0., 0., 12., 12.])
    );
    // Partial-width or overly thin corner overlaps must still fall back to exact software clip.
    let partial_top = Shape::Fill {
        bounds: Rect::new(0., 0., 100., 30.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 1., 1.]),
    };
    assert!(!command_fits_rounded_gpu(&partial_top, card, radii));
    let thin_top = Shape::Fill {
        bounds: Rect::new(0., 0., 200., 6.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 1., 1.]),
    };
    assert!(!command_fits_rounded_gpu(&thin_top, card, radii));
}

#[test]
fn border_matching_backdrop_keeps_rgb_and_opaque_merge_rejects_translucent_fill() {
    let border = hsla([0.9, 0.91, 0.92, 1.]);
    let clear = transparent_matching(border);
    assert_eq!(clear.a, 0.);
    assert_eq!((clear.h, clear.s, clear.l), (border.h, border.s, border.l));
    assert!(opaque_quad_background(&Paint::Solid([1., 1., 1., 1.])).is_some());
    assert!(opaque_quad_background(&Paint::Solid([1., 1., 1., 0.5])).is_none());
}

#[test]
fn outer_shadow_radii_follows_css_spread_spec() {
    assert_eq!(
        screenshot::outer_shadow_radii([0., 8., 8., 0.], 4., [108., 58.]),
        [0., 12., 12., 0.]
    );
    let shrunk = screenshot::outer_shadow_radii([8., 8., 8., 8.], -4., [92., 42.]);
    assert_eq!(shrunk, [4., 4., 4., 4.]);
    let clamped = screenshot::outer_shadow_radii([30., 30., 30., 30.], 0., [20., 20.]);
    assert_eq!(clamped, [10., 10., 10., 10.]);
}

#[test]
fn opacity_gpu_detects_disjoint_vs_overlapping_commands() {
    let a = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(0., 0., 40., 20.),
            radii: [0.; 4],
            paint: Paint::Solid([1., 0., 0., 1.]),
        },
    };
    let b = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(50., 0., 40., 20.),
            radii: [0.; 4],
            paint: Paint::Solid([0., 1., 0., 1.]),
        },
    };
    let overlap = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(20., 0., 40., 20.),
            radii: [0.; 4],
            paint: Paint::Solid([0., 0., 1., 1.]),
        },
    };
    assert!(commands_pairwise_disjoint(&[a.clone(), b]));
    assert!(!commands_pairwise_disjoint(&[a, overlap]));
}
