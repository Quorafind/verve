//! Tests of the software painter: display lists drawn into pictures and read back pixel by
//! pixel.

use super::layers::clip_layer;
use super::*;
use crate::plan::TextClipPlan;
use verve_layout::{Border, BorderLine, Fill as ListFill, PaintItem};

mod html;
mod pictures;

#[test]
fn clearing_svg_cache_only_affects_the_calling_render_thread() {
    let key = (ImageKey(1), 1, 1, None);
    SHARED_VECTOR_PIXMAPS.with(|slot| {
        let pixel = Arc::new(Pixmap::new(1, 1).expect("pixel"));
        slot.borrow_mut().insert(key, pixel.clone());
        std::thread::spawn(clear_vector_cache)
            .join()
            .expect("render thread");
        assert_eq!(Arc::strong_count(&pixel), 2);
        clear_vector_cache();
        assert_eq!(Arc::strong_count(&pixel), 1);
        assert_eq!(slot.borrow().bytes, 0);
    });
}

fn list(items: Vec<PaintItem>) -> DisplayList {
    DisplayList {
        revision: 1,
        items: items.into(),
        rasters: Default::default(),
        vectors: Default::default(),
        root: None,
        ..DisplayList::default()
    }
}

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [u8; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
}

#[test]
fn viewport_reuses_storage_and_clears_the_previous_background() {
    struct Empty;
    impl GlyphRaster for Empty {
        fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
            None
        }
    }
    let raster = LayerRaster {
        list: &list(vec![]),
        images: &ImageTable::default(),
        videos: &VideoFrameTable::default(),
        glyphs: &Empty,
        scale: 1.25,
    };
    let paint = |size, bg, previous| {
        raster
            .render_viewport(size, bg, &|_| None, previous)
            .expect("frame")
    };
    let first = paint((25, 15), Some([1.; 4]), None);
    let ptr = first.data().as_ptr();
    assert_eq!(pixel(&first, 12, 8), [255; 4]);
    let second = paint((25, 15), None, Some(first));
    assert_eq!(second.data().as_ptr(), ptr);
    assert_eq!(pixel(&second, 12, 8), [0; 4]);
    let last = paint((30, 20), Some([1., 0., 0., 1.]), Some(second));
    assert_eq!(pixel(&last, 29, 19), [255, 0, 0, 255]);
}

fn subpixel_box_and_glyph() -> DisplayList {
    list(vec![
        PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
            1,
            Rect::new(1.5, 1., 0.5, 1.),
            [0.; 4],
            [1., 0., 0., 1.],
        ))),
        PaintItem::Glyphs {
            node: 2,
            origin: [2., 10.],
            font: FontKey(1),
            size: 8.,
            color: [0., 0., 0., 1.],
            glyphs: vec![verve_layout::PlacedGlyph {
                id: 1,
                x: 4.,
                font: FontKey(1),
                byte: 0,
                is_emoji: false,
            }]
            .into(),
            orientation: verve_layout::GlyphOrientation::Horizontal,
        },
    ])
}

#[test]
fn device_viewport_scales_subpixel_boxes_glyph_size_and_pen_once() {
    struct Sample(f32);
    impl GlyphRaster for Sample {
        fn glyph(&self, _: FontKey, _: u32, size: f32) -> Option<Arc<GlyphMask>> {
            assert_eq!(size, self.0);
            Some(Arc::new(GlyphMask {
                left: 1,
                top: -1,
                width: 1,
                height: 1,
                coverage: vec![255],
            }))
        }
    }
    let list = subpixel_box_and_glyph();
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let frame = render_viewport_with_text(
        &list,
        &images,
        &videos,
        (32, 24, 2.),
        Some([1.; 4]),
        &|_| None,
        &Sample(16.),
    )
    .unwrap();
    assert_eq!(pixel(&frame, 3, 2), [255, 0, 0, 255]);
    assert_eq!(pixel(&frame, 2, 2), [255; 4]);
    // 字形左上角偏移已是设备像素，不再乘比例。
    assert_eq!(pixel(&frame, 13, 19), [0, 0, 0, 255]);
    assert_eq!(pixel(&frame, 12, 19), [255; 4]);
    // 同一字形经局部图层平移和蒙版嵌套后，仍使用宿主字形及原始 DPR。
    let mut commands = plan::plan(&list, &|_| None).commands;
    commands.insert(
        0,
        Command {
            clip: None,
            shape: Shape::MaskBegin(Arc::new(plan::MaskPlan {
                bounds: Rect::new(4., 7., 5., 5.),
                layers: vec![],
                clip_shape: Some(verve_layout::ClipPathShape::Circle {
                    cx: 2.5,
                    cy: 2.5,
                    r: 2.5,
                }),
            })),
        },
    );
    commands.push(Command {
        clip: None,
        shape: Shape::MaskEnd,
    });
    let raster = LayerRaster {
        list: &list,
        images: &images,
        videos: &videos,
        glyphs: &Sample(16.),
        scale: 2.,
    };
    let tile = raster.render(&commands, (7, 11), (12, 14), None).unwrap();
    assert_eq!(pixel(&tile, 6, 8), [0, 0, 0, 255]);
    assert_eq!(pixel(&tile, 5, 8), [0; 4]);
    let screenshot = render_with_text(
        &list,
        &images,
        &videos,
        (16, 12),
        Some([1.; 4]),
        &|_| None,
        &Sample(8.),
    )
    .unwrap();
    assert_eq!(pixel(&screenshot, 7, 9), [0, 0, 0, 255]);
}

fn mask_page(layers: Vec<verve_layout::MaskLayer>) -> DisplayList {
    list(vec![
        PaintItem::PushMask(std::sync::Arc::new(verve_layout::MaskItem {
            bounds: Rect::new(0., 0., 40., 10.),
            scrolls: Vec::new(),
            layers,
            clip_shape: None,
        })),
        PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
            1,
            Rect::new(0., 0., 40., 10.),
            [0.; 4],
            [0., 0., 0., 1.],
        ))),
        PaintItem::PopMask,
    ])
}

