use super::*;
use std::cell::Cell;
use verve_layout::{DisplayList, FontKey, GlyphOrientation, ImageTable, PlacedGlyph};
use verve_page::VideoFrameTable;
use verve_webview::screenshot::{GlyphMask, GlyphRaster};

#[derive(Default)]
struct Counter(Cell<usize>);

impl GlyphRaster for Counter {
    fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
        self.0.set(self.0.get() + 1);
        Some(Arc::new(GlyphMask {
            left: 0,
            top: -1,
            width: 1,
            height: 1,
            coverage: vec![128],
        }))
    }
}

fn command(shape: Shape) -> Command {
    Command { clip: None, shape }
}

#[test]
fn gpu_reuses_translated_text_but_repaints_changed_ink() {
    let glyphs = Counter::default();
    let raster = LayerRaster {
        list: &DisplayList::default(),
        images: &ImageTable::default(),
        videos: &VideoFrameTable::default(),
        glyphs: &glyphs,
        scale: 2.,
    };
    let build = |y, color, previous: Option<&Scene>| {
        let text = command(Shape::Glyphs {
            origin: [20., y],
            bounds: Rect::new(20., y - 8., 16., 12.),
            size: 8.,
            color,
            glyphs: vec![PlacedGlyph {
                font: FontKey(1),
                id: 1,
                x: 0.,
                byte: 0,
                is_emoji: false,
            }]
            .into(),
            orientation: GlyphOrientation::Horizontal,
        });
        Scene::build(
            &[text],
            &raster,
            Rect::new(0., 0., 200., 200.),
            [1.; 4],
            true,
            previous,
        )
        .unwrap()
    };
    let first = build(60., [1., 0., 0., 1.], None);
    assert_eq!(glyphs.0.get(), 1);
    let scrolled = build(40., [1., 0., 0., 1.], Some(&first));
    assert_eq!(glyphs.0.get(), 1);
    let changed = build(40., [0., 0., 1., 1.], Some(&scrolled));
    assert_eq!(glyphs.0.get(), 2);
    let pixels = changed.baked.values().next().unwrap().to_rgba().unwrap().2;
    assert!(
        pixels
            .chunks_exact(4)
            .any(|pixel| pixel == [0, 0, 255, 128])
    );
}

#[test]
fn rotated_content_only_rasterizes_its_device_bounds() {
    let raster = LayerRaster {
        list: &DisplayList::default(),
        images: &ImageTable::default(),
        videos: &VideoFrameTable::default(),
        glyphs: &Counter::default(),
        scale: 2.,
    };
    let commands = [
        command(Shape::TransformBegin([0., 1., -1., 0., 300., 100.])),
        command(Shape::Fill {
            bounds: Rect::new(10., 20., 30., 12.),
            radii: [0.; 4],
            paint: Paint::Solid([1., 0., 0., 1.]),
        }),
        command(Shape::TransformEnd),
    ];
    let scene = Scene::build(
        &commands,
        &raster,
        Rect::new(0., 0., 1600., 1200.),
        [1.; 4],
        true,
        None,
    )
    .unwrap();
    let (w, h, rgba) = scene.baked.values().next().unwrap().to_rgba().unwrap();
    assert!(w < 40 && h < 80, "unexpected layer size {w}x{h}");
    assert_eq!(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .filter(|&&p| p == [255, 0, 0, 255])
            .count(),
        60 * 24
    );
}

#[test]
fn video_slot_precedes_overlay_and_backdrop_requires_software_pixels() {
    let raster = LayerRaster {
        list: &DisplayList::default(),
        images: &ImageTable::default(),
        videos: &VideoFrameTable::default(),
        glyphs: &Counter::default(),
        scale: 1.,
    };
    let bounds = Rect::new(0., 0., 100., 100.);
    let fill = command(Shape::Fill {
        bounds,
        radii: [0.; 4],
        paint: Paint::Solid([1.; 4]),
    });
    let video = command(Shape::Video {
        node: 3,
        bounds,
        visible: bounds,
        radii: [0.; 4],
        alpha: 1.,
    });
    let mut items = vec![fill.clone(), video, fill];
    let build = |commands: &[Command]| Scene::build(commands, &raster, bounds, [1.; 4], true, None);
    let scene = build(&items).unwrap();
    assert!(matches!(
        scene.layers.as_slice(),
        [Layer::Draw(_), Layer::Video(3, _), Layer::Draw(_)]
    ));
    assert!(scene.baked.is_empty());
    items.push(command(Shape::BackdropFilter {
        bounds,
        radii: [0.; 4],
        filters: vec![],
    }));
    assert!(build(&items).is_none());
}
