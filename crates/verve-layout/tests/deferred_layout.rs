//! Tests for ignoring non-generated pseudo-elements in incremental classification and deferring
//! `DisplayList` / `svg::drawings` construction during forced geometry updates.
#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use verve::Runtime;
use verve_dom::{BoxAnswer, BoxQuery, Changes, Document, Layout, Options, ScrollRequest};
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

#[test]
fn container_resize_and_mixed_updates_patch_in_place() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #flex { display: flex; width: 400px; }
            #pane { width: 120px; padding: 8px; box-sizing: border-box; background: rgb(10, 20, 30); }
            #main { flex: 1; padding: 4px; }
            #label { color: rgb(20, 30, 40); }
          </style>
          <div id="flex">
            <div id="pane"><div id="inner" style="height: 20px"></div></div>
            <div id="main"><p id="label">hello</p></div>
          </div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        // Resizing a plain container restyles its Taffy node in place without a full BoxTree rebuild.
        runtime
            .eval("const p = document.getElementById('pane'); p.style.width = '180px'; p.style.padding = '12px';")
            .expect("resize pane");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(!stats1.full, "container resize should patch: {stats1:?}");
        assert!(stats1.relayout_nodes > 0, "{stats1:?}");
        assert!(stats1.moved, "{stats1:?}");

        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh1.display_list().items);

        // Mixing paint, text holder and container restyle in one frame also patches in place.
        runtime
            .eval(
                "document.getElementById('pane').style.backgroundColor = 'rgb(200, 10, 10)';\
                 document.getElementById('inner').style.height = '44px';\
                 document.getElementById('label').textContent = 'updated text';",
            )
            .expect("mixed edit");
        let u2 = document.update();
        let stats2 = engine.update_with_stats(&u2.snapshot, &u2.changes);
        assert!(!stats2.full, "mixed update should patch: {stats2:?}");
        assert!(stats2.relayout_nodes > 0, "{stats2:?}");

        let mut fresh2 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh2.update(&u2.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh2.display_list().items);
    });
}

#[test]
fn removing_hidden_node_skips_full_layout() {
    on_page(|| {
        let html = r#"
          <div id="vis" style="width: 100px; height: 40px">visible</div>
          <div id="hid" style="display: none"><span id="child">secret</span></div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        runtime
            .eval("document.getElementById('child').remove();")
            .expect("remove hidden child");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(
            !stats1.full,
            "removing hidden child must not full-layout: {stats1:?}"
        );
        assert!(!stats1.changed, "{stats1:?}");
        assert_eq!(stats1.relayout_nodes, 0, "{stats1:?}");
    });
}

#[test]
fn deferred_geometry_queries_keep_located_lazy_and_update_after_scroll() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #scroller { width: 200px; height: 80px; overflow: auto; }
            #content { width: 260px; height: 300px; padding-top: 20px; }
            #wrap { display: contents; }
            #item { width: 100px; height: 30px; }
          </style>
          <div id="scroller">
            <div id="content">
              <div id="wrap"><div id="item">item</div></div>
              <p><span id="inline">hello inline world</span></p>
            </div>
          </div>
        "#;
        let (_runtime, document, mut engine) = setup(html);
        let (scroller, item, wrap, inline) = {
            let dom = document.dom();
            (
                dom.query(dom.document, "#scroller").unwrap(),
                dom.query(dom.document, "#item").unwrap(),
                dom.query(dom.document, "#wrap").unwrap(),
                dom.query(dom.document, "#inline").unwrap(),
            )
        };
        let u0 = document.update();
        engine.update_geometry(&u0.snapshot, &u0.changes);
        assert!(
            !engine.is_placed(),
            "update_geometry must not eagerly build located tables"
        );

        assert_eq!(engine.client_box(scroller).unwrap().height, 80.);
        assert_eq!(engine.offset_box(item).unwrap().rect.width, 100.);
        assert!(engine.scroll_extent(scroller).unwrap()[1] >= 300.);
        let item_before = engine.rect(item).unwrap();
        assert_eq!(item_before.y, 20.);
        assert!(
            !engine.is_placed(),
            "single-node reads on fresh layout must stay lazy"
        );

        // `display: contents` container unions its descendants' rects, and inline exposes fragments.
        assert_eq!(engine.bounding_rect(wrap), Some(item_before));
        assert!(!engine.inline_fragments(inline).unwrap().is_empty());

        // Scrolling invalidates `placed_fresh`; the next rect query reflects the scroll offset.
        engine.apply_scroll(&ScrollRequest::To {
            node: scroller,
            left: Some(0.),
            top: Some(50.),
        });
        let item_after = engine.rect(item).unwrap();
        assert_eq!(item_after.y, item_before.y - 50.);
        assert!(engine.is_placed());
    });
}

