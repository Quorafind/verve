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

#[cfg(feature = "renderer-process")]
#[test]
fn projected_updates_validate_all_tiles_before_changing_any_handle() {
    let keys = [
        verve_layout::canvas_key(1, 0),
        verve_layout::canvas_key(2, 0),
    ];
    let original: Arc<[u8]> = Arc::from([10, 20, 30, 255]);
    let images = ImageTable::from_rgba_tiles(keys.map(|k| (k, 1, 1, original.clone())));
    let raster = LayerRaster {
        list: &DisplayList::default(),
        images: &images,
        videos: &VideoFrameTable::default(),
        glyphs: &Counter::default(),
        scale: 1.,
    };
    let commands = keys.map(|image| {
        let bounds = Rect::new(0., 0., 1., 1.);
        command(Shape::Picture {
            bounds,
            visible: bounds,
            radii: [0.; 4],
            image,
            frame: 0,
            alpha: 1.,
        })
    });
    let mut scene = Scene::build(
        &commands,
        &raster,
        Rect::new(0., 0., 2., 1.),
        None,
        false,
        None,
    )
    .unwrap();
    let revision = scene.revision;
    // 按实际遍历顺序构造第二块错误的报文，确保第一块已进入候选更新。
    let order: Vec<_> = scene.images.keys().map(|&(key, _)| key).collect();
    let next: Arc<[u8]> = Arc::from([1, 2, 3, 255]);
    for bad in [
        (order[1], 2, 1, Arc::from([0; 8])),
        (order[1], 1, 1, Arc::from([0; 3])),
        (verve_layout::canvas_key(3, 0), 1, 1, next.clone()),
    ] {
        let invalid = ImageTable::from_rgba_tiles([(order[0], 1, 1, next.clone()), bad]);
        assert!(!scene.refresh_tiles(&invalid));
        assert_eq!(scene.revision, revision);
        for (old, handle) in scene.images.values() {
            assert!(old.ptr_eq(&Arc::downgrade(&original)));
            assert_eq!(handle.to_rgba().unwrap().2.as_slice(), original.as_ref());
        }
    }
}

#[cfg(feature = "renderer-process")]
#[test]
fn projected_scene_reuses_layers_only_for_matching_geometry_and_environment() {
    use super::super::{Frame, PagePixels};
    use verve_layout::{ObjectFit, PaintItem, canvas_key};

    let key = canvas_key(0, 0);
    let list = |revision, x| {
        let bounds = Rect::new(x, 0., 1., 1.);
        DisplayList {
            revision,
            items: vec![PaintItem::Image {
                node: 0,
                bounds,
                clip: bounds,
                image: key,
                fit: ObjectFit::Fill,
                frame: 0,
            }]
            .into(),
            ..Default::default()
        }
    };
    let first = list(u64::MAX, 0.);
    let moved = list(u64::MAX - 1, 1.);
    let initial = ImageTable::from_rgba_tiles([(key, 1, 1, Arc::from([9, 7, 5, 255]))]);
    let rgba: Arc<[u8]> = Arc::from([6, 1, 2, 255]);
    let changed = ImageTable::from_rgba_tiles([(key, 1, 1, rgba.clone())]);
    let mut page = PagePixels::default();
    let mut paint = |list: &DisplayList, images: &ImageTable, scale, dark, gpu| {
        assert!(page.paint(Frame {
            list,
            images,
            videos: &VideoFrameTable::default(),
            direct: None,
            sink: None,
            glyphs: &Counter::default(),
            viewport: (2., 1., scale),
            background: if dark { [0.1, 0.1, 0.1, 1.] } else { [1.; 4] },
            gpu,
        }));
        let scene = page.scene.as_ref().unwrap();
        assert!(!scene.layers.is_empty());
        (
            scene.layers.as_ptr(),
            scene.revision,
            scene.images[&(key, 0)].1.clone(),
        )
    };
    let (layers, revision, handle) = paint(&first, &initial, 1., false, false);
    assert_eq!(paint(&first, &initial, 1., false, false).1, revision);
    let (id, generation) = handle.cache_signature().unwrap();
    let (same, updated, _) = paint(&first, &changed, 1., false, false);
    assert_eq!(same, layers);
    assert_eq!(updated, revision);
    let signature = handle.cache_signature().unwrap();
    assert_eq!(signature.0, id);
    assert_ne!(signature.1, generation);
    assert_eq!(handle.to_rgba().unwrap().2.as_slice(), rgba.as_ref());
    assert_eq!(paint(&first, &changed, 1., false, false).1, updated);
    assert_eq!(handle.cache_signature(), Some(signature));
    let hits_changed = DisplayList {
        revision: u64::MAX - 2,
        items: verve_layout::PaintItems::from_segments(vec![
            first.items.segments()[0].clone(),
            Arc::default(),
        ]),
        ..Default::default()
    };
    assert_eq!(paint(&hits_changed, &changed, 1., false, false).1, updated);
    let geometry = paint(&moved, &changed, 1., false, false).1;
    assert_ne!(geometry, updated);
    let scaled = paint(&moved, &changed, 2., false, false).1;
    assert_ne!(scaled, geometry);
    let themed = paint(&moved, &changed, 2., true, false).1;
    assert_ne!(themed, scaled);
    assert_ne!(paint(&moved, &changed, 2., true, true).1, themed);
    let (_, _, handle) = paint(&moved, &changed, 2., true, false);
    page.retire_cpu_images();
    assert_eq!(handle.size(), (0, 0));
}

#[cfg(feature = "renderer-process")]
fn tile_picture(image: verve_layout::ImageKey, x: f32) -> Command {
    let bounds = Rect::new(x, 0., 8., 8.);
    command(Shape::Picture {
        bounds,
        visible: bounds,
        radii: [0.; 4],
        image,
        frame: 0,
        alpha: 1.,
    })
}

