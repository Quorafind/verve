use super::*;
use verve_layout::{FontKey, HeadlessMeasurer, LayoutEngine};
use verve_webview::popup::Popup;
use verve_webview::screenshot::{GlyphMask, render_with};

struct Glyphs;

impl GlyphRaster for Glyphs {
    fn glyph(&self, _: FontKey, glyph: u32, _: f32) -> Option<Arc<GlyphMask>> {
        (glyph == u32::from('A')).then(|| {
            Arc::new(GlyphMask {
                left: 0,
                top: -4,
                width: 3,
                height: 4,
                coverage: vec![255; 12],
            })
        })
    }
}

fn page() -> PageView {
    const STACK: usize = 16 << 20;
    let make_page = || {
        verve::set_thread_stack(STACK);
        let mut runtime = verve::Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            verve_dom::Options {
                viewport: (520., 270.),
                ..Default::default()
            },
        )
        .unwrap();
        runtime
            .eval(
                r#"
            document.body.innerHTML = '<div style="font-size:40px;color:red">A</div>' +
                '<select id="s"><option>X</option><option>Y</option></select>';
            document.getElementById('s').focus();
        "#,
            )
            .unwrap();
        let update = document.update();
        let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        layout.update(&update.snapshot, &update.changes);
        let node = update.snapshot.dom.focused.unwrap();
        PageView {
            applied: 4,
            wants_frame: true,
            gliding: vec![node],
            ime_rect: Some(Rect::new(10., 20., 1., 20.)),
            drop_effect: Some(DropEffect::Copy),
            open_select: Some(node),
            update: Some(update),
            display_list: Some(layout.ensure_display_list()),
            images: Arc::default(),
            videos: Arc::default(),
        }
    };
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(make_page)
        .unwrap()
        .join()
        .unwrap()
}

fn ack(view: &PageView) -> PageView {
    PageView {
        applied: view.applied + 1,
        update: None,
        wants_frame: false,
        gliding: vec![],
        ime_rect: None,
        drop_effect: None,
        open_select: None,
        display_list: view.display_list.clone(),
        images: view.images.clone(),
        videos: view.videos.clone(),
    }
}

fn wire(frame: &Frame) -> Frame {
    let data = postcard::to_allocvec(frame).unwrap();
    postcard::from_bytes(&data).unwrap()
}

#[test]
fn repeat_packet_keeps_the_clock_and_input_credit_without_a_new_snapshot() {
    use super::super::wire::{SHORT_OUTPUT, ToHost, encode_output, read};
    let mut source = page();
    source.open_select = None;
    let mut again = ack(&source);
    again.applied = u64::MAX;
    again.wants_frame = true;
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let frame = encoder.encode(source, Some(&Glyphs), false).unwrap();
    let initial = decoder.receive(frame.into_packet()).unwrap();
    let frame = encoder.encode(again, Some(&Glyphs), false).unwrap();
    let full_size = postcard::experimental::serialized_size(&frame).unwrap();
    let packet = frame.into_packet();
    assert!(matches!(packet, FramePacket::Repeat { .. }));
    assert!(postcard::experimental::serialized_size(&packet).unwrap() < full_size);
    let mut scratch = [0; SHORT_OUTPUT];
    let data = encode_output(&ToHost::Frame(packet), &mut scratch).unwrap();
    assert!(matches!(data, std::borrow::Cow::Borrowed(_)));
    let ToHost::Frame(packet) = read::<ToHost>(&mut &data[..]).unwrap() else {
        panic!("missing repeat");
    };
    let next = decoder.receive(packet).unwrap();
    assert!(next.update.is_none() && next.wants_frame);
    assert_eq!(next.applied, u64::MAX);
    assert!(Arc::ptr_eq(&next.images, &initial.images));
    assert!(Arc::ptr_eq(
        &next.display_list.unwrap(),
        &initial.display_list.unwrap()
    ));
    let revision = u64::MAX;
    let repeat = || FramePacket::Repeat {
        applied: 9,
        wants_frame: false,
        revision: Some(revision),
        scale: 1.,
    };
    let revised = decoder.receive(repeat()).unwrap();
    assert_eq!(revised.update.unwrap().snapshot.revision, revision);
    decoder.reset();
    assert!(decoder.receive(repeat()).is_err());
}

#[test]
fn repeat_must_not_eat_interaction_changes_or_new_pixels() {
    let source = page();
    let second = ack(&source);
    let node = source.open_select.unwrap();
    let mut encoder = Encoder::default();
    let first = encoder.encode(source, Some(&Glyphs), false).unwrap();
    assert!(matches!(first.into_packet(), FramePacket::Update(_)));
    let mut next = encoder.encode(second, Some(&Glyphs), false).unwrap();
    assert!(next.can_repeat());
    next.open_select = Some(node);
    assert!(!next.can_repeat());
    next.open_select = None;
    next.drop_effect = Some(DropEffect::Copy);
    assert!(!next.can_repeat());
    next.drop_effect = None;
    next.ime_rect = Some(Rect::new(0., 0., 1., 2.));
    assert!(!next.can_repeat());
    next.ime_rect = None;
    next.gliding.push(node);
    assert!(!next.can_repeat());
    next.gliding.clear();
    next.hits = Some(Arc::default());
    assert!(!next.can_repeat());
    next.hits = None;
    next.full = true;
    assert!(!next.can_repeat());
}

#[test]
fn inspection_captures_only_the_requested_observed_frame() {
    use super::super::inspection::Inspector;
    let page = page();
    let confirmation = ack(&page);
    let more = ack(&confirmation);
    let count = page.display_list.as_ref().unwrap().items.len();
    let mut inspector = Inspector::new((520, 270), true);
    let observation = inspector.observe(page, true).unwrap();
    assert_eq!(
        (observation.items, observation.text, observation.heading),
        (count, true, 1.)
    );
    let png = inspector.capture(observation.token, Some(&Glyphs)).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    inspector.observe(confirmation, true).unwrap();
    assert_eq!(
        png,
        inspector.capture(observation.token, Some(&Glyphs)).unwrap()
    );
    inspector.observe(more, true).unwrap();
    assert!(inspector.capture(observation.token, Some(&Glyphs)).is_err());
}