fn install_deferred_providers(document: &Document, engine: &Rc<RefCell<LayoutEngine>>) {
    let lp = Rc::clone(engine);
    document.set_layout_provider(Some(Box::new(move |update| {
        let mut eng = lp.borrow_mut();
        let stats = eng.update_geometry(&update.snapshot, &update.changes);
        if !stats.moved && !update.changes.is_empty() {
            let _ = eng.take_edits();
            return Layout {
                kept: true,
                ..Layout::default()
            };
        }
        Layout {
            scroll_offsets: eng.scroll_offsets().into_iter().collect(),
            deferred_tables: true,
            ..Layout::default()
        }
    })));
    let bq = Rc::clone(engine);
    document.set_box_query_provider(Some(Box::new(move |query| {
        let eng = bq.borrow();
        match query {
            BoxQuery::Client(n) => BoxAnswer::Rect(eng.client_box(n)),
            BoxQuery::Offset(n) => BoxAnswer::Offset(eng.offset_box(n)),
            BoxQuery::Rect(n) => BoxAnswer::Rect(eng.rect(n)),
            BoxQuery::BoundingRect(n) => BoxAnswer::Rect(eng.bounding_rect(n)),
            BoxQuery::Fragments(n) => BoxAnswer::Fragments(eng.inline_fragments(n)),
            BoxQuery::ScrollExtent(n) => BoxAnswer::Extent(eng.scroll_extent(n)),
            BoxQuery::Content(n) => BoxAnswer::Rect(eng.content_rect(n)),
        }
    })));
    let hit = Rc::clone(engine);
    document.set_hit_provider(Some(Box::new(move |x, y| {
        hit.borrow_mut().hit_test_mut(x, y)
    })));
}

#[test]
fn box_query_provider_answers_dom_queries_with_deferred_tables() {
    on_page(|| {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (400., 300.),
                ..Options::default()
            },
        )
        .expect("install");
        let engine = Rc::new(RefCell::new(LayoutEngine::new(Arc::new(HeadlessMeasurer))));
        install_deferred_providers(&document, &engine);

        runtime
            .eval(
                r#"
                document.body.style.margin = '0';
                document.body.innerHTML = `
                  <div id="sc" style="width: 150px; height: 60px; overflow: auto">
                    <div id="box" style="margin: 10px 0 0 12px; width: 120px; height: 200px">
                      <span id="sp">hello world</span>
                    </div>
                  </div>`;
                "#,
            )
            .expect("setup");

        let out = runtime
            .eval(
                r#"
                const sc = document.getElementById('sc');
                const box = document.getElementById('box');
                const r = box.getBoundingClientRect();
                JSON.stringify({
                    cw: sc.clientWidth,
                    ch: sc.clientHeight,
                    sh: sc.scrollHeight,
                    ol: box.offsetLeft,
                    ow: box.offsetWidth,
                    rx: r.x,
                    ry: r.y,
                    rw: r.width,
                });
                "#,
            )
            .expect("read geometry");
        assert_eq!(
            out.as_string().unwrap().to_std_string_escaped(),
            r#"{"cw":150,"ch":60,"sh":210,"ol":12,"ow":120,"rx":12,"ry":10,"rw":120}"#
        );
        assert!(
            !engine.borrow().is_placed(),
            "JS geometry & single-box rect queries must not force located table construction"
        );

        let extra = runtime
            .eval(
                r#"
                const sp = document.getElementById('sp');
                const frags = sp.getClientRects().length;
                const stack = document.elementsFromPoint(20, 20).map(e => e.id || e.tagName.toLowerCase());
                JSON.stringify({ frags, hasBox: stack.includes('box'), hasSc: stack.includes('sc') });
                "#,
            )
            .expect("read fragments and elementsFromPoint");
        assert_eq!(
            extra.as_string().unwrap().to_std_string_escaped(),
            r#"{"frags":1,"hasBox":true,"hasSc":true}"#
        );
        let box_id = {
            let dom = document.dom();
            dom.query(dom.document, "#box").unwrap()
        };
        assert_eq!(document.rect(box_id).unwrap().width, 120.);
    });
}