fn fade_out(composite: verve_layout::Composite, luminance: bool) -> verve_layout::MaskLayer {
    let opaque = if luminance { [1.; 4] } else { [0., 0., 0., 1.] };
    verve_layout::MaskLayer {
        fills: vec![ListFill::Linear {
            angle: 90.,
            stops: vec![(opaque, 0.), ([0.; 4], 1.)],
        }],
        composite,
        luminance,
    }
}

fn shown(page: &DisplayList, x: u32) -> u8 {
    let picture = render(page, (40, 10), Some([1.; 4]), &|_| None).unwrap();
    255 - pixel(&picture, x, 5)[0]
}

#[test]
fn a_mask_lets_the_box_show_where_it_covers_and_a_layer_less_mask_shows_nothing() {
    use verve_layout::Composite::{Add, DestinationOut, Exclude, Intersect, Subtract};
    // A black box on white, masked by a fade from opaque on the left to clear on the right.
    let fade = mask_page(vec![fade_out(Add, false)]);
    assert!(shown(&fade, 2) > 225, "{}", shown(&fade, 2));
    assert!(shown(&fade, 37) < 20, "{}", shown(&fade, 37));
    // The same fade as luminance (white to transparent white): the box shows as much.
    let lum = mask_page(vec![fade_out(Add, true)]);
    assert!(shown(&lum, 2) > 200 && shown(&lum, 37) < 20);
    assert_eq!(shown(&mask_page(Vec::new()), 20), 0);
    // The fade over a solid layer: add shows everything, subtract nothing, intersect the fade,
    // and exclude and destination-out the opposite fade.
    let solid = verve_layout::MaskLayer {
        fills: vec![ListFill::Color([0., 0., 0., 1.])],
        composite: Add,
        luminance: false,
    };
    let with = |composite| mask_page(vec![fade_out(composite, false), solid.clone()]);
    let at = |composite, x| shown(&with(composite), x);
    assert!(at(Add, 2) > 225 && at(Add, 37) > 225);
    assert!(at(Subtract, 2) < 20 && at(Subtract, 37) < 20);
    assert!(at(Intersect, 2) > 225 && at(Intersect, 37) < 20);
    assert!(at(Exclude, 2) < 20 && at(Exclude, 37) > 225);
    assert!(at(DestinationOut, 2) < 20 && at(DestinationOut, 37) > 225);
}

#[test]
fn single_layer_coverage_matches_an_intersection_with_opaque_white() {
    use verve_layout::Composite::{Add, Intersect};
    let white = verve_layout::MaskLayer {
        fills: vec![ListFill::Color([1.; 4])],
        composite: Add,
        luminance: false,
    };
    for luminance in [false, true] {
        let single = mask_page(vec![fade_out(Add, luminance)]);
        let layered = mask_page(vec![fade_out(Intersect, luminance), white.clone()]);
        let paint = |page: &DisplayList| render(page, (40, 10), None, &|_| None).unwrap();
        assert_eq!(paint(&single).data(), paint(&layered).data());
    }
}

#[test]
fn a_mask_made_of_a_picture_shows_the_box_where_the_picture_is() {
    // A 1x1 opaque picture as a 20x10 tile, once: the left half of a 40x10 box shows.
    let key = ImageKey(8);
    let table = table_of(key, 1, &[0, 0, 0, 255]);
    let layer = verve_layout::MaskLayer {
        fills: vec![ListFill::Picture {
            image: key,
            area: Rect::new(0., 0., 40., 10.),
            tile: Rect::new(0., 0., 20., 10.),
            step: [20., 10.],
            count: [1, 1],
            frame: 0,
            fixed: false,
        }],
        composite: verve_layout::Composite::Add,
        luminance: false,
    };
    let page = mask_page(vec![layer]);
    let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
    assert_eq!(pixel(&picture, 5, 5), [0, 0, 0, 255]);
    assert_eq!(pixel(&picture, 35, 5), [255, 255, 255, 255]);
    // Without the picture in the table the layer shows nothing, and so does the box.
    let missing = render_with(
        &page,
        &ImageTable::default(),
        (40, 10),
        Some([1.; 4]),
        &|_| None,
    )
    .unwrap();
    assert_eq!(pixel(&missing, 5, 5), [255, 255, 255, 255]);
}

#[test]
fn a_picture_is_stretched_over_its_rectangle_and_cut_to_its_clip() {
    // Two pixels side by side, straight-alpha BGRA: red, then blue.
    let bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(vec![0, 0, 255, 255, 255, 0, 0, 255]);
    let frames = verve_layout::ImageFrames {
        width: 2,
        height: 1,
        frames: vec![(bytes, std::time::Duration::ZERO)],
        loops: 1,
    };
    let key = ImageKey(5);
    let table = ImageTable::new([(key, std::sync::Arc::new(frames))].into());
    let page = list(vec![PaintItem::Image {
        node: 1,
        bounds: Rect::new(0., 0., 40., 10.),
        clip: Rect::new(0., 0., 35., 10.),
        image: key,
        fit: verve_layout::ObjectFit::Fill,
        frame: 0,
    }]);
    let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
    // The texels' centers are at 10 and 30: the sampling blends between them, and is the
    // texel's color on either side.
    assert_eq!(pixel(&picture, 5, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&picture, 33, 5), [0, 0, 255, 255]);
    // Past the clip the page shows through.
    assert_eq!(pixel(&picture, 37, 5), [255, 255, 255, 255]);
}

fn table_of(key: ImageKey, width: u32, bgra: &[u8]) -> ImageTable {
    let frames = verve_layout::ImageFrames {
        width,
        height: (bgra.len() / 4) as u32 / width,
        frames: vec![(std::sync::Arc::from(bgra), std::time::Duration::ZERO)],
        loops: 1,
    };
    ImageTable::new([(key, std::sync::Arc::new(frames))].into())
}