fn red_pixels(bytes: &[u8]) -> usize {
    let (pixels, tail) = bytes.as_chunks::<4>();
    assert!(tail.is_empty());
    pixels.iter().filter(|&&p| p == [255, 0, 0, 255]).count()
}

#[test]
fn transparent_canvas_preserves_straight_alpha_after_reset() {
    use verve_layout::{BoxItem, canvas_key};

    for rgba in [false, true] {
        let mut encoder = Encoder::transparent();
        let mut decoder = Decoder::default();
        if rgba {
            encoder.use_rgba_tiles();
            decoder.use_rgba_tiles();
        }
        for dark in [false, true] {
            let mut source = page();
            source.open_select = None;
            source.display_list = Some(Arc::new(DisplayList {
                // 首块同时含半透明和透明像素，第二块是纯色，覆盖两条传输路径。
                items: vec![PaintItem::Box(Box::new(BoxItem::solid(
                    0,
                    Rect::new(128., 0., 384., 256.),
                    [0.; 4],
                    [1., 0., 0., 128. / 255.],
                )))]
                .into(),
                ..Default::default()
            }));
            let glyphs = dark.then_some(&Glyphs as &dyn GlyphRaster);
            let frame = encoder.encode(source, glyphs, dark).unwrap();
            assert!(frame.full);
            let view = decoder.decode(wire(&frame)).unwrap();
            let key = canvas_key(0, 0);
            let bgra = &view.images.get(key).unwrap().frames[0].0;
            assert_eq!(&bgra[..4], &[0; 4]);
            assert_eq!(&bgra[128 * 4..129 * 4], &[0, 0, 255, 128]);
            if rgba {
                let (_, _, pixels) = view.images.rgba_tile(key).unwrap();
                assert_eq!(&pixels[128 * 4..129 * 4], &[255, 0, 0, 128]);
            }
            let picture = render_with(
                &view.display_list.unwrap(),
                &view.images,
                (520, 270),
                None,
                &|_| None,
            )
            .unwrap();
            for x in [160, 320] {
                assert_eq!(&picture.data()[x * 4..x * 4 + 4], &[128, 0, 0, 128]);
            }
            assert_eq!(&picture.data()[516 * 4..517 * 4], &[0; 4]);
            encoder.reset();
            decoder.reset();
        }
    }
}

#[test]
fn rune_keeps_rgba_after_reset_and_screenshot_matches_the_source() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    encoder.use_rgba_tiles();
    decoder.use_rgba_tiles();
    encoder.reset();
    decoder.reset();
    let frame = encoder.encode(page(), Some(&Glyphs), false).unwrap();
    let view = decoder.decode(wire(&frame)).unwrap();
    let red = (0..6)
        .filter_map(|slot| view.images.rgba_tile(verve_layout::canvas_key(slot, 0)))
        .map(|(_, _, rgba)| red_pixels(rgba))
        .sum::<usize>();
    assert_eq!(red, 12);
    let list = view.display_list.unwrap();
    let picture = render_with(&list, &view.images, (520, 270), None, &|_| None).unwrap();
    assert_eq!(red_pixels(picture.data()), red);
}

#[test]
fn projected_view_preserves_glyphs_popup_and_input_ack() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let source = page();
    let select = source.open_select.unwrap();
    let next = ack(&source);
    let frame = encoder.encode(source, Some(&Glyphs), false).unwrap();
    assert!(frame.full);
    assert_eq!(frame.tiles.len(), 6);
    let view = decoder.decode(wire(&frame)).unwrap();
    let list = view.display_list.unwrap();
    assert!(is_projected_frame(&list));
    assert_eq!(view.applied, 4);
    assert!(view.wants_frame);
    assert_eq!(view.gliding, [select]);
    assert_eq!(view.ime_rect, Some(Rect::new(10., 20., 1., 20.)));
    assert_eq!(view.drop_effect, Some(DropEffect::Copy));
    let snapshot = view.update.unwrap().snapshot;
    assert_eq!(snapshot.viewport, (520., 270.));
    let popup = Popup::from_page(view.open_select.unwrap(), &snapshot, &list).unwrap();
    assert_eq!(popup.options[1].label, "Y");
    assert!(
        list.resolved_hitboxes(&|_| None)
            .iter()
            .any(|hit| hit.node == select)
    );
    let pixels = render_with(&list, &view.images, (520, 270), None, &|_| None).unwrap();
    assert_eq!(red_pixels(pixels.data()), 12);
    assert!(view.images.len() < 6);

    let confirm = encoder.encode(next, Some(&Glyphs), false).unwrap();
    assert!(!confirm.full && confirm.tiles.is_empty() && confirm.hits.is_none());
    assert!(postcard::to_allocvec(&confirm).unwrap().len() < 64);
    let ack = decoder.decode(wire(&confirm)).unwrap();
    assert!(ack.update.is_none() && !ack.wants_frame);
    assert_eq!(ack.applied, 5);
    assert!(Arc::ptr_eq(&list, &ack.display_list.unwrap()));
    assert!(Arc::ptr_eq(&view.images, &ack.images));
}