#[test]
fn hidden_unidentified_svg_and_pseudo_edits_skip_full_layout() {
    on_page(|| {
        let html = r##"
          <style>
            body { margin: 0; }
            #hid { display: none; }
            #hid .icon::before { content: "x"; display: block; height: 8px; }
          </style>
          <div id="vis" style="width: 120px; height: 30px">visible</div>
          <svg id="use-host" width="16" height="16"><use href="#ic"/></svg>
          <div id="sprite" style="display: none"><svg><symbol id="ic" viewBox="0 0 10 10"><path d="M0 0h10v10z" fill="red"/></symbol></svg></div>
          <div id="hid"></div>
        "##;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        // Appending plain un-identified `<svg>` icons and hidden elements with `::before`
        // inside a `display: none` container must skip relayout completely.
        runtime
            .eval(
                r#"
                const hid = document.getElementById('hid');
                const btn = document.createElement('div');
                btn.className = 'icon';
                btn.innerHTML = '<svg width="16" height="16"><path d="M1 1h8v8z"/></svg>';
                hid.appendChild(btn);
                "#,
            )
            .expect("append hidden icon");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(!stats1.full, "hidden icon + pseudo must skip: {stats1:?}");
        assert_eq!(stats1.relayout_nodes, 0, "{stats1:?}");
        assert!(!stats1.changed, "{stats1:?}");

        // Modifying a path inside a hidden `<symbol id="ic">` still invalidates visible `<use>`.
        runtime
            .eval("document.querySelector('#ic path').setAttribute('fill', 'blue');")
            .expect("edit sprite path");
        let u2 = document.update();
        let stats2 = engine.update_with_stats(&u2.snapshot, &u2.changes);
        assert!(
            stats2.full,
            "referenced hidden symbol must update: {stats2:?}"
        );
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&u2.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh.display_list().items);
    });
}

#[test]
fn svg_descendant_restyle_repaints_drawing_without_full_rebuild() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #r { fill: rgb(255, 0, 0); }
            body.dark #r { fill: rgb(0, 128, 255); }
          </style>
          <div id="box" style="width: 100px; height: 20px">label</div>
          <svg id="svg" width="40" height="40" viewBox="0 0 40 40">
            <rect id="r" x="2" y="2" width="20" height="20"/>
          </svg>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        // Eager update: restyling an SVG child repaints the drawing without rebuilding BoxTree.
        runtime
            .eval("document.body.classList.add('dark');")
            .expect("add dark");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(
            !stats1.full,
            "svg child restyle must not full rebuild: {stats1:?}"
        );
        assert_eq!(stats1.relayout_nodes, 0, "{stats1:?}");
        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh1.display_list().items);

        // Deferred geometry update followed by ensure_display_list must also refresh drawings.
        runtime
            .eval("document.body.classList.remove('dark');")
            .expect("remove dark");
        let u2 = document.update();
        let stats2 = engine.update_geometry(&u2.snapshot, &u2.changes);
        assert!(!stats2.full, "deferred svg child restyle: {stats2:?}");
        assert!(!engine.has_drawings(), "drawings must be invalidated");
        let list2 = engine.ensure_display_list();
        let mut fresh2 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh2.update(&u2.snapshot, &Changes::default());
        assert_eq!(list2.items, fresh2.display_list().items);
    });
}

#[test]
fn float_in_isolated_bfc_keeps_sibling_flex_edits_incremental() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #app { display: flex; width: 500px; }
            #sidebar { width: 140px; }
            #editor { flex: 1; }
            .fl { float: left; width: 40px; height: 40px; background: rgb(10, 20, 30); }
          </style>
          <div id="app">
            <div id="sidebar"><p id="status">ready</p></div>
            <div id="editor"><div class="fl"></div><div id="body">note text</div></div>
          </div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        runtime
            .eval("document.getElementById('status').textContent = 'updated status';")
            .expect("edit sidebar");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(
            !stats1.full,
            "sibling flex edit with float elsewhere must stay incremental: {stats1:?}"
        );
        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh1.display_list().items);
    });
}