#[test]
fn clip_masks_share_storage_and_covering_rectangles_need_no_bitmap() {
    let list = list(vec![]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut painter = Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    assert!(painter.mask_of(Rect::new(-1.25, 0., 9.25, 8.)).is_none());
    let rect = Rect::new(2., 0., 6., 8.);
    let first = painter.mask_of(rect).unwrap();
    assert!(Arc::ptr_eq(&first, &painter.mask_of(rect).unwrap()));
    let other = painter.mask_of(Rect::new(0., 0., 7., 8.)).unwrap();
    assert!(!Arc::ptr_eq(&first, &other));
    assert_eq!(&first.data()[..3], &[0, 0, 255]);
    assert_eq!(&other.data()[6..8], &[255, 0]);
}

#[test]
fn invisible_effect_layers_skip_children_but_keep_translated_and_blurred_ink() {
    use std::cell::Cell;
    struct Counter(Cell<usize>);
    impl GlyphRaster for Counter {
        fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
            self.0.set(self.0.get() + 1);
            Some(Arc::new(GlyphMask {
                left: 0,
                top: 0,
                width: 4,
                height: 4,
                coverage: vec![255; 16],
            }))
        }
    }
    let list = list(vec![]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let count = Counter(Cell::new(0));
    let mut painter = Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    painter.glyphs = Some((&count, 1.));
    let bounds = Rect::new(2., 30., 4., 4.);
    let glyph = Command {
        clip: None,
        shape: Shape::Glyphs {
            bounds,
            origin: [bounds.x, bounds.y],
            size: 4.,
            color: [1.; 4],
            glyphs: vec![verve_layout::PlacedGlyph {
                id: 1,
                x: 0.,
                font: FontKey(1),
                byte: 0,
                is_emoji: false,
            }]
            .into(),
            orientation: verve_layout::GlyphOrientation::Horizontal,
        },
    };
    let group = std::slice::from_ref(&glyph);
    painter.draw_opacity_group(0.5, group);
    painter.draw_filtered(bounds, &[FilterOp::Blur(2.)], group);
    painter.draw_text_clip(
        &TextClipPlan {
            bounds,
            fills: vec![],
        },
        group,
    );
    painter.run(&[
        Command {
            clip: None,
            shape: Shape::MaskBegin(Arc::new(plan::MaskPlan {
                bounds,
                layers: vec![],
                clip_shape: Some(verve_layout::ClipPathShape::Circle {
                    cx: 2.,
                    cy: 2.,
                    r: 2.,
                }),
            })),
        },
        glyph.clone(),
        Command {
            clip: None,
            shape: Shape::MaskEnd,
        },
    ]);
    assert_eq!(count.0.get(), 0);
    // 图元本身在画布下方，滤镜的外扩区域仍能进入画布。
    painter.transforms.push(Transform::from_translate(0., -20.));
    painter.draw_filtered(bounds, &[FilterOp::Blur(2.)], group);
    assert_eq!(count.0.get(), 1);
    painter.picture.fill(Color::TRANSPARENT);
    painter.transforms.push(Transform::from_translate(0., -28.));
    painter.draw_opacity_group(0., group);
    assert_eq!(count.0.get(), 1);
    painter.draw_opacity_group(0.5, group);
    assert_eq!(count.0.get(), 2);
    assert_eq!(pixel(&painter.picture, 3, 3), [128; 4]);
}

#[test]
fn group_opacity_matches_per_byte_rounding_for_small_and_large_layers() {
    for size in [2, 64] {
        for factor in [0.01_f32, 0.125, 0.5, 0.82, 0.998] {
            let mut pixels: Vec<u8> = (0..=255).cycle().take(256 * size).collect();
            let expected: Vec<_> = pixels
                .iter()
                .map(|&v| (f32::from(v) * factor).round() as u8)
                .collect();
            scale_opacity(&mut pixels, factor);
            assert_eq!(pixels, expected);
        }
    }
}

#[test]
fn gradient_fill_reuses_the_same_pixmap_for_the_whole_paint() {
    let key = ImageKey(42);
    let mut list = list(vec![]);
    list.rasters = Arc::new(vec![verve_layout::RasterSpec {
        key,
        size: [3., 4.],
        gradient: verve_layout::Gradient::Linear {
            direction: verve_layout::LinearDirection::Angle(180.),
            stops: [[1., 0., 0., 1.], [0., 0., 1., 1.]]
                .into_iter()
                .map(|color| verve_layout::ColorStop {
                    color,
                    position: None,
                })
                .collect(),
            repeating: false,
        },
    }]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut painter = Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    let first = painter.raster(key).unwrap();
    assert!(Arc::ptr_eq(&first, &painter.raster(key).unwrap()));
    assert_eq!(first.width(), 3);
}

#[test]
fn a_disjoint_rounded_group_never_paints_its_contents() {
    let list = list(vec![]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut painter = Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    let bounds = Rect::new(2., 30., 4., 6.);
    let fill = Command {
        clip: Some(Rect::new(2., 0., 6., 8.)),
        shape: Shape::Fill {
            bounds,
            radii: [1.; 4],
            paint: Fill::Solid([1.; 4]),
        },
    };
    painter.draw(&fill);
    assert!(painter.mask.is_none());
    painter.draw_rounded_clip(bounds, [1.; 4], std::slice::from_ref(&fill));
    assert!(painter.picture.data().iter().all(|&x| x == 0));
    painter.transforms.push(Transform::from_translate(0., -29.));
    painter.draw_rounded_clip(bounds, [1.; 4], &[Command { clip: None, ..fill }]);
    assert!(painter.picture.data().iter().any(|&x| x != 0));
}

#[test]
fn bgra_conversion_matches_canvas_for_every_alpha_and_channel() {
    let mut bytes = Vec::new();
    for a in 0..=255u8 {
        for c in 0..=255u8 {
            bytes.extend_from_slice(&[c, c.rotate_left(1), 255 - c, a]);
        }
    }
    // 包括完整不透明块，以及仅最后一个像素半透明的尾块。
    bytes.extend([21, 34, 55, 255].repeat(1024 + 255));
    bytes.extend_from_slice(&[4, 19, 61, 127]);
    let actual = bgra_to_pixmap(&bytes, 256, 261).unwrap();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    verve_dom::canvas::premultiply(&mut bytes);
    assert_eq!(actual.data(), bytes.as_slice());
    assert!(bgra_to_pixmap(&bytes[..3], 1, 1).is_none());
}

#[test]
fn offscreen_device_clip_skips_mask_and_image_even_under_translation() {
    let key = ImageKey(43);
    let images = table_of(key, 2, &[7, 50, 210, 255, 170, 90, 0, 128]);
    let list = list(vec![]);
    let videos = VideoFrameTable::default();
    let paint = || Painter::over(Pixmap::new(8, 8).unwrap(), &list, &images, &videos);
    let bounds = Rect::new(20., 0., 8., 8.);
    for (clip, skipped) in [
        (Rect::new(20., 0., 8., 8.), true),
        (Rect::new(-12., 0., 8., 8.), true),
        (Rect::new(7.25, 0., 8., 8.), false),
        (Rect::new(20., 0., 0., 8.), false),
    ] {
        let mut actual = paint();
        let mut reference = paint();
        let transform = Transform::from_translate(-20., 0.);
        actual.transforms.push(transform);
        reference.transforms.push(transform);
        actual.draw(&Command {
            clip: Some(clip),
            shape: Shape::Picture {
                bounds,
                visible: bounds,
                radii: [0.; 4],
                image: key,
                frame: 0,
                alpha: 1.,
            },
        });
        let mask = reference.mask_of(clip);
        reference.page_picture(bounds, bounds, [0.; 4], (key, 0, 1.), mask.as_deref());
        assert_eq!(actual.picture.data(), reference.picture.data());
        assert_eq!(actual.pages.is_empty(), skipped);
        if skipped {
            assert!(actual.mask.is_none());
        }
    }
}

#[test]
fn background_tiles_are_painted_where_they_are_and_not_over_the_gaps() {
    // A 1x1 green picture as 5x5 tiles every 10px, 2x2 of them, in a 20x20 area.
    let key = ImageKey(7);
    let table = table_of(key, 1, &[0, 255, 0, 255]);
    let page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            1,
            Rect::new(0., 0., 20., 20.),
            [0.; 4],
            None,
            vec![ListFill::Picture {
                image: key,
                area: Rect::new(0., 0., 20., 20.),
                tile: Rect::new(0., 0., 5., 5.),
                step: [10., 10.],
                count: [2, 2],
                frame: 0,
                fixed: false,
            }],
            Vec::new(),
            Border::NONE,
            Vec::new(),
        ),
    ))]);
    let picture = render_with(&page, &table, (20, 20), Some([1.; 4]), &|_| None).unwrap();
    for (x, y) in [(2, 2), (12, 2), (2, 12), (12, 12)] {
        assert_eq!(pixel(&picture, x, y), [0, 255, 0, 255], "tile at {x},{y}");
    }
    for (x, y) in [(7, 7), (17, 7), (7, 17), (17, 17), (7, 2)] {
        assert_eq!(
            pixel(&picture, x, y),
            [255, 255, 255, 255],
            "gap at {x},{y}"
        );
    }
}