#[test]
fn trimming_paint_caches_keeps_the_last_frame_and_accepts_the_next_delta() {
    struct Tracked(std::cell::Cell<bool>);
    impl GlyphRaster for Tracked {
        fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
            Glyphs.glyph(font, glyph, size)
        }

        fn release_cached_glyphs(&self) {
            self.0.set(true);
        }
    }

    let glyphs = Tracked(std::cell::Cell::new(false));
    let mut encoder = Encoder::transparent();
    let mut decoder = Decoder::default();
    let mut first = page();
    first.open_select = None;
    let mut changed = ack(&first);
    first.display_list = Some(Arc::new(DisplayList::default()));
    Arc::make_mut(changed.display_list.as_mut().unwrap()).revision = 1;
    let unchanged = ack(&first);
    let frame = encoder.encode(first, Some(&glyphs), false).unwrap();
    let old = decoder.decode(wire(&frame)).unwrap();
    assert!(encoder.damage.commands().is_some());
    encoder.trim_paint_caches(Some(&glyphs));
    assert!(glyphs.0.get());
    assert!(encoder.damage.commands().is_none());

    let frame = encoder.encode(unchanged, Some(&glyphs), false).unwrap();
    assert!(!frame.full && frame.tiles.is_empty() && frame.hits.is_none());
    let same = decoder.decode(wire(&frame)).unwrap();
    assert!(Arc::ptr_eq(&old.images, &same.images));

    let frame = encoder.encode(changed, Some(&glyphs), false).unwrap();
    assert!(!frame.full && !frame.tiles.is_empty());
    let view = decoder.decode(wire(&frame)).unwrap();
    let list = view.display_list.unwrap();
    let image = render_with(&list, &view.images, (520, 270), None, &|_| None).unwrap();
    assert_eq!(red_pixels(image.data()), 12);
}

#[test]
fn canvas_updates_reuse_visible_commands_until_scroll_or_resize() {
    use verve_layout::{Cursor, ImageFrames, ImageKey, ObjectFit};

    let mut source = page();
    let id = source.open_select.take().unwrap();
    let key = ImageKey(1);
    let bounds = Rect::new(240., 20., 4., 4.);
    source.display_list = Some(Arc::new(DisplayList {
        revision: 1,
        items: vec![
            PaintItem::PushScroll { node: id },
            PaintItem::Image {
                node: id,
                bounds,
                clip: bounds,
                image: key,
                fit: ObjectFit::Fill,
                frame: 0,
            },
            PaintItem::Hitbox {
                node: id,
                bounds,
                cursor: Cursor::Pointer,
                app_region: None,
            },
            PaintItem::PopScroll,
        ]
        .into(),
        ..Default::default()
    }));
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let mut next = ack(&source);
    let first = encoder.encode(source, Some(&Glyphs), false).unwrap();
    decoder.decode(wire(&first)).unwrap();
    let baseline = encoder.damage.commands().unwrap().as_ptr();
    for blue in [20, 80] {
        let pixels = Arc::new(ImageFrames {
            width: 4,
            height: 4,
            frames: vec![(
                Arc::from([blue, 25, 75, 255].repeat(16)),
                std::time::Duration::ZERO,
            )],
            loops: 1,
        });
        next.images = Arc::new(ImageTable::new([(key, pixels.clone())].into()));
        let frame = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
        assert_eq!(frame.tiles.len(), 1);
        assert!(frame.hits.is_none());
        assert_eq!(encoder.damage.commands().unwrap().as_ptr(), baseline);
        let view = decoder.decode(wire(&frame)).unwrap();
        let list = view.display_list.unwrap();
        let image = render_with(&list, &view.images, (520, 270), None, &|_| None).unwrap();
        let offset = (20 * 520 + 240) * 4;
        assert_eq!(&image.data()[offset..offset + 4], &[75, 25, blue, 255]);
        // 图像表换代但可见位图未换代。
        next.images = Arc::new(ImageTable::new([(key, pixels)].into()));
        let same = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
        assert!(same.tiles.is_empty() && same.hits.is_none());
    }
    let list = Arc::make_mut(next.display_list.as_mut().unwrap());
    list.revision += 1;
    list.scrolls.insert(id, [20., 0.]);
    let scrolled = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
    assert!(scrolled.hits.is_some() && !scrolled.tiles.is_empty());
    let view = decoder.decode(wire(&scrolled)).unwrap();
    let list = view.display_list.unwrap();
    assert_eq!(list.resolved_hitboxes(&|_| None)[0].bounds.x, 220.);
    let image = render_with(&list, &view.images, (520, 270), None, &|_| None).unwrap();
    for (x, expected) in [(220, [75, 25, 80, 255]), (240, [255; 4])] {
        let offset = (20 * 520 + x) * 4;
        assert_eq!(&image.data()[offset..offset + 4], &expected);
    }
    encoder.set_scale(2.);
    let resized = encoder.encode(next, Some(&Glyphs), false).unwrap();
    assert!(resized.full && resized.hits.is_some());
    assert_eq!(resized.tiles.len(), 15);
}

