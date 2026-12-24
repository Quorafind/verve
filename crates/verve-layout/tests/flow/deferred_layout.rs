//! Tests for ignoring non-generated pseudo-elements in incremental classification and deferring
//! `DisplayList` / `svg::drawings` construction during forced geometry updates.
#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use verve::Runtime;
use verve_dom::{BoxAnswer, BoxQuery, Changes, Document, Layout, Options, Rect, ScrollRequest};
use verve_layout::{Affine2D, HeadlessMeasurer, LayoutEngine, PaintItem};

use crate::common::on_page;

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
            BoxQuery::ResolvedStyle(n) => BoxAnswer::ResolvedStyle(eng.resolved_layout(n)),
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

#[test]
fn scrolled_transform_and_filter_use_viewport_origin_and_survive_culling() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; height: 1600px; position: relative; }
            #scaled {
              position: absolute;
              left: 0; top: 600px; width: 100px; height: 100px;
              background: rgb(20, 180, 90);
              transform: scale(1.5);
              transform-origin: center center;
            }
            #filtered {
              position: absolute;
              left: 200px; top: 700px; width: 120px; height: 60px;
              background: rgb(40, 80, 220);
              filter: blur(2px);
            }
          </style>
          <div id="scaled"></div>
          <div id="filtered"></div>
        "#;
        let (_runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        let (scaled_id, filtered_id) = {
            let dom = document.dom();
            (
                dom.query(dom.document, "#scaled").unwrap(),
                dom.query(dom.document, "#filtered").unwrap(),
            )
        };
        let list = engine.display_list();
        let scroller = list.root.expect("page has root scroll container");
        let window = Rect::new(0., 0., 600., 400.);
        let scroll_y = 500.;
        let placed = list.placed_within(&|n| (n == scroller).then_some([0., scroll_y]), window);

        // `#scaled` starts at doc y=600 -> window y=100 (center (50, 150)).
        // Its scale(1.5) transform must anchor around window (50, 150), not doc (50, 650).
        let scaled = placed
            .iter()
            .find(|p| matches!(p.item, PaintItem::Box(b) if b.node == scaled_id))
            .expect("scrolled transformed box must not be culled");
        let m = scaled.transform.expect("transform present");
        let mapped_center = Affine2D { m }.map_point(50., 150.);
        assert!(
            (mapped_center[0] - 50.).abs() < 0.5 && (mapped_center[1] - 150.).abs() < 0.5,
            "transform fixed point should be window center (50, 150), got {mapped_center:?}"
        );

        // `#filtered` starts at doc y=700 -> window y=200; filter bounds must subtract scroll_y.
        let filtered = placed
            .iter()
            .find(|p| matches!(p.item, PaintItem::Box(b) if b.node == filtered_id))
            .expect("scrolled filtered box must be visible");
        let (f_bounds, _) = filtered.filter.expect("filter present");
        assert!(
            (f_bounds.y - 200.).abs() < 1.0,
            "filter bounds y should be in window space (~200), got {f_bounds:?}"
        );
    });
}

#[test]
fn svg_drawing_cache_reuses_key_across_transform_and_layout_and_invalidates_accurately() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; color: rgb(200, 40, 40); }
            #sib { width: 100px; height: 20px; }
            #wrap { display: inline-block; }
          </style>
          <div id="sib">a</div>
          <div id="wrap">
            <svg id="map" width="120" height="80" viewBox="0 0 120 80">
              <rect id="r" x="0" y="0" width="60" height="40" fill="currentColor"/>
            </svg>
          </div>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);
        assert_eq!(engine.display_list().vectors.len(), 1);
        let initial_key = engine.display_list().vectors[0].key;
        let initial_src =
            String::from_utf8_lossy(&engine.display_list().vectors[0].source).into_owned();
        assert!(
            initial_src.contains(r#"width="120""#) && initial_src.contains(r#"height="80""#),
            "unexpected initial svg markup: {initial_src}"
        );

        // Scaling the `<svg>` via CSS transform must keep paint_rect size (120x80) and reuse key.
        runtime
            .eval("document.getElementById('map').style.transform = 'scale(4)';")
            .expect("scale svg");
        let u1 = document.update();
        engine.update(&u1.snapshot, &u1.changes);
        assert_eq!(engine.display_list().vectors.len(), 1);
        assert_eq!(engine.display_list().vectors[0].key, initial_key);
        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(engine.display_list().vectors, fresh1.display_list().vectors);

        // Relayout of an unrelated sibling must keep reusing the cached SVG drawing key.
        runtime
            .eval("document.getElementById('sib').style.height = '60px';")
            .expect("resize sibling");
        let u2 = document.update();
        engine.update(&u2.snapshot, &u2.changes);
        assert_eq!(engine.display_list().vectors[0].key, initial_key);

        // Changing inherited `color` on an ancestor must invalidate the cached SVG drawing.
        runtime
            .eval("document.body.style.color = 'rgb(20, 140, 220)';")
            .expect("change color");
        let u3 = document.update();
        engine.update(&u3.snapshot, &u3.changes);
        assert_ne!(engine.display_list().vectors[0].key, initial_key);
        let mut fresh3 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh3.update(&u3.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh3.display_list().items);
        assert_eq!(engine.display_list().vectors, fresh3.display_list().vectors);
    });
}