#[test]
fn a_box_with_a_border_is_drawn_where_the_list_says() {
    let mut border = Border::NONE;
    border.widths = [2.; 4];
    border.colors = [[0., 0., 1., 1.]; 4];
    border.styles = [BorderLine::Solid; 4];
    let page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            1,
            Rect::new(10., 10., 30., 20.),
            [0.; 4],
            None,
            vec![ListFill::Color([1., 0., 0., 1.])],
            Vec::new(),
            border,
            Vec::new(),
        ),
    ))]);
    let picture = render(&page, (60, 40), Some([1.; 4]), &|_| None).unwrap();
    assert_eq!(pixel(&picture, 5, 5), [255, 255, 255, 255]);
    assert_eq!(pixel(&picture, 11, 20), [0, 0, 255, 255]);
    assert_eq!(pixel(&picture, 25, 20), [255, 0, 0, 255]);
    assert_eq!(pixel(&picture, 45, 20), [255, 255, 255, 255]);
}

#[test]
fn a_clip_keeps_a_scrolled_box_inside_its_container() {
    let port = Rect::new(0., 0., 20., 20.);
    let mut page = list(vec![
        PaintItem::PushClip {
            bounds: port,
            radii: [0.; 4],
        },
        PaintItem::PushScroll { node: 9 },
        PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
            2,
            Rect::new(0., 30., 40., 40.),
            [0.; 4],
            [0., 0., 0., 1.],
        ))),
        PaintItem::PopScroll,
        PaintItem::PopClip,
        PaintItem::Scroller {
            node: 9,
            viewport: port,
            content: [40., 100.],
            back: [false; 2],
            scrollbar: false,
            scrollbar_style: None,
        },
    ]);
    page.scrolls.insert(9, [0., 20.]);
    // Scrolled 20: the box is at 10..50, clipped to the first 20 rows.
    let picture = render(&page, (40, 40), None, &|_| None).unwrap();
    assert_eq!(pixel(&picture, 5, 15), [0, 0, 0, 255]);
    assert_eq!(pixel(&picture, 5, 25)[3], 0);
    assert_eq!(pixel(&picture, 30, 15)[3], 0);
    // The shell has scrolled on to 30: the box starts at 0.
    let picture = render(&page, (40, 40), None, &|node| {
        (node == 9).then_some([0., 30.])
    })
    .unwrap();
    assert_eq!(pixel(&picture, 5, 1), [0, 0, 0, 255]);
}