#[test]
fn unchanged_visible_hits_skip_replacement_but_keep_cursor_order_and_removals() {
    use verve_layout::{Cursor, ResolvedHitbox};

    let window = Rect::new(0., 0., 200., 100.);
    let hit = |node, x| ResolvedHitbox {
        node,
        bounds: Rect::new(x, 5., 60., 20.),
        cursor: Cursor::Pointer,
        app_region: None,
    };
    let mut found = [hit(1, 10.), hit(2, 40.), hit(3, 250.)];
    let first = Hit::capture(&found, &[], None, window, None).unwrap();
    assert_eq!(first.len(), 2);
    found[2].bounds.x += 15.;
    assert!(Hit::capture(&found, &[], None, window, Some(&first)).is_none());
    found[0].cursor = Cursor::Text;
    let changed = Hit::capture(&found, &[], None, window, Some(&first)).unwrap();
    assert!(matches!(
        changed[0].item(1.),
        PaintItem::Hitbox {
            cursor: Cursor::Text,
            ..
        }
    ));
    found.swap(0, 1);
    let reordered = Hit::capture(&found, &[], None, window, Some(&changed)).unwrap();
    assert_eq!(reordered[1].node, 1);
    assert!(Hit::capture(&found, &[], None, window, Some(&reordered)).is_none());
    assert!(
        Hit::capture(&[], &[], None, window, Some(&reordered))
            .unwrap()
            .is_empty()
    );
    assert!(
        Hit::capture(&[], &[], None, window, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn input_only_update_keeps_the_visual_segment_and_old_hitboxes() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let source = page();
    let next = ack(&source);
    let initial = encoder.encode(source, Some(&Glyphs), false).unwrap();
    let old = decoder
        .decode(wire(&initial))
        .unwrap()
        .display_list
        .unwrap();
    let mut changed = encoder.encode(next, Some(&Glyphs), false).unwrap();
    changed.hits = Some(Arc::default());
    let new = decoder
        .decode(wire(&changed))
        .unwrap()
        .display_list
        .unwrap();

    assert_ne!(old.revision, new.revision);
    assert!(Arc::ptr_eq(
        &old.items.segments()[0],
        &new.items.segments()[0]
    ));
    assert!(new.items.segments()[1].is_empty());
    assert!(!old.items.segments()[1].is_empty());

    let reset = decoder
        .decode(wire(&initial))
        .unwrap()
        .display_list
        .unwrap();
    assert!(!Arc::ptr_eq(
        &new.items.segments()[0],
        &reset.items.segments()[0]
    ));
}

#[test]
fn reset_requires_a_keyframe_and_new_scale_covers_the_full_css_extent() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let source = page();
    let next = ack(&source);
    let first = encoder.encode(source, Some(&Glyphs), false).unwrap();
    let initial = decoder.decode(wire(&first)).unwrap();
    encoder.set_scale(2.);
    let same = ack(&next);
    let scaled = encoder.encode(next, Some(&Glyphs), false).unwrap();
    assert!(scaled.full);
    assert_eq!(scaled.tiles.len(), 15);
    let view = decoder.decode(wire(&scaled)).unwrap();
    assert_ne!(
        initial.display_list.unwrap().revision,
        view.display_list.unwrap().revision
    );
    let delta = encoder.encode(same, Some(&Glyphs), false).unwrap();
    decoder.reset();
    assert!(decoder.decode(wire(&delta)).is_err());
    encoder.reset();
    let restored = encoder.encode(page(), Some(&Glyphs), false).unwrap();
    assert!(restored.full);
    assert_eq!(restored.tiles.len(), 15);
    assert!(decoder.decode(wire(&restored)).is_ok());
}

#[test]
fn large_frame_stream_preserves_tiles_and_stops_at_frame_boundary() {
    use super::super::wire::{ToHost, read, write_pixels};
    let mut frame = Encoder::default()
        .encode(page(), Some(&Glyphs), false)
        .unwrap();
    let grid = Grid::new((520., 270.), 1.).unwrap();
    let mut data = vec![255; 520 * 270 * 4];
    for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (i % 197) as u8;
        px[1] = (i % 251) as u8;
    }
    let mut stamps = Fingerprints::default();
    stamps.rgba = true;
    frame.tiles = stamps.diff_region(grid, &data, true, damage::Region::full(grid));
    let count = frame.tiles.len();
    let message = ToHost::Frame(frame.into_packet());
    let expected = super::super::wire::encode(&message).unwrap();
    let mut rgba = Vec::new();
    tiles::PACKS.set(0);
    write_pixels(&mut rgba, message).unwrap();
    assert_eq!(tiles::PACKS.get(), count);
    assert!(expected == rgba);
    let ToHost::Frame(FramePacket::Update(mut frame)) = read::<ToHost>(&mut &rgba[..]).unwrap()
    else {
        panic!("expected RGBA frame")
    };
    frame.tiles =
        Fingerprints::default().diff_region(grid, &data, true, damage::Region::full(grid));
    let count = frame.tiles.len();
    let message = ToHost::Frame(FramePacket::Update(frame));
    let expected = super::super::wire::encode(&message).unwrap();
    let mut bytes = Vec::new();
    tiles::PACKS.set(0);
    write_pixels(&mut bytes, message).unwrap();
    assert_eq!(tiles::PACKS.get(), count);
    assert!(expected == bytes);
    assert!(bytes.len() > 512 * 1024);
    let end = bytes.len();
    assert!(read::<ToHost>(&mut &bytes[..end - 1]).is_err());
    bytes.extend([7, 9]);
    let mut stream = &bytes[..];
    let ToHost::Frame(frame) = read::<ToHost>(&mut stream).unwrap() else {
        panic!("expected frame")
    };
    assert_eq!(stream, [7, 9]);
    let view = Decoder::default().receive(frame).unwrap();
    let rendered = render_with(
        &view.display_list.unwrap(),
        &view.images,
        (520, 270),
        None,
        &|_| None,
    )
    .unwrap();
    assert_eq!(rendered.data(), &data[..]);
    bytes[4..8].copy_from_slice(&(((end - 7) as u32) | (1 << 30)).to_le_bytes());
    assert!(read::<ToHost>(&mut &bytes[..]).is_err());
}

#[test]
fn oversized_lists_and_invalid_caret_do_not_reach_ui() {
    let mut frame = Encoder::default()
        .encode(page(), Some(&Glyphs), false)
        .unwrap();
    frame.ime_rect = Some(Rect::new(f32::NAN, 0., 1., 2.));
    assert!(Decoder::default().decode(wire(&frame)).is_err());
    frame.ime_rect = None;
    frame.gliding = vec![0; 65_537];
    let data = postcard::to_allocvec(&frame).unwrap();
    assert!(postcard::from_bytes::<Frame>(&data).is_err());
}