#[test]
fn clip_path_paints_incrementally_and_canvas_frame_uses_in_place_fast_path() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #glitch {
              width: 120px; height: 80px;
              background: rgb(220, 60, 60);
              clip-path: inset(0px 0px 0px 0px);
            }
          </style>
          <div id="glitch"></div>
          <canvas id="c" width="64" height="64"></canvas>
        "#;
        let (mut runtime, document, mut engine) = setup(html);
        runtime
            .eval(
                "const ctx = document.getElementById('c').getContext('2d'); \
                 ctx.fillStyle = '#ff0000'; ctx.fillRect(0, 0, 64, 64);",
            )
            .expect("draw canvas frame 1");
        document.commit_canvases();
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);

        let canvas_id = {
            let dom = document.dom();
            dom.query(dom.document, "#c").unwrap()
        };
        let canvas_image_key = |items: &verve_layout::PaintItems| {
            items.iter().find_map(|item| match item {
                PaintItem::Image { node, image, .. } if *node == canvas_id => Some(*image),
                _ => None,
            })
        };
        let key0 = canvas_image_key(&engine.display_list().items).expect("canvas painted");

        // Animating `clip-path` must take the paint-only path without relayout.
        runtime
            .eval("document.getElementById('glitch').style.clipPath = 'inset(10px 0px 20px 0px)';")
            .expect("update clip-path");
        let u1 = document.update();
        let stats1 = engine.update_with_stats(&u1.snapshot, &u1.changes);
        assert!(
            !stats1.full,
            "clip-path must not trigger full rebuild: {stats1:?}"
        );
        assert_eq!(
            stats1.relayout_nodes, 0,
            "clip-path must not relayout: {stats1:?}"
        );
        let mut fresh1 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh1.update(&u1.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh1.display_list().items);

        // Redrawing `<canvas>` at the same size must use the in-place canvas repaint fast path.
        runtime
            .eval("ctx.fillStyle = '#00ff00'; ctx.fillRect(0, 0, 64, 64);")
            .expect("draw canvas frame 2");
        document.commit_canvases();
        let u2 = document.update();
        let stats2 = engine.update_with_stats(&u2.snapshot, &u2.changes);
        assert!(
            !stats2.full,
            "canvas frame must not full rebuild: {stats2:?}"
        );
        assert_eq!(
            stats2.relayout_nodes, 0,
            "canvas frame must not relayout: {stats2:?}"
        );
        assert_eq!(
            stats2.rebuilt_chunks, 1,
            "canvas frame should touch one chunk: {stats2:?}"
        );
        let key2 = canvas_image_key(&engine.display_list().items).expect("canvas still painted");
        assert_ne!(key2, key0, "canvas image key generation must advance");
        let mut fresh2 = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh2.update(&u2.snapshot, &Changes::default());
        assert_eq!(engine.display_list().items, fresh2.display_list().items);
    });
}

#[test]
fn flex_button_collapses_whitespace_and_auto_margin_does_not_double_center() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #hdr { display: flex; justify-content: center; width: 600px; height: 60px; }
            #c { width: 400px; margin-left: auto; margin-right: auto; display: flex; align-items: center; }
            #b { display: flex; align-items: center; gap: 4px; padding: 8px; border: 0; }
          </style>
          <header id="hdr">
            <div id="c">
              <button id="b" type="button">
                		<svg width="16" height="16"></svg>
                		<svg width="16" height="16"></svg>
                	</button>
            </div>
          </header>
        "#;
        let (_runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);
        let (c_id, b_id) = {
            let dom = document.dom();
            (
                dom.query(dom.document, "#c").unwrap(),
                dom.query(dom.document, "#b").unwrap(),
            )
        };
        let c_rect = engine.rect(c_id).expect("#c rect");
        let b_rect = engine.rect(b_id).expect("#b rect");
        assert!(
            (c_rect.x - 100.).abs() < 0.5,
            "auto margins inside justify-content:center must not double-shift: {c_rect:?}"
        );
        assert!(
            (b_rect.width - 52.).abs() < 1.0 && (b_rect.height - 32.).abs() < 1.0,
            "button whitespace must collapse rather than inflate flex items: {b_rect:?}"
        );
    });
}