#[test]
#[cfg(feature = "svg")]
fn an_svg_is_drawn_at_the_size_it_is_shown_at() {
    let key = ImageKey(8);
    let source = br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="1" height="1" fill="red"/><rect x="1" width="1" height="1" fill="blue"/></svg>"#;
    let mut page = list(vec![PaintItem::Image {
        node: 1,
        bounds: Rect::new(0., 0., 40., 20.),
        clip: Rect::new(0., 0., 40., 20.),
        image: key,
        fit: verve_layout::ObjectFit::Fill,
        frame: 0,
    }]);
    std::sync::Arc::make_mut(&mut page.vectors).push(verve_layout::VectorSpec {
        key,
        source: std::sync::Arc::from(&source[..]),
    });
    let picture = render_with(
        &page,
        &ImageTable::default(),
        (40, 20),
        Some([1.; 4]),
        &|_| None,
    )
    .unwrap();
    // Two halves, with the edge between them where it falls at 40 pixels, not blurred from 2.
    assert_eq!(pixel(&picture, 5, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&picture, 19, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&picture, 21, 5), [0, 0, 255, 255]);
}

#[test]
fn a_video_frame_is_drawn_from_video_table_without_changing_the_list() {
    let page = list(vec![PaintItem::Video {
        node: 42,
        bounds: Rect::new(0., 0., 20., 10.),
        clip: Rect::new(0., 0., 20., 10.),
        fit: verve_layout::ObjectFit::Fill,
    }]);
    let table_of = |seq: u64, bgra: [u8; 4]| {
        let frame = Arc::new(verve_page::VideoFrame {
            seq,
            width: 2,
            height: 2,
            pixels: Arc::new(bgra.repeat(4)),
        });
        VideoFrameTable::new([(42, frame)].into())
    };
    let first = render_with_videos(
        &page,
        &ImageTable::default(),
        &table_of(1, [255, 0, 0, 255]),
        (20, 10),
        Some([1.; 4]),
        &|_| None,
    )
    .expect("first frame");
    assert_eq!(pixel(&first, 10, 5), [0, 0, 255, 255]);
    let second = render_with_videos(
        &page,
        &ImageTable::default(),
        &table_of(2, [0, 255, 0, 255]),
        (20, 10),
        Some([1.; 4]),
        &|_| None,
    )
    .expect("second frame");
    assert_eq!(pixel(&second, 10, 5), [0, 255, 0, 255]);
}

fn simple_box(bounds: Rect, color: [f32; 4]) -> PaintItem {
    PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
        1, bounds, [0.; 4], color,
    )))
}

#[test]
fn rounded_layer_mask_matches_the_full_color_shader() {
    for (w, h) in [(1, 1), (17, 13), (257, 192)] {
        let mut inner = Pixmap::new(w, h).unwrap();
        for (i, px) in inner
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            let a = (i * 113) as u8;
            px.copy_from_slice(&[a / 3, a, a / 2, a]);
        }
        for (x, y, radii) in [
            (0., 0., [0.; 4]),
            (0., 0., [8., 4., 1., 3.]),
            (0.25, 0.5, [12., 29., 3., 71.]),
            (0.49998, 0.125, [240.; 4]),
        ] {
            let rect = Rect::new(x, y, w as f32 - x, h as f32 - y);
            let path = rounded(rect, radii).unwrap();
            let paint = Paint {
                shader: Pattern::new(
                    inner.as_ref(),
                    SpreadMode::Pad,
                    FilterQuality::Nearest,
                    1.,
                    Transform::identity(),
                ),
                anti_alias: true,
                ..Paint::default()
            };
            let mut reference = Pixmap::new(w, h).unwrap();
            reference.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            let mut actual = inner.clone();
            clip_layer(&mut actual, &path).unwrap();
            assert_eq!(
                actual
                    .data()
                    .iter()
                    .zip(reference.data())
                    .position(|(a, b)| a != b),
                None,
                "bounds={rect:?}, radii={radii:?}"
            );
        }
    }
}

#[test]
fn integer_source_over_matches_skia_for_all_alpha_pairs_and_partial_edges() {
    let list = list(vec![]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut inner = Pixmap::new(257, 256).unwrap();
    let mut background = inner.clone();
    for (i, (src, dst)) in inner
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(background.data_mut().as_chunks_mut::<4>().0)
        .enumerate()
    {
        let sa = (i % 257) as u8;
        let da = (i / 257) as u8;
        src.copy_from_slice(&[sa, sa / 2, 0, sa]);
        dst.copy_from_slice(&[0, da / 3, da, da]);
    }
    for (x, y) in [(0, 0), (-23, 2), (70, -15), (256, 255), (-257, 0), (0, 256)] {
        let mut reference = background.clone();
        reference.draw_pixmap(
            x,
            y,
            inner.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        let mut actual = Painter::over(background.clone(), &list, &images, &videos);
        actual.composite_layer(x, y, &inner);
        assert_eq!(
            actual
                .picture
                .data()
                .iter()
                .zip(reference.data())
                .position(|(a, b)| a != b),
            None,
            "origin={x},{y}"
        );
    }
}

#[cfg(feature = "renderer-process")]
#[test]
fn opacity_patch_keeps_group_coordinates_until_composition() {
    let list = list(vec![]);
    let images = ImageTable::default();
    let videos = VideoFrameTable::default();
    let mut canvas = Painter::over(Pixmap::new(256, 124).unwrap(), &list, &images, &videos);
    let mut patch = Painter::over(Pixmap::new(48, 36).unwrap(), &list, &images, &videos);
    patch.patch_origin = (155, 54);
    let bounds = Rect::new(147.49998, 51.25, 44.5, 28.75);
    let group = [
        Command {
            clip: None,
            shape: Shape::RoundedClipBegin {
                bounds,
                radii: [6.; 4],
            },
        },
        Command {
            clip: None,
            shape: Shape::TransformBegin([1., 0.04, -0.04, 1., 0., 0.]),
        },
        Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [4.; 4],
                paint: Fill::Solid([0.6, 0.2, 0.7, 0.8]),
            },
        },
        Command {
            clip: None,
            shape: Shape::TransformEnd,
        },
        Command {
            clip: None,
            shape: Shape::RoundedClipEnd,
        },
    ];
    canvas.draw_opacity_group(0.75, &group);
    patch.draw_opacity_group(0.75, &group);
    assert!(patch.picture.data().iter().any(|&x| x != 0));
    for (y, row) in patch
        .picture
        .data()
        .as_chunks::<{ 48 * 4 }>()
        .0
        .iter()
        .enumerate()
    {
        let start = ((54 + y) * 256 + 155) * 4;
        assert_eq!(row, &canvas.picture.data()[start..start + row.len()]);
    }
}

