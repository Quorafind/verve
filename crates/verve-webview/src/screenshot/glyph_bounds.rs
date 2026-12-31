use super::*;
use verve_layout::{GlyphOrientation, PlacedGlyph};

struct Ink(i32, i32);

impl GlyphRaster for Ink {
    fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
        Some(Arc::new(GlyphMask {
            left: self.0,
            top: self.1,
            width: 3,
            height: 3,
            coverage: vec![255; 9],
        }))
    }
}

fn pixels(
    orientation: GlyphOrientation,
    origin: [f32; 2],
    ink: Ink,
    transform: Transform,
) -> Vec<usize> {
    let list = DisplayList::default();
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut painter = Painter::over(Pixmap::new(4, 4).unwrap(), &list, &images, &videos);
    painter.transforms.push(transform);
    let glyphs = vec![PlacedGlyph {
        id: 1,
        x: -2.,
        font: FontKey(1),
        byte: 0,
        is_emoji: false,
    }]
    .into();
    painter.draw_lent_glyphs((&ink, 2.), origin, 10., [1.; 4], &glyphs, orientation, None);
    painter
        .picture
        .pixels()
        .iter()
        .enumerate()
        .filter_map(|(i, pixel)| (pixel.alpha() != 0).then_some(i))
        .collect()
}

#[test]
fn lent_glyphs_keep_the_last_pixel_across_canvas_edges() {
    use GlyphOrientation::{Horizontal, VerticalUpright};
    let id = Transform::identity();
    // 负半像素先取整再加偏移。左上角只剩字形的最后一个像素。
    assert_eq!(pixels(Horizontal, [3.5, 1.], Ink(-1, -3), id), [0]);
    assert_eq!(pixels(VerticalUpright, [9., 1.], Ink(-1, -3), id), [15]);
    assert!(pixels(Horizontal, [2., 1.], Ink(-1, -3), id).is_empty());
    assert!(pixels(VerticalUpright, [10., 1.], Ink(-1, -3), id).is_empty());
}

#[test]
fn clipping_takes_the_original_coverage_rows_and_columns() {
    let mask = GlyphMask {
        left: 0,
        top: 0,
        width: 4,
        height: 3,
        coverage: (1..=12).collect(),
    };
    let (x, y, image) = mask
        .tinted((-1, -1), Some((2, 3)), &mut GlyphTint::new([1.; 4]))
        .unwrap();
    assert_eq!((x, y, image.width(), image.height()), (0, 0, 2, 2));
    let alpha: Vec<_> = image.pixels().iter().map(|p| p.alpha()).collect();
    assert_eq!(alpha, [6, 7, 10, 11]);
}

#[test]
fn color_glyphs_keep_their_own_colors_and_take_only_the_text_opacity() {
    let mask = GlyphMask {
        left: 0,
        top: 0,
        width: 2,
        height: 2,
        coverage: vec![
            255, 0, 0, 255, 0, 200, 0, 200, //
            0, 0, 100, 100, 0, 0, 0, 0,
        ],
    };
    let draw = |color, clip| {
        let (_, _, image) = mask
            .tinted((-1, 0), clip, &mut GlyphTint::new(color))
            .unwrap();
        image.data().to_vec()
    };
    assert_eq!(draw([0., 0., 1., 1.], None), mask.coverage);
    // 裁掉左侧一列后，每行只剩右侧像素。
    assert_eq!(
        draw([1., 1., 1., 0.5], Some((4, 4))),
        [0, 100, 0, 100, 0, 0, 0, 0]
    );
}

#[test]
fn glyph_tint_preserves_rounding_for_every_coverage_and_color() {
    for [r, g, b, a] in [
        [0., 0., 0., 1.],
        [1.; 4],
        [0.92, 0.2, 0.5, 0.537],
        [1., 0., 0., 0.],
    ] {
        let mut tint = GlyphTint::new([r, g, b, a]);
        for coverage in 0..=255 {
            let alpha = a * f32::from(coverage) / 255.;
            let channel = |value: f32| (value * alpha * 255.).round() as u8;
            let expected = tiny_skia::PremultipliedColorU8::from_rgba(
                channel(r),
                channel(g),
                channel(b),
                channel(1.),
            )
            .unwrap();
            assert_eq!(tint.pixel(coverage), expected);
            assert_eq!(tint.pixel(coverage), expected);
        }
    }
}

#[test]
fn lent_glyphs_cull_extreme_offsets_but_keep_translated_ink() {
    use GlyphOrientation::{Horizontal, VerticalUpright};
    let id = Transform::identity();
    assert!(pixels(Horizontal, [10., 1.], Ink(i32::MAX, 0), id).is_empty());
    assert!(pixels(VerticalUpright, [5., -10.], Ink(0, i32::MIN), id).is_empty());
    let moved = Transform::from_translate(6., 0.);
    assert_eq!(
        pixels(Horizontal, [-2., 3.], Ink(0, 0), moved),
        [12, 13, 14]
    );
}