#[test]
fn flex_column_in_block_honors_aspect_ratio_from_stretched_width() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #wrap { width: 220px; }
            #phone {
              display: flex;
              flex-direction: column;
              box-sizing: border-box;
              border: 2px solid #444;
              aspect-ratio: 1/2;
            }
            #top { height: 30px; flex-shrink: 0; }
            #content { flex: 1 1 0%; }
          </style>
          <div id="wrap">
            <div id="phone">
              <div id="top"></div>
              <div id="content"></div>
            </div>
          </div>
        "#;
        let (_runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);
        let (phone_id, content_id) = {
            let dom = document.dom();
            (
                dom.query(dom.document, "#phone").unwrap(),
                dom.query(dom.document, "#content").unwrap(),
            )
        };
        let phone = engine.rect(phone_id).expect("#phone rect");
        let content = engine.rect(content_id).expect("#content rect");
        assert!(
            (phone.width - 220.).abs() < 0.5 && (phone.height - 440.).abs() < 0.5,
            "aspect-ratio 1/2 on stretched flex column must resolve 220x440, got {phone:?}"
        );
        assert!(
            (content.height - 406.).abs() < 1.0,
            "flex: 1 body inside aspect-ratio phone must fill remaining 406px, got {content:?}"
        );
    });
}

#[test]
fn sticky_scrolls_tracks_enclosing_scroller_and_overflow_clip_does_not_trap_sticky() {
    on_page(|| {
        let html = r#"
          <style>
            body { margin: 0; }
            #wrap { height: 2000px; overflow-x: clip; }
            #pin { position: sticky; top: 0; height: 400px; background: rgb(30, 60, 120); }
          </style>
          <div id="wrap">
            <div id="pin"></div>
          </div>
        "#;
        let (_runtime, document, mut engine) = setup(html);
        let u0 = document.update();
        engine.update(&u0.snapshot, &u0.changes);
        let list = engine.display_list();
        let root = list.root.expect("page scrolls");
        assert!(
            list.items.iter().any(|item| matches!(
                item,
                verve_layout::PaintItem::PushSticky(s) if s.scroller == root
            )),
            "sticky inside overflow-x:clip must attach dynamically to root scroller"
        );
        assert!(
            !list.sticky_scrolls.contains(&root),
            "dynamic root sticky must not block predictive root scrolling: {:?}",
            list.sticky_scrolls
        );
        let pin_id = {
            let dom = document.dom();
            dom.query(dom.document, "#pin").unwrap()
        };
        let moved = engine.apply_scroll_deferred(&ScrollRequest::To {
            node: root,
            left: None,
            top: Some(500.),
        });
        assert_eq!(moved, vec![(root, [0., 500.])]);
        let pin_rect = engine.rect(pin_id).expect("#pin rect");
        assert!(
            pin_rect.y.abs() < 0.5,
            "sticky child inside overflow-x:clip must stay pinned at y=0, got {pin_rect:?}"
        );
        let list2 = engine.ensure_display_list();
        assert_eq!(list2.scrolls.get(&root), Some(&[0., 500.]));
        assert!(!list2.sticky_scrolls.contains(&root));

        // A sticky element inside a nested scroll container stays static and flags its scroller.
        let nested_html = r#"
          <style>
            body { margin: 0; }
            #box { height: 200px; overflow-y: auto; }
            #inner { height: 1000px; }
            #pin { position: sticky; top: 0; height: 40px; background: rgb(30, 60, 120); }
          </style>
          <div id="box"><div id="inner"><div id="pin"></div></div></div>
        "#;
        let (_rt2, doc2, mut eng2) = setup(nested_html);
        let u = doc2.update();
        eng2.update(&u.snapshot, &u.changes);
        let box_id = {
            let dom = doc2.dom();
            dom.query(dom.document, "#box").unwrap()
        };
        assert!(
            eng2.display_list().sticky_scrolls.contains(&box_id),
            "nested-scroller static sticky must still flag its enclosing scroller"
        );
    });
}