#[cfg(feature = "renderer-process")]
#[test]
fn memoized_tile_layers_show_partial_updates_on_the_next_frame() {
    use rune::render::cpu_boot::{CpuPainter, Scene as CpuScene, Target};
    use rune::{Env, Runtime};

    let keys = [
        verve_layout::canvas_key(0, 0),
        verve_layout::canvas_key(1, 0),
    ];
    let left: Arc<[u8]> = [255, 0, 0, 255].repeat(64).into();
    let tiles = |right: [u8; 4]| {
        ImageTable::from_rgba_tiles([
            (keys[0], 8, 8, left.clone()),
            (keys[1], 8, 8, right.repeat(64).into()),
        ])
    };
    let commands = [tile_picture(keys[0], 0.), tile_picture(keys[1], 8.)];
    for scale in [1u32, 2] {
        let raster = LayerRaster {
            list: &DisplayList::default(),
            images: &tiles([0, 255, 0, 255]),
            videos: &VideoFrameTable::default(),
            glyphs: &Counter::default(),
            scale: scale as f32,
        };
        let scene = Scene::build(
            &commands,
            &raster,
            Rect::new(0., 0., 16., 8.),
            None,
            false,
            None,
        )
        .unwrap();
        let revision = scene.revision;
        let stable = scene.images[&(keys[0], 0)].1.clone();
        let signature = stable.cache_signature();
        let mut rt = Runtime::new(
            scene,
            |scene, _| el().size(16., 8.).child(scene.view(1, None)),
            (16., 8.),
            Env::new(false, scale as f32),
        );
        let mut painter = CpuPainter::new(1);
        let (w, h) = (16 * scale, 8 * scale);
        let mut pixels = vec![0; (w * h * 4) as usize];
        // 同一窗口连续提交三帧。检查最终画布的 BGRA，避免只核对句柄里的新字节。
        for (i, right) in [[0, 255, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]]
            .into_iter()
            .enumerate()
        {
            if i != 0 {
                rt.update(|scene, _| {
                    assert!(scene.refresh_tiles(&tiles(right)));
                    assert_eq!(scene.revision, revision);
                });
            }
            rt.frame(1. / 60.);
            let frame = CpuScene::new(
                &rt.instances,
                &rt.text.atlas,
                &rt.images,
                (w, h),
                rt.clear_color(),
            );
            painter
                .paint(&frame, &mut Target::new(&mut pixels, w, h))
                .unwrap();
            let at = |x: u32| {
                let offset = ((4 * scale * w + x * scale) * 4) as usize;
                &pixels[offset..offset + 4]
            };
            assert_eq!(at(4), [0, 0, 255, 255]);
            assert_eq!(at(12), [right[2], right[1], right[0], right[3]]);
            assert_eq!(stable.cache_signature(), signature);
        }
    }
}

#[test]
#[cfg(feature = "renderer-process")]
fn projected_scene_shares_rgba_bytes_and_reuses_the_previous_handle() {
    let key = verve_layout::canvas_key(1, 0);
    let bytes: Arc<[u8]> = Arc::from([171, 81, 9, 255, 42, 70, 121, 255]);
    let images = ImageTable::from_rgba_tiles([(key, 2, 1, bytes.clone())]);
    let raster = LayerRaster {
        list: &DisplayList::default(),
        images: &images,
        videos: &VideoFrameTable::default(),
        glyphs: &Counter::default(),
        scale: 1.,
    };
    let bounds = Rect::new(0., 0., 2., 1.);
    let commands = [command(Shape::Picture {
        bounds,
        visible: bounds,
        radii: [0.; 4],
        image: key,
        frame: 0,
        alpha: 1.,
    })];
    let build = |previous: Option<&Scene>| {
        Scene::build(&commands, &raster, bounds, None, false, previous).unwrap()
    };
    let initial = Arc::strong_count(&bytes);
    let first = build(None);
    assert_eq!(Arc::strong_count(&bytes), initial + 1);
    let next = build(Some(&first));
    assert_eq!(Arc::strong_count(&bytes), initial + 1);
    assert_eq!(
        next.images[&(key, 0)].1.to_rgba().unwrap().2.as_slice(),
        bytes.as_ref()
    );

    // 同一图块的像素变化时保持 Rune 纹理身份。失败的组装不能污染已显示的画面。
    let replacement: Arc<[u8]> = Arc::from([7, 12, 30, 255, 40, 80, 4, 255]);
    let fresh = ImageTable::from_rgba_tiles([(key, 2, 1, replacement.clone())]);
    let raster = LayerRaster {
        images: &fresh,
        ..raster
    };
    let mut too_many = commands.to_vec();
    too_many.resize(4097, commands[0].clone());
    let pixels = next.images[&(key, 0)].1.clone();
    assert!(Scene::build(&too_many, &raster, bounds, None, false, Some(&next)).is_none());
    assert_eq!(pixels.to_rgba().unwrap().2.as_slice(), bytes.as_ref());
    let changed = Scene::build(&commands, &raster, bounds, None, false, Some(&next)).unwrap();
    assert_eq!(pixels.to_rgba().unwrap().2.as_slice(), replacement.as_ref());
    assert_eq!(
        changed.images[&(key, 0)].1.to_rgba().unwrap().2.as_slice(),
        replacement.as_ref()
    );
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
            Some([1.; 4]),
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
    assert!(pixels.as_chunks::<4>().0.contains(&[0, 0, 255, 128]));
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
        Some([1.; 4]),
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
    let build =
        |commands: &[Command]| Scene::build(commands, &raster, bounds, Some([1.; 4]), true, None);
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
