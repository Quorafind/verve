//! Tests of the GPU fast paths and of the quads painted for boxes: which rounded-clip and
//! opacity groups the GPU paints, the backdrop of a border, and the radii of an outer shadow.

use super::fast_path::{
    command_fits_rounded_gpu, commands_pairwise_disjoint, edge_strip_radii,
    flatten_rounded_clip_group,
};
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
    // Single-corner flush rectangles (e.g. offset cover overlay clipped to bottom-right) inherit
    // just that corner's radius on the GPU.
    let single_corner = Shape::Fill {
        bounds: Rect::new(0., 0., 100., 30.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 1., 1.]),
    };
    assert!(command_fits_rounded_gpu(&single_corner, card, radii));
    assert_eq!(
        edge_strip_radii(Rect::new(0., 0., 100., 30.), card, radii),
        Some([12., 0., 0., 0.])
    );
    // Partial corner-arc intersections or overly thin strips must still fall back to software clip.
    let partial_arc = Shape::Fill {
        bounds: Rect::new(5., 0., 100., 30.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 1., 1.]),
    };
    assert!(!command_fits_rounded_gpu(&partial_arc, card, radii));
    let thin_top = Shape::Fill {
        bounds: Rect::new(0., 0., 200., 6.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 1., 1.]),
    };
    assert!(!command_fits_rounded_gpu(&thin_top, card, radii));
}

#[test]
fn rounded_clip_gpu_clips_overflowing_covers() {
    use super::fast_path::apply_rounded_clip_shape;

    // Bilibili 141x80 cover card with offset overlay (`@0,10` and `@10,10`) and 767x99 banner
    // with 320x100 child overflowing by 1px.
    let card = Rect::new(100., 200., 141., 80.);
    let radii = [6.; 4];
    let bottom_overflow = Shape::Picture {
        bounds: Rect::new(100., 210., 141., 80.),
        visible: Rect::new(100., 210., 141., 80.),
        radii: [0.; 4],
        image: verve_layout::ImageKey(1),
        frame: 0,
        alpha: 1.,
    };
    assert!(command_fits_rounded_gpu(&bottom_overflow, card, radii));
    match apply_rounded_clip_shape(&bottom_overflow, card, radii) {
        Some(Shape::Picture {
            bounds,
            visible,
            radii: r,
            ..
        }) => {
            // `bounds` stays unclipped so GPU UV mapping stays exact; `visible` clips to `card`.
            assert_eq!(bounds, Rect::new(100., 210., 141., 80.));
            assert_eq!(visible, Rect::new(100., 210., 141., 70.));
            assert_eq!(r, [0., 0., 6., 6.]);
        }
        other => panic!("unexpected shape: {other:?}"),
    }

    let corner_overflow = Shape::Fill {
        bounds: Rect::new(110., 210., 141., 80.),
        radii: [0.; 4],
        paint: Paint::Solid([0., 0., 0., 0.5]),
    };
    assert!(command_fits_rounded_gpu(&corner_overflow, card, radii));
    match apply_rounded_clip_shape(&corner_overflow, card, radii) {
        Some(Shape::Fill {
            bounds, radii: r, ..
        }) => {
            assert_eq!(bounds, Rect::new(110., 210., 131., 70.));
            assert_eq!(r, [0., 0., 6., 0.]);
        }
        other => panic!("unexpected shape: {other:?}"),
    }

    let banner = Rect::new(0., 0., 767., 99.);
    let right_img = Shape::Picture {
        bounds: Rect::new(447., 0., 320., 100.),
        visible: Rect::new(447., 0., 320., 100.),
        radii: [0.; 4],
        image: verve_layout::ImageKey(2),
        frame: 0,
        alpha: 1.,
    };
    assert!(command_fits_rounded_gpu(&right_img, banner, [5.; 4]));
}