#[test]
fn opacity_group_composites_overlapping_children_without_bleed() {
    // Two opaque red/blue squares overlapping under opacity 0.5 over transparent backdrop.
    // True group opacity composites the blue over red first (opaque blue), then scales once to ~128.
    let page = list(vec![
        PaintItem::PushOpacity {
            node: 1,
            opacity: 0.5,
        },
        simple_box(Rect::new(0., 0., 30., 30.), [1., 0., 0., 1.]),
        simple_box(Rect::new(10., 10., 30., 30.), [0., 0., 1., 1.]),
        PaintItem::PopOpacity,
    ]);
    let picture = render(&page, (40, 40), None, &|_| None).expect("opacity group render");
    let overlap = pixel(&picture, 20, 20);
    // No red should bleed through the opaque blue child; premultiplied alpha ~128 (not ~191).
    assert_eq!(overlap[0], 0);
    assert!((overlap[3] as i32 - 128).abs() <= 2, "overlap={overlap:?}");
}

#[test]
fn styled_border_renders_css_triangle_dotted_and_groove() {
    // 1. Classic CSS downward triangle: 0x0 content box, top red 20px, left/right transparent 20px.
    let mut tri = Border::NONE;
    tri.widths = [20., 20., 0., 20.];
    tri.colors = [[1., 0., 0., 1.], [0.; 4], [0.; 4], [0.; 4]];
    tri.styles = [
        BorderLine::Solid,
        BorderLine::Solid,
        BorderLine::None,
        BorderLine::Solid,
    ];
    let tri_page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            1,
            Rect::new(0., 0., 40., 20.),
            [0.; 4],
            None,
            Vec::new(),
            Vec::new(),
            tri,
            Vec::new(),
        ),
    ))]);
    let tri_pic = render(&tri_page, (40, 20), None, &|_| None).expect("triangle");
    assert_eq!(pixel(&tri_pic, 20, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&tri_pic, 2, 15)[3], 0);
    assert_eq!(pixel(&tri_pic, 37, 15)[3], 0);

    // 2. Dotted border leaves gaps along the top edge.
    let mut dotted = Border::NONE;
    dotted.widths = [4.; 4];
    dotted.colors = [[0., 0., 0., 1.]; 4];
    dotted.styles = [BorderLine::Dotted; 4];
    let dot_page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            2,
            Rect::new(0., 0., 60., 20.),
            [0.; 4],
            None,
            Vec::new(),
            Vec::new(),
            dotted,
            Vec::new(),
        ),
    ))]);
    let dot_pic = render(&dot_page, (60, 20), None, &|_| None).expect("dotted");
    let lit = (4..56).filter(|&x| pixel(&dot_pic, x, 2)[3] > 128).count();
    let gaps = (4..56).filter(|&x| pixel(&dot_pic, x, 2)[3] < 32).count();
    assert!(
        lit > 5 && gaps > 5,
        "expected dots and gaps: lit={lit} gaps={gaps}"
    );

    // 3. Groove border renders distinct dark outer and light inner rings on the top edge.
    let mut groove = Border::NONE;
    groove.widths = [8.; 4];
    groove.colors = [[0.5, 0.5, 0.5, 1.]; 4];
    groove.styles = [BorderLine::Groove; 4];
    let gr_page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            3,
            Rect::new(0., 0., 40., 40.),
            [0.; 4],
            None,
            Vec::new(),
            Vec::new(),
            groove,
            Vec::new(),
        ),
    ))]);
    let gr_pic = render(&gr_page, (40, 40), None, &|_| None).expect("groove");
    assert!(pixel(&gr_pic, 20, 1)[0] < pixel(&gr_pic, 20, 6)[0]);
}

#[test]
fn border_image_renders_true_nine_slice_corners_and_optional_center() {
    // 3x3 BGRA image: TL=red, TR=green, BL=blue, BR=yellow, center=magenta, edges=gray.
    #[rustfmt::skip]
    let bgra: [u8; 36] = [
        0, 0, 255, 255,   128, 128, 128, 255,   0, 255, 0, 255,
        128, 128, 128, 255, 255, 0, 255, 255,   128, 128, 128, 255,
        255, 0, 0, 255,   128, 128, 128, 255,   0, 255, 255, 255,
    ];
    let key = ImageKey(99);
    let table = table_of(key, 3, &bgra);
    let make = |fill_center| {
        list(vec![PaintItem::BorderImage(Box::new(
            verve_layout::BorderImageItem {
                node: 1,
                bounds: Rect::new(0., 0., 30., 30.),
                widths: [10.; 4],
                fill: ListFill::Picture {
                    image: key,
                    area: Rect::new(0., 0., 30., 30.),
                    tile: Rect::new(0., 0., 30., 30.),
                    step: [30., 30.],
                    count: [1, 1],
                    frame: 0,
                    fixed: false,
                },
                slice: [1. / 3.; 4],
                fill_center,
                repeat: [verve_layout::BorderImageRepeat::Stretch; 2],
            },
        ))])
    };
    let hollow = render_with(&make(false), &table, (30, 30), None, &|_| None).expect("hollow");
    assert_eq!(pixel(&hollow, 3, 3), [255, 0, 0, 255]);
    assert_eq!(pixel(&hollow, 26, 3), [0, 255, 0, 255]);
    assert_eq!(pixel(&hollow, 3, 26), [0, 0, 255, 255]);
    assert_eq!(pixel(&hollow, 26, 26), [255, 255, 0, 255]);
    assert_eq!(pixel(&hollow, 15, 15)[3], 0);

    let filled = render_with(&make(true), &table, (30, 30), None, &|_| None).expect("filled");
    assert_eq!(pixel(&filled, 15, 15), [255, 0, 255, 255]);
}