#[test]
fn complex_frames_refresh_hits_and_pixels_independently_and_only_keep_small_unit_scale_baselines() {
    use verve_layout::{Cursor, ImageFrames, ImageKey, ObjectFit, TransformItem};

    let mut source = page();
    let node = source.open_select.take().unwrap();
    let key = ImageKey(123);
    let bounds = Rect::new(20., 20., 4., 4.);
    let list = |x| {
        Arc::new(DisplayList {
            revision: x,
            items: vec![
                PaintItem::PushTransform(Box::new(TransformItem {
                    matrix: [1., 0., 0., 1., 5., 0.],
                    scrolls: vec![],
                    sticky: None,
                })),
                PaintItem::Image {
                    node,
                    bounds,
                    clip: bounds,
                    image: key,
                    fit: ObjectFit::Fill,
                    frame: 0,
                },
                PaintItem::PopTransform,
                PaintItem::Hitbox {
                    node,
                    bounds: Rect::new(x as f32, 10., 20., 20.),
                    cursor: Cursor::Pointer,
                    app_region: None,
                },
            ]
            .into(),
            ..Default::default()
        })
    };
    source.display_list = Some(list(1));
    let mut next = ack(&source);
    let mut encoder = Encoder::default();
    let first = encoder.encode(source, Some(&Glyphs), false).unwrap();
    assert!(first.full && encoder.scene.is_some() && encoder.damage.commands().is_none());
    encoder.trim_paint_caches(Some(&Glyphs));
    assert!(encoder.scene.is_some() && encoder.underlay.is_none());

    next.display_list = Some(list(2));
    let same = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
    assert!(same.tiles.is_empty() && same.hits.is_some());
    assert_eq!(same.applied, next.applied + 1);
    let pixels = Arc::new(ImageFrames {
        width: 4,
        height: 4,
        frames: vec![(
            Arc::from([0, 0, 255, 255].repeat(16)),
            std::time::Duration::ZERO,
        )],
        loops: 1,
    });
    next.images = Arc::new(ImageTable::new([(key, pixels)].into()));
    let decoded = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
    assert!(!decoded.tiles.is_empty());
    // 图片表换代而命令未变时借用原基线。缺图、恢复和再次换代都要正确提交。
    let loaded = next.images.clone();
    next.images = Arc::new(ImageTable::default());
    let removed = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
    assert!(!removed.tiles.is_empty());
    next.images = loaded;
    let restored = encoder.encode(ack(&next), Some(&Glyphs), false).unwrap();
    assert!(!restored.tiles.is_empty());
    // 网页没有声明支持深色时，系统偏好深色也不改变白色底，无需重发图块。
    let dark = encoder.encode(ack(&next), Some(&Glyphs), true).unwrap();
    assert!(dark.tiles.is_empty());
    encoder.set_scale(1.5);
    let scaled = encoder.encode(ack(&next), Some(&Glyphs), true).unwrap();
    assert!(scaled.full && !scaled.tiles.is_empty());
    encoder.trim_paint_caches(None);
    assert!(encoder.scene.is_none());
    next.display_list = Some(list(3));
    let resumed = encoder.encode(next, Some(&Glyphs), true).unwrap();
    assert!(resumed.hits.is_some() && resumed.tiles.is_empty() && encoder.scene.is_some());
}

#[test]
fn projected_view_preserves_inline_link_hitboxes_cursor_and_href() {
    use verve_layout::Cursor;

    const STACK: usize = 16 << 20;
    let source = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            verve::set_thread_stack(STACK);
            let mut runtime = verve::Runtime::new();
            let document = verve_dom::install(
                &mut runtime,
                verve_dom::Options {
                    url: "https://news.example/item?id=1".into(),
                    viewport: (520., 270.),
                    ..Default::default()
                },
            )
            .unwrap();
            runtime
                .eval(
                    r#"
                document.body.style.margin = '0';
                document.body.innerHTML =
                    '<table style="border-collapse:collapse"><tr><td>' +
                    '<a id="newest" href="/newest" style="font-size:20px">new</a> ' +
                    '<a id="login" href="login?goto=news" style="font-size:20px"><b>login</b></a> ' +
                    '<span id="ghost" style="pointer-events:none;font-size:20px">ghost</span>' +
                    '</td></tr></table>';
            "#,
                )
                .unwrap();
            let update = document.update();
            let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
            layout.update(&update.snapshot, &update.changes);
            PageView {
                applied: 1,
                wants_frame: false,
                gliding: vec![],
                ime_rect: None,
                drop_effect: None,
                open_select: None,
                update: Some(update),
                display_list: Some(layout.ensure_display_list()),
                images: Arc::default(),
                videos: Arc::default(),
            }
        })
        .unwrap()
        .join()
        .unwrap();

    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let frame = encoder.encode(source, Some(&Glyphs), false).unwrap();
    let view = decoder.decode(wire(&frame)).unwrap();
    let list = view.display_list.unwrap();
    let snapshot = view.update.unwrap().snapshot;
    let hits = list.resolved_hitboxes(&|_| None);

    let find_link = |expected_href: &str| {
        hits.iter().find(|hit| {
            verve_webview::link::of(&snapshot, hit.node).as_deref() == Some(expected_href)
        })
    };

    let newest = find_link("https://news.example/newest").expect("inline <a> hitbox projected");
    assert_eq!(newest.cursor, Cursor::Pointer);
    let newest_mid = (
        newest.bounds.x + newest.bounds.width * 0.5,
        newest.bounds.y + newest.bounds.height * 0.5,
    );
    assert_eq!(
        list.hit_test(newest_mid.0, newest_mid.1, &|_| None),
        Some(newest.node)
    );

    let login =
        find_link("https://news.example/login?goto=news").expect("nested <a><b> hitbox projected");
    assert_eq!(login.cursor, Cursor::Pointer);

    assert!(
        !hits
            .iter()
            .any(|hit| snapshot.dom.get_attr(hit.node, "id").as_deref() == Some("ghost")),
        "pointer-events: none text should not project a hitbox"
    );
}

