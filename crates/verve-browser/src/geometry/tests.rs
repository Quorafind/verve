use super::*;
use verve_layout::{BoxItem, HeadlessMeasurer, LayoutEngine, TransformItem};

fn page(body: &'static str) -> PresentedPage {
    // 和网页隔离线程一样给 Boa 独立栈，直接运行测试二进制时也不依赖环境变量。
    const STACK: usize = 16 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            layout_page(body)
        })
        .expect("page thread")
        .join()
        .expect("layout")
}

fn layout_page(body: &str) -> PresentedPage {
    let mut runtime = verve::Runtime::new();
    let document = verve_dom::install(
        &mut runtime,
        verve_dom::Options {
            viewport: (400., 300.),
            ..Default::default()
        },
    )
    .expect("install DOM");
    let html = serde_json::to_string(body).expect("inline HTML");
    runtime
        .eval(&format!("document.body.innerHTML = {html}"))
        .expect("load HTML");
    let update = document.update();
    let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    layout.update(&update.snapshot, &update.changes);
    PresentedPage {
        list: layout.ensure_display_list(),
        snapshot: update.snapshot,
        viewport: [400., 300.],
        viewport_corners: [0.; 4],
        window_origin: [212., 38.],
        blocked: false,
    }
}

fn id(frame: &PresentedPage, name: &str) -> NodeId {
    let dom = &frame.snapshot.dom;
    dom.descendants(dom.document)
        .into_iter()
        .find(|&node| dom.get(node).and_then(|n| n.attr("id")) == Some(name))
        .expect("test element")
}

fn element(geometry: &Geometry, node: NodeId) -> &Element {
    geometry
        .elements
        .iter()
        .find(|elem| elem.node == node)
        .expect("painted node")
}

fn hit(node: NodeId, bounds: Rect) -> PaintItem {
    PaintItem::Hitbox {
        node,
        bounds,
        cursor: Cursor::Auto,
        app_region: None,
    }
}

#[test]
fn inline_links_have_real_targets_and_editable_contents_stay_private() {
    let frame = page(
        r#"
        <p><a href="/details?q=private-url" id="link">Details</a></p>
        <p><a href="/open" id="outer"><span id="inner">Open</span></a></p>
        <input type="password" id="password" aria-label="Passcode" value="never-output">
        <div contenteditable="true"><span>secret-draft</span></div>
        <div style="display:none" id="hidden">hidden-text</div>
        <button id="disabled" disabled>Unavailable</button>
    "#,
    );
    let geometry = capture(&frame, 42, 7, 2.).expect("geometry");
    let link = element(&geometry, id(&frame, "link"));
    assert_eq!(link.label.as_deref(), Some("Details"));
    assert!(link.interactive);
    let [x, y] = link.click.expect("text hit");
    assert_eq!(link.window_click, Some([x + 212., y + 38.]));
    let outer = id(&frame, "outer");
    let (target, _) = Scene::build(&frame, true)
        .point(outer, None)
        .expect("link wrapping text");
    assert_eq!(target, id(&frame, "inner"));
    assert!(element(&geometry, id(&frame, "disabled")).click.is_none());
    assert_eq!(
        element(&geometry, id(&frame, "password")).label.as_deref(),
        Some("Passcode")
    );
    assert!(
        !geometry
            .elements
            .iter()
            .any(|e| e.node == id(&frame, "hidden"))
    );
    let json = serde_json::to_string(&geometry).expect("serialize geometry");
    for private in ["never-output", "secret-draft", "hidden-text", "private-url"] {
        assert!(!json.contains(private));
    }
}