#[test]
fn translucent_box_outer_shadow_punches_out_interior() {
    let shadow = verve_layout::Shadow {
        offset: [0., 0.],
        blur: 0.,
        spread: 6.,
        color: [0., 0., 0., 1.],
        inset: false,
    };
    let page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            1,
            Rect::new(15., 15., 20., 20.),
            [0.; 4],
            None,
            Vec::new(),
            Vec::new(),
            Border::NONE,
            vec![shadow],
        ),
    ))]);
    let pic = render(&page, (50, 50), Some([1.; 4]), &|_| None).expect("cutout shadow");
    // Outside ring (spread=6): black shadow.
    assert_eq!(pixel(&pic, 11, 25), [0, 0, 0, 255]);
    // Interior of transparent box: punched out, white page backdrop shows cleanly.
    assert_eq!(pixel(&pic, 25, 25), [255, 255, 255, 255]);
}

#[test]
fn background_blend_mode_blends_inside_box_without_bleeding_behind() {
    // Underlying red backdrop; box has no background-color and a green top layer with multiply.
    // CSS Compositing 1: background-blend-mode must isolate inside the box and NOT multiply with
    // the underlying red page backdrop (so interior stays green, not black).
    let isolated = list(vec![
        simple_box(Rect::new(0., 0., 40., 40.), [1., 0., 0., 1.]),
        PaintItem::Box(Box::new(verve_layout::BoxItem::from_parts(
            2,
            Rect::new(10., 10., 20., 20.),
            [0.; 4],
            None,
            vec![ListFill::Color([0., 1., 0., 1.])],
            vec![verve_layout::BlendMode::Multiply],
            Border::NONE,
            Vec::new(),
        ))),
    ]);
    let pic = render(&isolated, (40, 40), None, &|_| None).expect("isolated bg blend");
    assert_eq!(pixel(&pic, 20, 20), [0, 255, 0, 255]);

    // Inside the same box, white-red (1,0.5,0.5) * green-ish (0.5,1,0.5) mixes to (0.5,0.5,0.25).
    let mixed = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            3,
            Rect::new(0., 0., 20., 20.),
            [0.; 4],
            None,
            vec![
                ListFill::Color([1., 0.5, 0.5, 1.]),
                ListFill::Color([0.5, 1., 0.5, 1.]),
            ],
            vec![
                verve_layout::BlendMode::Normal,
                verve_layout::BlendMode::Multiply,
            ],
            Border::NONE,
            Vec::new(),
        ),
    ))]);
    let pic2 = render(&mixed, (20, 20), None, &|_| None).expect("multi-layer bg blend");
    let p = pixel(&pic2, 10, 10);
    assert!(
        (p[0] as i32 - 128).abs() <= 2
            && (p[1] as i32 - 128).abs() <= 2
            && (p[2] as i32 - 64).abs() <= 2,
        "p={p:?}"
    );
}

#[test]
fn background_attachment_fixed_stays_anchored_to_viewport_while_scrolling() {
    // 1x2 BGRA image: top half red, bottom half blue, anchored at viewport (0, 0, 40, 40).
    let key = ImageKey(77);
    let table = table_of(key, 1, &[0, 0, 255, 255, 255, 0, 0, 255]);
    let page = list(vec![
        PaintItem::PushScroll { node: 9 },
        PaintItem::Box(Box::new(verve_layout::BoxItem::from_parts(
            1,
            Rect::new(0., 0., 40., 60.),
            [0.; 4],
            None,
            vec![ListFill::Picture {
                image: key,
                area: Rect::new(0., 0., 40., 60.),
                tile: Rect::new(0., 0., 40., 40.),
                step: [40., 40.],
                count: [1, 1],
                frame: 0,
                fixed: true,
            }],
            Vec::new(),
            Border::NONE,
            Vec::new(),
        ))),
        PaintItem::PopScroll,
    ]);
    let at_zero = render_with(&page, &table, (40, 40), None, &|_| None).expect("scroll 0");
    let scrolled = render_with(&page, &table, (40, 40), None, &|n| {
        (n == 9).then_some([0., 20.])
    })
    .expect("scroll 20");
    // At viewport y=5 (top half) and y=35 (bottom half), pixels stay pinned despite scroll=20.
    assert_eq!(pixel(&at_zero, 20, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&scrolled, 20, 5), [255, 0, 0, 255]);
    assert_eq!(pixel(&at_zero, 20, 35), [0, 0, 255, 255]);
    assert_eq!(pixel(&scrolled, 20, 35), [0, 0, 255, 255]);
}

#[test]
fn clamp_svg_raster_size_bounds_oversized_targets() {
    assert_eq!(clamp_svg_raster_size(800., 600.), (800, 600));
    let (w, h) = clamp_svg_raster_size(17636., 10912.);
    assert!(w <= VECTOR_CACHE_MAX_SIDE && h <= VECTOR_CACHE_MAX_SIDE);
    assert!(u64::from(w) * u64::from(h) <= VECTOR_CACHE_MAX_PIXELS);
    let orig_ratio = 17636.0 / 10912.0;
    let clamped_ratio = f64::from(w) / f64::from(h);
    assert!((orig_ratio - clamped_ratio).abs() < 0.01);
}