#[test]
fn a_zoomed_page_reaches_the_window_in_window_coordinates() {
    // 页面按 520 × 270 排版，在 1.5 倍像素比的窗口里放大到 125%。
    let zoom = |factor: f32| Zoom {
        factor,
        window: (520. * 1.25, 270. * 1.25),
        density: 1.5,
    };
    let bounds = |view: &PageView| -> Vec<Rect> {
        let list = view.display_list.as_deref().unwrap();
        (list.items.iter())
            .filter_map(|item| match item {
                PaintItem::Hitbox { bounds, .. } => Some(*bounds),
                PaintItem::Control(control) => Some(control.bounds),
                _ => None,
            })
            .collect()
    };
    let view = page();
    let mut encoder = Encoder::default();
    encoder.set_scale(1.5);
    let plain = encoder.encode(page(), Some(&Glyphs), false).unwrap();
    let plain = Decoder::default().decode(wire(&plain)).unwrap();

    let mut encoder = Encoder::default();
    encoder.set_zoom(zoom(1.25));
    let frame = encoder.encode(view, Some(&Glyphs), false).unwrap();
    let mut decoder = Decoder::default();
    let shown = decoder.decode(wire(&frame)).unwrap();
    let snapshot = &shown.update.as_ref().unwrap().snapshot;
    assert_eq!(snapshot.viewport, zoom(1.25).window);
    assert_eq!(snapshot.device_pixel_ratio, 1.5);
    assert_eq!(shown.ime_rect, Some(Rect::new(12.5, 25., 1.25, 25.)));
    let grown: Vec<_> = bounds(&plain).iter().map(|r| grown(*r, 1.25)).collect();
    assert!(!grown.is_empty());
    assert_eq!(bounds(&shown), grown);
    // 图块铺满整个窗口，不多也不少。
    let list = shown.display_list.as_deref().unwrap();
    let edge = (list.items.iter())
        .filter_map(|item| match item {
            PaintItem::Image { bounds, .. } => Some(*bounds),
            PaintItem::Box(tile) => Some(tile.bounds),
            _ => None,
        })
        .fold((0f32, 0f32), |(x, y), r| {
            (x.max(r.x + r.width), y.max(r.y + r.height))
        });
    let window = zoom(1.25).window;
    assert!((edge.0 - window.0).abs() < 1. && (edge.1 - window.1).abs() < 1.);

    let mut broken = wire(&frame);
    broken.zoom = Some(zoom(0.));
    assert!(decoder.decode(broken).is_err());
}

#[cfg(unix)]
#[test]
fn shm_frame_roundtrip_shrinks_wire_payload_and_fails_closed_without_host_mapping() {
    use verve_page::shm::{ShmChild, ShmHost};

    let (mut shm_host, desc) = ShmHost::create(4 * 1024 * 1024).unwrap();
    let mut shm_child = ShmChild::open(&desc).unwrap();
    shm_host.unlink();

    let grid = Grid::new((520., 270.), 1.).unwrap();
    let mut data = vec![255u8; 520 * 270 * 4];
    for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (i % 197) as u8;
        px[1] = (i % 251) as u8;
        px[2] = ((i / 13) % 239) as u8;
    }

    for rgba in [false, true] {
        let mut encoder = Encoder::default();
        let mut decoder = Decoder::default();
        if rgba {
            encoder.use_rgba_tiles();
            decoder.use_rgba_tiles();
        }
        let mut frame = encoder.encode(page(), Some(&Glyphs), false).unwrap();
        let mut stamps = Fingerprints::default();
        stamps.rgba = rgba;
        frame.tiles = stamps.diff_region(grid, &data, true, damage::Region::full(grid));
        let inline_len = postcard::to_allocvec(&frame).unwrap().len();
        let written = frame.externalize_to_shm(&mut shm_child);
        assert!(written >= data.len());
        let packet_bytes = postcard::to_allocvec(&frame.into_packet()).unwrap();
        assert!(
            packet_bytes.len() * 10 < inline_len,
            "SHM wire packet ({}) should be dramatically smaller than inline ({})",
            packet_bytes.len(),
            inline_len
        );

        // Missing host SHM mapping must fail closed instead of panicking or accepting invalid tiles.
        let packet_no_shm: FramePacket = postcard::from_bytes(&packet_bytes).unwrap();
        assert!(Decoder::default().receive(packet_no_shm).is_err());

        // Decoding with host SHM materializes exact pixel data for both BGRA and RGBA paths.
        let packet: FramePacket = postcard::from_bytes(&packet_bytes).unwrap();
        let view = decoder.receive_with_shm(packet, Some(&shm_host)).unwrap();
        let rendered = render_with(
            &view.display_list.unwrap(),
            &view.images,
            (520, 270),
            None,
            &|_| None,
        )
        .unwrap();
        assert_eq!(rendered.data(), &data[..]);
    }
}