#[test]
fn root_and_nested_scroll_transform_clip_and_scale_are_independent() {
    let mut frame = page("<main><button id='target'></button><span id='art'></span></main>");
    let node = id(&frame, "target");
    let art = id(&frame, "art");
    let root = frame.snapshot.dom.html;
    let list = DisplayList {
        revision: 99,
        root: Some(root),
        scrolls: HashMap::from([(root, [5., 70.]), (art, [2., 10.])]),
        items: vec![
            PaintItem::PushScroll { node: root },
            PaintItem::PushClip {
                bounds: Rect::new(5., 70., 23., 150.),
                radii: [0.; 4],
            },
            PaintItem::PushScroll { node: art },
            PaintItem::PushTransform(Box::new(TransformItem {
                matrix: Affine2D::scale(2., 1.).m,
                scrolls: vec![],
                sticky: None,
            })),
            hit(node, Rect::new(17., 90., 20., 40.)),
            PaintItem::PopTransform,
            PaintItem::PopScroll,
            PaintItem::PopClip,
            PaintItem::PopScroll,
            PaintItem::Box(Box::new(BoxItem::solid(
                art,
                Rect::new(0., 800., 10., 14.),
                [0.; 4],
                [1.; 4],
            ))),
        ]
        .into(),
        ..Default::default()
    };
    frame.list = Arc::new(list);
    let geometry = capture(&frame, 42, 7, 2.).expect("geometry");
    assert_eq!(
        (geometry.tab_id, geometry.generation, geometry.revision),
        (42, 7, 99)
    );
    let target = element(&geometry, node);
    assert_eq!(target.viewport, [20., 10., 40., 40.]);
    assert_eq!(target.document, [25., 80., 40., 40.]);
    assert_eq!(target.window, [232., 48., 40., 40.]);
    assert_eq!(target.visible, Some([20., 10., 26., 40.]));
    assert_eq!(target.click, Some([33., 30.]));
    let offscreen = element(&geometry, art);
    assert_eq!(offscreen.viewport, [0., 800., 10., 14.]);
    assert!(offscreen.click.is_none() && offscreen.visible.is_none());
}

#[test]
fn overlapping_targets_reject_hidden_stale_and_out_of_bounds_clicks() {
    let mut frame = page("<button id='bottom'></button><button id='top'></button>");
    let bottom = id(&frame, "bottom");
    let top = id(&frame, "top");
    let lower = hit(bottom, Rect::new(0., 5., 100., 50.));
    frame.list = Arc::new(DisplayList {
        items: vec![lower.clone(), hit(top, Rect::new(20., 5., 80., 50.))].into(),
        ..Default::default()
    });
    let scene = Scene::build(&frame, true);
    assert!(scene.point(bottom, None).is_some_and(|(_, [x, _])| x < 20.));
    assert_eq!(scene.point(top, Some([50., 20.])), Some((top, [50., 20.])));
    for invalid in [[50., 20.], [-1., 20.], [1., 55.], [f32::NAN, 7.]] {
        assert_eq!(scene.point(bottom, Some(invalid)), None);
    }
    assert_eq!(scene.point(u32::MAX, None), None);
    frame.blocked = true;
    assert_eq!(Scene::build(&frame, true).point(top, None), None);
    frame.blocked = false;
    frame.list = Arc::new(DisplayList {
        items: vec![
            lower,
            PaintItem::PushOpacity {
                node: top,
                opacity: 0.,
            },
            hit(top, Rect::new(0., 0., 150., 120.)),
            PaintItem::PopOpacity,
        ]
        .into(),
        ..Default::default()
    });
    let geometry = capture(&frame, 42, 7, 2.).expect("geometry");
    assert!(geometry.elements.iter().all(|e| e.click.is_none()));
}

#[test]
fn a_transformed_bounding_box_does_not_create_phantom_clicks() {
    let mut frame = page("<button id='tilted'>Turn</button>");
    let node = id(&frame, "tilted");
    frame.list = Arc::new(DisplayList {
        items: vec![
            PaintItem::PushTransform(Box::new(TransformItem {
                matrix: [1., 1., -1., 1., 100., 50.],
                scrolls: vec![],
                sticky: None,
            })),
            hit(node, Rect::new(0., 0., 20., 20.)),
            PaintItem::PopTransform,
        ]
        .into(),
        ..Default::default()
    });
    let scene = Scene::build(&frame, true);
    assert_eq!(scene.point(node, None), Some((node, [100., 70.])));
    assert_eq!(scene.point(node, Some([81., 51.])), None);
    assert_eq!(frame.list.hit_test(81., 51., &|_| None), None);
    assert_eq!(frame.list.hit_test(100., 70., &|_| None), Some(node));
}