#[test]
fn rounded_clip_gpu_flattens_axis_aligned_transforms() {
    // Pure translation and axis-aligned scaleX progress bars flatten cleanly; rotations reject.
    let progress = vec![
        Command {
            clip: None,
            shape: Shape::TransformBegin([0.5, 0., 0., 1., 10., 0.]),
        },
        Command {
            clip: None,
            shape: Shape::Fill {
                bounds: Rect::new(0., 0., 200., 4.),
                radii: [0.; 4],
                paint: Paint::Solid([0., 0.6, 1., 1.]),
            },
        },
        Command {
            clip: None,
            shape: Shape::TransformEnd,
        },
    ];
    let flat = flatten_rounded_clip_group(&progress).expect("scaleX progress flattens");
    assert_eq!(flat.len(), 1);
    match &flat[0].shape {
        Shape::Fill { bounds, .. } => assert_eq!(*bounds, Rect::new(10., 0., 100., 4.)),
        other => panic!("unexpected flattened shape: {other:?}"),
    }

    let rotated = vec![
        Command {
            clip: None,
            shape: Shape::TransformBegin([0., 1., -1., 0., 0., 0.]),
        },
        Command {
            clip: None,
            shape: Shape::Fill {
                bounds: Rect::new(0., 0., 20., 20.),
                radii: [0.; 4],
                paint: Paint::Solid([1., 0., 0., 1.]),
            },
        },
        Command {
            clip: None,
            shape: Shape::TransformEnd,
        },
    ];
    assert!(flatten_rounded_clip_group(&rotated).is_none());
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
fn square_shadow_cutout_strips_cover_exterior_without_overlap_or_interior_bleed() {
    let box_rect = Rect::new(100., 80., 200., 120.);
    let strips: Vec<Rect> = shadow_cutout_strips(box_rect, [4., 6.], 8., 2.)
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(strips.len(), 4);
    let overlaps = |a: Rect, b: Rect| {
        a.intersection(&b)
            .is_some_and(|r| r.width > 0. && r.height > 0.)
    };
    for (i, a) in strips.iter().enumerate() {
        assert!(
            !overlaps(*a, box_rect),
            "strip {a:?} must not overlap interior {box_rect:?}"
        );
        for b in &strips[i + 1..] {
            assert!(
                !overlaps(*a, *b),
                "strips {a:?} and {b:?} must be pairwise disjoint"
            );
        }
    }
    let reach = (8.0_f32 * 1.5).ceil() + 2.;
    let full_w = box_rect.width + 2. * (2. + reach);
    let full_h = box_rect.height + 2. * (2. + reach);
    let expected_area = full_w * full_h - box_rect.width * box_rect.height;
    let strip_area: f32 = strips.iter().map(|s| s.width * s.height).sum();
    assert!((strip_area - expected_area).abs() < 1e-2);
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

#[test]
fn rounded_clip_flattens_invisible_and_gpu_safe_opacity_overlays() {
    let cover = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(0., 0., 200., 120.),
            radii: [0.; 4],
            paint: Paint::Solid([0.2, 0.3, 0.4, 1.]),
        },
    };
    let hidden_hover = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(10., 10., 180., 100.),
            radii: [0.; 4],
            paint: Paint::Solid([0., 0., 0., 0.5]),
        },
    };
    let fade_badge = Command {
        clip: None,
        shape: Shape::Fill {
            bounds: Rect::new(140., 90., 40., 18.),
            radii: [0.; 4],
            paint: Paint::Solid([0., 0., 0., 1.]),
        },
    };
    let group = vec![
        cover.clone(),
        Command {
            clip: None,
            shape: Shape::OpacityBegin(0.),
        },
        hidden_hover,
        Command {
            clip: None,
            shape: Shape::OpacityEnd,
        },
        Command {
            clip: None,
            shape: Shape::OpacityBegin(0.5),
        },
        fade_badge,
        Command {
            clip: None,
            shape: Shape::OpacityEnd,
        },
    ];
    let flat = flatten_rounded_clip_group(&group).expect("gpu-safe rounded clip group");
    assert_eq!(flat.len(), 2);
    match &flat[1].shape {
        Shape::Fill {
            paint: Paint::Solid(rgba),
            ..
        } => assert!((rgba[3] - 0.5).abs() < 1e-5),
        other => panic!("unexpected flattened shape: {other:?}"),
    }
}

#[test]
fn cursor_hitbox_filter_drops_redundant_arrows_and_preserves_occlusion() {
    let viewport = [0., 0., 800., 600.];
    let layers = vec![
        ([0., 0., 800., 600.], CursorStyle::Arrow),
        ([0., 0., 800., 40.], CursorStyle::Arrow),
        ([10., 10., 120., 30.], CursorStyle::IBeam),
        ([0., 40., 800., 80.], CursorStyle::Arrow),
        ([10., 50., 120., 70.], CursorStyle::PointingHand),
        // Overlay covering the middle of the IBeam and PointingHand boxes must be kept.
        ([50., 0., 90., 100.], CursorStyle::Arrow),
        // Non-overlapping footer below everything can be dropped.
        ([0., 200., 800., 240.], CursorStyle::Arrow),
    ];
    let mut filter = CursorHitboxFilter::default();
    let mut emitted = vec![(viewport, CursorStyle::Arrow)];
    for &(rect, style) in &layers {
        if filter.should_emit(rect, style) {
            emitted.push((rect, style));
        }
    }
    // 1 base + 2 non-Arrow + 1 occluding Arrow overlay = 4 (vs 7 raw).
    assert_eq!(emitted.len(), 4);

    let cursor_at = |stack: &[([f32; 4], CursorStyle)], x: f32, y: f32| {
        stack
            .iter()
            .rev()
            .find(|(r, _)| x >= r[0] && x < r[2] && y >= r[1] && y < r[3])
            .map_or(CursorStyle::Arrow, |(_, s)| *s)
    };
    for y in (5..250).step_by(10) {
        for x in (5..200).step_by(10) {
            assert_eq!(
                cursor_at(&emitted, x as f32, y as f32),
                cursor_at(&layers, x as f32, y as f32),
                "cursor mismatch at ({x}, {y})"
            );
        }
    }
}
