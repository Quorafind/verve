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
    let message = ToHost::Frame(Box::new(frame));
    let expected = super::super::wire::encode(&message).unwrap();
    let mut rgba = Vec::new();
    tiles::PACKS.set(0);
    write_pixels(&mut rgba, message).unwrap();
    assert_eq!(tiles::PACKS.get(), count);
    assert!(expected == rgba);
    let ToHost::Frame(mut frame) = read::<ToHost>(&mut &rgba[..]).unwrap() else {
        panic!("expected RGBA frame")
    };
    frame.tiles =
        Fingerprints::default().diff_region(grid, &data, true, damage::Region::full(grid));
    let count = frame.tiles.len();
    let message = ToHost::Frame(frame);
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
    let view = Decoder::default().decode(*frame).unwrap();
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