#[test]
fn immutable_frame_can_leave_the_ui_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Frame>();
}

#[cfg(feature = "gpui")]
#[test]
fn empty_dom_view_has_no_click_targets() {
    let view = verve_webview::DomView::new(None);
    assert!(capture(&view, 0, 0, 1.).is_none());
    assert!(click_point(&view, 0).is_none());
    assert!(click_at(&view, 0, [0., 0.]).is_none());
}

#[test]
fn a_host_can_supply_a_frame_and_recheck_window_coordinates_without_a_widget() {
    let mut view = page("<button id='target'></button>");
    let node = id(&view, "target");
    view.list = Arc::new(DisplayList {
        items: vec![hit(node, Rect::new(10., 20., 20., 10.))].into(),
        ..Default::default()
    });
    let frame = Frame::read(&view, 42, 7, 2.).expect("presented frame");
    assert!(Arc::ptr_eq(&frame.page.list, &view.list));
    let point = Some((node, [20., 25.]));
    assert_eq!(click_point(&view, node), point);
    assert_eq!(click_at(&view, node, [232., 63.]), point);
    view.blocked = true;
    assert!(click_at(&view, node, [232., 63.]).is_none());
    assert_eq!(element(&frame.geometry(), node).click, Some([20., 25.]));
    for width in [0., -1., f32::INFINITY, f32::NAN] {
        view.viewport[0] = width;
        assert!(Frame::read(&view, 42, 7, 2.).is_none());
    }
}

#[test]
fn host_glyphs_reach_the_saved_snapshot_without_a_window() -> std::io::Result<()> {
    use crate::timeline::{SnapshotFrame, Timeline, Visit, VisitKind};
    use verve_layout::FontKey;
    use verve_webview::screenshot::{GlyphMask, GlyphRaster};

    struct RedBlock;
    impl GlyphRaster for RedBlock {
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

    let view = page("<span style='color:#ff0000'>A</span>");
    let frame = Frame::read(&view, 7, 1, 1.).expect("presented frame");
    let snapshot = SnapshotFrame::new(frame, Arc::default(), Arc::default(), RedBlock);
    let dir = tempfile::tempdir()?;
    let store = Timeline::new(dir.path().into());
    let visit = Visit::new(1, 2, 7, VisitKind::Snapshot, "https://example.test/", "A");
    let saved = store.save_snapshot(visit, snapshot)?;
    let bytes = std::fs::read(store.snapshot_path(&saved)?)?;
    let (w, h, pixels) = verve_dom::canvas::decode_straight_rgba(&bytes, None).expect("PNG");
    assert_eq!((w, h), (400, 300));
    let (rgba, _) = pixels.as_chunks::<4>();
    let red = rgba.iter().filter(|&&p| p == [255, 0, 0, 255]);
    assert_eq!(red.count(), 12);
    Ok(())
}

#[test]
fn viewport_corners_reject_hidden_clicks_and_find_exposed_fragments() {
    let mut frame = page("<button id='small'></button><button id='edge'></button>");
    let small = id(&frame, "small");
    let edge = id(&frame, "edge");
    frame.list = Arc::new(DisplayList {
        items: vec![
            hit(small, Rect::new(0., 0., 2., 2.)),
            hit(edge, Rect::new(392., 0., 8., 8.)),
        ]
        .into(),
        ..Default::default()
    });
    frame.viewport_corners = [12.5, 20., 0., 0.];
    let geometry = capture(&frame, 42, 7, 2.).expect("geometry");
    assert_eq!(geometry.viewport_corners, frame.viewport_corners);
    let clipped = element(&geometry, small);
    assert_eq!((clipped.visible, clipped.click), (None, None));
    let scene = Scene::build(&frame, true);
    assert!(scene.point(small, None).is_none());
    assert!(scene.point(edge, Some([396., 4.])).is_none());
    let point = element(&geometry, edge)
        .click
        .expect("exposed corner of element");
    assert_eq!(scene.point(edge, Some(point)), Some((edge, point)));
    frame.viewport_corners = [0.; 4];
    let geometry = capture(&frame, 42, 7, 2.).expect("geometry");
    assert_eq!(element(&geometry, small).click, Some([1., 1.]));
}