#[test]
fn zero_dimensions_clamp_to_1px_and_transparent_pixmap_is_clear() {
    let empty = list(Vec::new());
    let clamped_w = render(&empty, (0, 20), Some([1.; 4]), &|_| None).expect("clamped width");
    assert_eq!((clamped_w.width(), clamped_w.height()), (1, 20));
    let clamped_h = render(&empty, (20, 0), Some([1.; 4]), &|_| None).expect("clamped height");
    assert_eq!((clamped_h.width(), clamped_h.height()), (20, 1));

    let clear = render(&empty, (8, 8), None, &|_| None).expect("transparent pixmap");
    assert_eq!(pixel(&clear, 4, 4), [0, 0, 0, 0]);
}

#[cfg(feature = "png")]
#[test]
fn transparent_png_encodes_cleanly() {
    let empty = list(Vec::new());
    let encoded = png(
        &empty,
        &ImageTable::default(),
        (4, 4),
        Some([0., 1., 0., 1.]),
    )
    .expect("png encoding succeeds");
    assert!(encoded.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn rounded_box_and_border_rasterize_distinct_interior_border_and_outer_pixels() {
    let page = list(vec![PaintItem::Box(Box::new(
        verve_layout::BoxItem::from_parts(
            1,
            Rect::new(4., 4., 32., 32.),
            [8.; 4],
            None,
            vec![ListFill::Color([0., 0., 1., 1.])],
            Vec::new(),
            Border {
                widths: [4.; 4],
                colors: [[1., 0., 0., 1.]; 4],
                styles: [BorderLine::Solid; 4],
            },
            Vec::new(),
        ),
    ))]);
    let pic = render(&page, (40, 40), Some([1.; 4]), &|_| None).expect("pixmap");
    // Outside box -> white background.
    assert_eq!(pixel(&pic, 1, 1), [255, 255, 255, 255]);
    // Outer corner clipped by border-radius -> white background.
    assert_eq!(pixel(&pic, 4, 4), [255, 255, 255, 255]);
    // Top border midpoint -> red border.
    assert_eq!(pixel(&pic, 20, 5), [255, 0, 0, 255]);
    // Interior center -> blue fill.
    assert_eq!(pixel(&pic, 20, 20), [0, 0, 255, 255]);
}

#[test]
fn push_clip_and_opacity_layer_bound_and_blend_painted_content() {
    let page = list(vec![
        PaintItem::PushClip {
            bounds: Rect::new(0., 0., 15., 20.),
            radii: [0.; 4],
        },
        PaintItem::PushOpacity {
            node: 1,
            opacity: 0.5,
        },
        PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
            1,
            Rect::new(0., 0., 30., 20.),
            [0.; 4],
            [1., 0., 0., 1.],
        ))),
        PaintItem::PopOpacity,
        PaintItem::PopClip,
    ]);
    let pic = render(&page, (30, 20), Some([1.; 4]), &|_| None).expect("pixmap");
    // Inside clip (x=5): 50% red over white => ~(255, 128, 128, 255).
    let inside = pixel(&pic, 5, 10);
    assert_eq!(inside[0], 255);
    assert!((inside[1] as i32 - 128).abs() <= 2, "inside={inside:?}");
    assert!((inside[2] as i32 - 128).abs() <= 2, "inside={inside:?}");
    // Outside clip (x=22): untouched white.
    assert_eq!(pixel(&pic, 22, 10), [255, 255, 255, 255]);
}

#[test]
fn render_with_videos_paints_video_frame_bgra_into_rgba_pixmap() {
    // 1x1 BGRA pixel: B=0, G=255, R=0, A=255 => bright green.
    let videos = verve_page::VideoFrameTable::new(std::collections::HashMap::from([(
        9,
        std::sync::Arc::new(verve_page::VideoFrame {
            width: 1,
            height: 1,
            pixels: std::sync::Arc::new(vec![0u8, 255, 0, 255]),
            seq: 1,
        }),
    )]));
    let page = list(vec![PaintItem::Video {
        node: 9,
        bounds: Rect::new(5., 5., 10., 10.),
        clip: Rect::new(5., 5., 10., 10.),
        fit: verve_layout::ObjectFit::Fill,
    }]);
    let pic = render_with_videos(
        &page,
        &ImageTable::default(),
        &videos,
        (20, 20),
        Some([0., 0., 0., 1.]),
        &|_| None,
    )
    .expect("video pixmap");
    assert_eq!(pixel(&pic, 2, 2), [0, 0, 0, 255]);
    assert_eq!(pixel(&pic, 10, 10), [0, 255, 0, 255]);
}

fn layout_and_render_html(
    html: &str,
    viewport: (u32, u32),
    script: Option<&str>,
    background: Option<Rgba>,
) -> (Arc<DisplayList>, Pixmap) {
    layout_and_render_html_with(html, viewport, script, background, |_, _| {})
}

fn layout_and_render_html_with(
    html: &str,
    viewport: (u32, u32),
    script: Option<&str>,
    background: Option<Rgba>,
    configure: impl FnOnce(&verve_dom::Snapshot, &mut verve_layout::LayoutEngine) + Send + 'static,
) -> (Arc<DisplayList>, Pixmap) {
    let html = html.to_owned();
    let script = script.map(str::to_owned);
    const STACK: usize = 32 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            let mut runtime = verve::Runtime::new();
            let document = verve_dom::install(
                &mut runtime,
                verve_dom::Options {
                    viewport: (viewport.0 as f32, viewport.1 as f32),
                    ..verve_dom::Options::default()
                },
            )
            .expect("install");
            let encoded = format!("{html:?}");
            runtime
                .eval(&format!("document.body.innerHTML = {encoded};"))
                .expect("innerHTML");
            if let Some(js) = script {
                runtime.eval(&js).expect("script");
            }
            let frame = document.update();
            let mut engine =
                verve_layout::LayoutEngine::new(Arc::new(verve_layout::HeadlessMeasurer));
            engine.update(&frame.snapshot, &frame.changes);
            configure(&frame.snapshot, &mut engine);
            let list = engine.display_list();
            let pic = render(&list, viewport, background, &|_| None).expect("pixmap");
            (list, pic)
        })
        .expect("spawn")
        .join()
        .expect("join")
}