#[test]
fn projected_scrollers_enable_safe_root_prediction_and_disable_on_fixed_headers() {
    let scrollable_page = |fixed_header: bool| -> PageView {
        const STACK: usize = 16 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                verve::set_thread_stack(STACK);
                let mut runtime = verve::Runtime::new();
                let document = verve_dom::install(
                    &mut runtime,
                    verve_dom::Options {
                        viewport: (520., 270.),
                        ..Default::default()
                    },
                )
                .unwrap();
                let header = if fixed_header {
                    r#"<div style="position:fixed;top:0;left:0;width:520px;height:40px;background:blue"></div>"#
                } else {
                    ""
                };
                runtime
                    .eval(&format!(
                        r#"document.body.style.margin = '0';
                           document.body.innerHTML = '{header}' +
                             '<div style="height:1200px;background:white">' +
                             '<a href="/top" style="display:block;height:40px">link</a>' +
                             '</div>';"#
                    ))
                    .unwrap();
                let update = document.update();
                let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
                layout.update(&update.snapshot, &update.changes);
                PageView {
                    applied: 1,
                    wants_frame: false,
                    gliding: vec![],
                    ime_rect: None,
                    drop_effect: None,
                    open_select: None,
                    update: Some(update),
                    display_list: Some(layout.ensure_display_list()),
                    images: Arc::default(),
                    videos: Arc::default(),
                }
            })
            .unwrap()
            .join()
            .unwrap()
    };

    // Plain scrolling page: root scroller is projected and predictable (not in sticky_scrolls).
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let frame = encoder
        .encode(scrollable_page(false), Some(&Glyphs), false)
        .unwrap();
    let view = decoder.decode(wire(&frame)).unwrap();
    let list = view.display_list.unwrap();
    let root = list.root.expect("projected root scroller");
    assert!(!list.sticky_scrolls.contains(&root));
    assert_eq!(
        list.wheel(100., 100., [0., 80.], &|_| None),
        Some((root, [0., 80.]))
    );
    // Predicting root scroll shifts projected hitboxes by delta without shifting steady state.
    let steady_y = list.resolved_hitboxes(&|_| None)[0].bounds.y;
    let pred_y = list.resolved_hitboxes(&|n| (n == root).then_some([0., 80.]))[0]
        .bounds
        .y;
    assert!((steady_y - pred_y - 80.).abs() < 0.01);

    // Page with position:fixed header: scrollers still project, but root is marked sticky_scrolls.
    let mut fixed_encoder = Encoder::default();
    let mut fixed_decoder = Decoder::default();
    let fixed_frame = fixed_encoder
        .encode(scrollable_page(true), Some(&Glyphs), false)
        .unwrap();
    let fixed_view = fixed_decoder.decode(wire(&fixed_frame)).unwrap();
    let fixed_list = fixed_view.display_list.unwrap();
    let fixed_root = fixed_list.root.expect("fixed page root scroller");
    assert!(fixed_list.sticky_scrolls.contains(&fixed_root));
    assert_eq!(
        fixed_list.wheel(100., 100., [0., 80.], &|_| None),
        Some((fixed_root, [0., 80.]))
    );
}

fn assert_covered_slot(mut covered: Vec<verve_webview::plan::Command>, window: Rect, inner: Rect) {
    use verve_webview::plan::Shape;
    let slots = Overlays::extract(
        &mut covered,
        &HashSet::from([7]),
        &HashSet::new(),
        window,
        None,
        None,
    );
    assert!(slots.underlay_holes.contains(&7));
    assert_eq!(covered.len(), 1);
    let Shape::Video { visible, radii, .. } = covered[0].shape else {
        panic!("expected a top-level hole")
    };
    assert_eq!(visible, inner);
    assert_eq!(radii, [6.; 4]);
}

#[test]
fn remote_slot_preserves_rounding_and_disjoint_border_opacity() {
    use verve_webview::plan::{Command, Shape};
    let window = Rect::new(0., 0., 320., 240.);
    let bounds = Rect::new(2., 2., 100., 50.);
    let cmd = |shape| Command { shape, clip: None };
    let video = || {
        cmd(Shape::Video {
            bounds,
            visible: bounds,
            node: 7,
            radii: [0.; 4],
            alpha: 1.,
        })
    };
    let extract = |commands: &mut Vec<_>| {
        Overlays::extract(
            commands,
            &HashSet::new(),
            &HashSet::from([7]),
            window,
            None,
            None,
        )
        .remote_frames
        .unwrap()
        .0
    };
    let mut rounded = vec![
        cmd(Shape::RoundedClipBegin {
            bounds,
            radii: [8.; 4],
        }),
        video(),
        cmd(Shape::RoundedClipEnd),
    ];
    let slots = extract(&mut rounded);
    assert_eq!(slots[0].radii, [8.; 4]);
    assert!(rounded.is_empty());
    let inner = Rect::new(12., 2., 80., 50.);
    let cropped_video = || {
        vec![
            cmd(Shape::RoundedClipBegin {
                bounds: inner,
                radii: [6.; 4],
            }),
            video(),
            cmd(Shape::RoundedClipEnd),
        ]
    };
    let mut cropped = cropped_video();
    let slots = extract(&mut cropped);
    assert_eq!(slots[0].bounds, bounds);
    assert_eq!(slots[0].visible, inner);
    assert_eq!(slots[0].radii, [6.; 4]);
    let mut covered = cropped_video();
    covered.push(video());
    assert_covered_slot(covered, window, inner);

    let opacity = |width| {
        vec![
            cmd(Shape::OpacityBegin(0.5)),
            cmd(Shape::Border {
                bounds: Rect::new(0., 0., 104., 54.),
                widths: [width; 4],
                radii: [0.; 4],
                color: [1.; 4],
                dashed: false,
            }),
            video(),
            cmd(Shape::OpacityEnd),
        ]
    };
    let mut separate = opacity(2.);
    assert_eq!(extract(&mut separate)[0].alpha, 0.5);
    assert_eq!(separate.len(), 3);
    assert!(matches!(separate[1].shape, Shape::Border { .. }));
    let mut overlapping = opacity(4.);
    assert!(extract(&mut overlapping).is_empty());
    assert_eq!(overlapping.len(), 4);
}

fn assert_overlay(v1: PageView, video_node: NodeId) {
    use verve_layout::canvas_key;
    let list1 = v1.display_list.unwrap();
    let video_pos1 = list1
        .items
        .iter()
        .position(|i| matches!(i, PaintItem::Video { node, .. } if *node == video_node))
        .expect("overlay video item");
    let tile_pos1 = list1
        .items
        .iter()
        .position(|i| matches!(i, PaintItem::Box(_) | PaintItem::Image { .. }))
        .expect("tile item");
    assert!(
        video_pos1 > tile_pos1,
        "unoccluded surface must sit above tiles"
    );
    assert!(
        v1.images.rgba_tile(canvas_key(0, 0)).is_none(),
        "pure red tile compacts to solid box"
    );
}

