//! Tests for ignoring non-generated pseudo-elements in incremental classification and deferring
//! `DisplayList` / `svg::drawings` construction during forced geometry updates.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use verve::Runtime;
use verve_dom::{Changes, Document, Options};
use verve_layout::{HeadlessMeasurer, LayoutEngine};

mod common;
use common::on_page;

fn setup(html: &str) -> (Runtime, Document, LayoutEngine) {
    let mut runtime = Runtime::new();
    let document = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (600., 400.),
            ..Options::default()
        },
    )
    .expect("document installs");
    let script = format!("document.body.innerHTML = {html:?};");
    runtime.eval(&script).expect("html parses");
    let engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    (runtime, document, engine)
}

#[test]
fn non_generated_pseudo_changes_do_not_force_relayout() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; --sel: rgba(0, 128, 255, 0.3); --bg: rgb(240, 240, 240); }
            body.alt { --sel: rgba(255, 128, 0, 0.3); }
            ::selection { background-color: var(--sel); }
            #box { width: 100px; height: 40px; background-color: var(--bg); }
            #box.hot { background-color: rgb(255, 0, 0); }
            #box.tag::before { content: "hi"; display: block; height: 10px; }
          </style>
          <div id="box">hello</div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let first = document.update();
        engine.update(&first.snapshot, &first.changes);

        // Changing a custom property only consumed by ::selection must skip relayout.
        runtime
            .eval("document.body.classList.add('alt')")
            .expect("toggle alt");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert_eq!(
            stats1.relayout_nodes, 0,
            "selection-only change: {stats1:?}"
        );
        assert!(!stats1.moved, "{stats1:?}");

        // Toggling a paint-only property alongside ::selection must repaint without relayout.
        runtime
            .eval("document.getElementById('box').classList.add('hot'); document.body.classList.remove('alt');")
            .expect("toggle hot");
        let u2 = document.update();
        let stats2 = engine.update_with_stats(&u2.snapshot, &u2.changes);
        assert_eq!(stats2.relayout_nodes, 0, "paint-only change: {stats2:?}");
        assert!(!stats2.moved, "{stats2:?}");

        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&u2.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh.display_list().items);

        // Adding an actual generated ::before box still forces relayout.
        runtime
            .eval("document.getElementById('box').classList.add('tag')")
            .expect("add ::before");
        let u3 = document.update();
        let stats3 = engine.update_with_stats(&u3.snapshot, &u3.changes);
        assert!(
            stats3.relayout_nodes > 0,
            "generated ::before must relayout: {stats3:?}"
        );
    });
}

#[test]
fn update_geometry_defers_display_list_and_svg_drawings_until_requested() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #box { width: 120px; height: 50px; background: rgb(10, 20, 30); }
            #box.alt { background: rgb(30, 20, 10); }
            #wrap { margin-top: 10px; margin-left: 20px; }
          </style>
          <div id="box">text</div>
          <div id="wrap">
            <svg id="svg" width="80" height="40" viewBox="0 0 80 40">
              <rect id="r" x="5" y="6" width="30" height="20" fill="red"/>
            </svg>
          </div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let box_id = {
            let dom = document.dom();
            dom.query(dom.document, "#box").unwrap()
        };
        let rect_id = {
            let dom = document.dom();
            dom.query(dom.document, "#r").unwrap()
        };

        let u0 = document.update();
        engine.update_geometry(&u0.snapshot, &u0.changes);
        assert!(
            !engine.has_display_list(),
            "display list should stay deferred"
        );
        assert!(!engine.has_drawings(), "svg drawings should stay deferred");
        assert_eq!(engine.client_box(box_id).unwrap().width, 120.);
        assert_eq!(engine.client_box(box_id).unwrap().height, 50.);

        // Asking for an inner SVG element materializes drawings on demand, not the display list.
        let svg_box = engine.svg_box(rect_id);
        assert!(engine.has_drawings(), "svg_box should materialize drawings");
        assert!(
            !engine.has_display_list(),
            "svg_box must not build display list"
        );
        let bbox = svg_box.bbox.expect("rect has bbox");
        let client = svg_box.client.expect("rect has client rect");
        assert_eq!(
            (bbox.x, bbox.y, bbox.width, bbox.height),
            (5., 6., 30., 20.)
        );
        assert_eq!(
            (client.x, client.y, client.width, client.height),
            (25., 66., 30., 20.)
        );

        // Materializing the display list produces the exact same items as an eager update.
        let list = engine.ensure_display_list();
        assert!(engine.has_display_list());
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&u0.snapshot, &Changes::default());
        assert_eq!(list.items, fresh.display_list().items);

        // Deferred paint-only updates accumulate until ensure_display_list flushes them.
        runtime
            .eval("document.getElementById('box').classList.add('alt')")
            .expect("paint change");
        let u1 = document.update();
        let stats1 = engine.update_geometry(&u1.snapshot, &u1.changes);
        assert_eq!(stats1.relayout_nodes, 0, "{stats1:?}");
        assert!(
            !engine.has_display_list(),
            "pending paint defers repaint_chunks"
        );

        let list1 = engine.ensure_display_list();
        assert!(engine.has_display_list());
        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(list1.items, fresh1.display_list().items);
    });
}

#[test]
fn svg_cache_preserves_geometry_across_temporary_hide() {
    on_page(|| {
        let html = r#"
          <style>body { margin: 0; } #wrap { margin: 10px 0 0 20px; }</style>
          <div id="wrap">
            <svg width="80" height="40" viewBox="0 0 80 40">
              <rect id="r" x="5" y="6" width="30" height="20" fill="red"/>
            </svg>
          </div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let rect_id = {
            let dom = document.dom();
            dom.query(dom.document, "#r").unwrap()
        };
        let u0 = document.update();
        engine.update_geometry(&u0.snapshot, &u0.changes);
        let first = engine.svg_box(rect_id);
        assert!(first.bbox.is_some() && first.client.is_some());

        runtime
            .eval("document.getElementById('wrap').style.display = 'none'")
            .expect("hide svg");
        let u1 = document.update();
        engine.update_geometry(&u1.snapshot, &u1.changes);
        let _ = engine.ensure_display_list();

        runtime
            .eval("document.getElementById('wrap').style.display = ''")
            .expect("show svg");
        let u2 = document.update();
        engine.update_geometry(&u2.snapshot, &u2.changes);
        assert!(!engine.has_drawings());
        assert_eq!(engine.svg_box(rect_id), first);
    });
}