fn assert_underlay(v2: PageView, video_node: NodeId) {
    use verve_layout::canvas_key;
    let list2 = v2.display_list.unwrap();
    let video_pos2 = list2
        .items
        .iter()
        .position(|i| matches!(i, PaintItem::Video { node, .. } if *node == video_node))
        .expect("underlay video item");
    let tile_pos2 = list2
        .items
        .iter()
        .position(|i| matches!(i, PaintItem::Image { .. }))
        .expect("raster tile with hole");
    assert!(
        video_pos2 < tile_pos2,
        "occluded surface must sit below tiles"
    );
    let (w, _h, tile_rgba) = v2
        .images
        .rgba_tile(canvas_key(0, 0))
        .expect("rgba tile pixels");
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * w as usize + x) * 4;
        [
            tile_rgba[i],
            tile_rgba[i + 1],
            tile_rgba[i + 2],
            tile_rgba[i + 3],
        ]
    };
    assert_eq!(px(5, 5), [255, 0, 0, 255], "red background outside video");
    assert_eq!(
        px(25, 25),
        [0, 0, 0, 0],
        "transparent hole over underlay video"
    );
    assert_eq!(
        px(50, 40),
        [0, 255, 0, 255],
        "green HTML badge preserved on top of hole"
    );
}

fn assert_cpu_fallback(v3: PageView, video_node: NodeId) {
    use verve_layout::canvas_key;
    let list3 = v3.display_list.unwrap();
    assert!(
        !list3
            .items
            .iter()
            .any(|i| matches!(i, PaintItem::Video { node, .. } if *node == video_node)),
        "disabled direct node must not emit projected video overlay"
    );
    let (w3, _h3, tile3) = v3
        .images
        .rgba_tile(canvas_key(0, 0))
        .expect("fallback tile pixels");
    let i = (25 * w3 as usize + 25) * 4;
    assert_eq!(
        [tile3[i], tile3[i + 1], tile3[i + 2], tile3[i + 3]],
        [0, 0, 255, 255],
        "CPU fallback video pixels rasterized into tile"
    );
}

fn video_views(video_node: NodeId) -> impl Fn(u64, u64, bool, bool) -> PageView {
    use verve_layout::{BoxItem, ObjectFit};
    use verve_page::media::VideoFrame;

    let video_rect = Rect::new(20., 20., 80., 60.);
    let badge_rect = Rect::new(40., 30., 30., 20.);
    let solid_box = |node: NodeId, bounds: Rect, color: [f32; 4]| {
        PaintItem::Box(Box::new(BoxItem::solid(node, bounds, [0.; 4], color)))
    };
    let videos = Arc::new(VideoFrameTable::new(HashMap::from([(
        video_node,
        Arc::new(VideoFrame {
            seq: 1,
            width: 2,
            height: 2,
            // Pure blue in BGRA8: [B=255, G=0, R=0, A=255].
            pixels: Arc::new(vec![
                255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
            ]),
        }),
    )])));
    move |applied: u64, revision: u64, with_badge: bool, with_update: bool| {
        let mut items = vec![
            solid_box(1, Rect::new(0., 0., 160., 120.), [1., 0., 0., 1.]),
            PaintItem::Video {
                node: video_node,
                bounds: video_rect,
                clip: video_rect,
                fit: ObjectFit::Fill,
            },
        ];
        if with_badge {
            items.push(solid_box(2, badge_rect, [0., 1., 0., 1.]));
        }
        PageView {
            applied,
            wants_frame: false,
            gliding: vec![],
            ime_rect: None,
            drop_effect: None,
            open_select: None,
            update: with_update.then(|| Update {
                snapshot: HostSnapshot::resized(&page().update.unwrap().snapshot, (160., 120.), 1.),
                changes: Default::default(),
            }),
            display_list: Some(Arc::new(DisplayList {
                revision,
                items: items.into(),
                ..Default::default()
            })),
            images: Arc::default(),
            videos: Arc::clone(&videos),
        }
    }
}

#[test]
fn direct_overlay_skips_tile_raster_and_underlay_punches_transparent_hole() {
    let video_node: NodeId = 42;
    let make_view = video_views(video_node);

    let mut encoder = Encoder::default();
    encoder.use_rgba_tiles();
    encoder.set_direct_nodes(HashSet::from([video_node]));
    let mut decoder = Decoder::default();
    decoder.use_rgba_tiles();

    // Case 1: unoccluded direct surface -> overlay emitted AFTER tiles, tiles stay pure red.
    let f1 = encoder
        .encode(make_view(1, 1, false, true), Some(&Glyphs), false)
        .unwrap();
    let v1 = decoder.decode(wire(&f1)).unwrap();
    assert_overlay(v1, video_node);

    // Case 2: HTML green badge overlaps video -> underlay emitted BEFORE tiles + transparent hole.
    let f2 = encoder
        .encode(make_view(2, 2, true, false), Some(&Glyphs), false)
        .unwrap();
    let v2 = decoder.decode(wire(&f2)).unwrap();
    assert_underlay(v2, video_node);

    // Case 3: direct surface disabled -> falls back cleanly to CPU tile rasterization (blue video).
    encoder.set_direct_nodes(HashSet::new());
    let f3 = encoder
        .encode(make_view(3, 2, true, false), Some(&Glyphs), false)
        .unwrap();
    let v3 = decoder.decode(wire(&f3)).unwrap();
    assert_cpu_fallback(v3, video_node);
}
