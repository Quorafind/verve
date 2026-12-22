//! Subtree incremental layout (`Step::Subtree`) equivalence, safety fallback, and microbenchmark
//! tests.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Instant;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

use crate::common::on_page;

fn engine() -> LayoutEngine {
    LayoutEngine::new(Arc::new(HeadlessMeasurer))
}

fn sorted_rects(engine: &LayoutEngine) -> Vec<(NodeId, Rect)> {
    let mut rects: Vec<_> = engine.rects().collect();
    rects.sort_by_key(|(node, _)| *node);
    rects
}

struct Kept {
    runtime: Runtime,
    document: Document,
    engine: LayoutEngine,
    from_scratch: usize,
}

impl Kept {
    fn of(page: &str) -> Self {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (800., 600.),
                ..Options::default()
            },
        )
        .expect("the document installs");
        let html = serde_json::to_string(page).unwrap();
        runtime
            .eval(&format!("document.body.innerHTML = {html};"))
            .expect("the page is set");
        let mut engine = engine();
        let update = document.update();
        engine.update(&update.snapshot, &update.changes);
        Self {
            runtime,
            document,
            engine,
            from_scratch: 0,
        }
    }

    fn edit(&mut self, script: &str) -> UpdateStats {
        let wrapped = format!("{{ {script} }}");
        if let Err(error) = self.runtime.eval(&wrapped) {
            panic!("script failed: {error}\n{script}");
        }
        let update = self.document.update();
        let stats = self
            .engine
            .update_with_stats(&update.snapshot, &update.changes);
        let mut fresh = engine();
        self.from_scratch = fresh
            .update_with_stats(&update.snapshot, &Changes::default())
            .relayout_nodes;
        let (a, b) = (self.engine.display_list(), fresh.display_list());
        assert_eq!(a.items, b.items, "display lists differ\nscript: {script}");
        assert_eq!(a.scrolls, b.scrolls, "scrolls differ\nscript: {script}");
        assert_eq!(
            sorted_rects(&self.engine),
            sorted_rects(&fresh),
            "box rects differ\nscript: {script}"
        );
        let sorted_frags = |eng: &LayoutEngine| {
            let mut all: Vec<_> = eng.fragments().collect();
            all.sort_by_key(|(node, _)| *node);
            all
        };
        assert_eq!(
            sorted_frags(&self.engine),
            sorted_frags(&fresh),
            "fragments differ\nscript: {script}"
        );
        for &(x, y) in &[(40., 40.), (260., 120.), (650., 200.), (100., 500.)] {
            assert_eq!(
                a.hit_test(x, y, &|_| None),
                b.hit_test(x, y, &|_| None),
                "hit_test({x}, {y}) differs\nscript: {script}"
            );
        }
        stats
    }
}

fn multi_panel_page(side_rows: usize, panel_rows: usize) -> String {
    let mut html = String::from(
        r##"<style>
        html, body { margin: 0; font: 14px sans-serif; }
        .shell { display: flex; width: 800px; }
        .col { width: 220px; }
        .card { height: 22px; padding: 2px 6px; border-bottom: 1px solid #ddd; }
        #panel {
            position: relative;
            width: 340px;
            height: 260px;
            overflow: auto;
            border: 1px solid #888;
        }
        .row { padding: 4px 8px; border-bottom: 1px solid #eee; }
        .badge { display: inline-block; width: 16px; height: 14px; background: #36c; }
        .tag::before { content: "["; }
        .tag::after { content: "]"; }
        .pin { position: absolute; right: 4px; top: 4px; width: 12px; height: 12px; background: #c33; }
        </style><div class="shell"><div id="before" class="col">"##,
    );
    for i in 0..side_rows {
        html.push_str(&format!("<div class='card'>Left {i}</div>"));
    }
    html.push_str("</div><div id='panel'>");
    for i in 0..panel_rows {
        html.push_str(&format!(
            "<div class='row' id='r{i}'><span class='badge'></span> <span class='tag'>Row {i}</span></div>"
        ));
    }
    html.push_str("</div><div id='after' class='col'>");
    for i in 0..side_rows {
        html.push_str(&format!(
            "<div class='card'><span class='badge'></span> Right {i}</div>"
        ));
    }
    html.push_str("</div></div>");
    html
}

#[test]
fn fixed_clipping_panel_edits_take_subtree_path_and_match_full_layout() {
    on_page(|| {
        let mut page = Kept::of(&multi_panel_page(40, 10));

        // 1. Append a complex row with atomic inline, pseudo-elements, and contained abs child.
        let s1 = page.edit(
            r#"
            const p = document.getElementById('panel');
            const d = document.createElement('div');
            d.className = 'row';
            d.innerHTML = "<span class='badge'></span> <span class='tag'>Appended</span><div class='pin'></div>";
            p.appendChild(d);
            "#,
        );
        assert!(
            !s1.full,
            "append inside isolated panel must not rebuild full tree: {s1:?}"
        );
        assert!(
            s1.relayout_nodes * 3 < page.from_scratch,
            "expected subtree relayout << full ({} vs {})",
            s1.relayout_nodes,
            page.from_scratch
        );
        assert!(
            s1.reused_chunks > 0,
            "sibling chunks should be reused: {s1:?}"
        );

        // 2. Remove multiple rows (delta < 0 shifts suffix sibling indices down).
        let s2 = page.edit(
            r#"
            for (const id of ['r0', 'r1', 'r2']) {
                document.getElementById(id).remove();
            }
            "#,
        );
        assert!(
            !s2.full,
            "removals inside isolated panel must take subtree path: {s2:?}"
        );
        assert!(s2.relayout_nodes * 3 < page.from_scratch);

        // 3. Toggle display: none <-> block on a row inside the panel.
        let s3 = page.edit("document.getElementById('r4').style.display = 'none';");
        assert!(
            !s3.full,
            "display:none inside isolated panel must take subtree path: {s3:?}"
        );
        let s4 = page.edit("document.getElementById('r4').style.display = 'block';");
        assert!(
            !s4.full,
            "display:block restore inside isolated panel must take subtree path: {s4:?}"
        );

        // 4. Empty the panel into direct inline text, then restore block rows.
        let s5 = page.edit("document.getElementById('panel').textContent = 'Empty state';");
        assert!(
            !s5.full,
            "panel switching to direct inline holder must take subtree path: {s5:?}"
        );
        let s6 = page.edit(
            r#"
            const p = document.getElementById('panel');
            p.textContent = '';
            for (let i = 0; i < 6; i++) {
                const d = document.createElement('div');
                d.className = 'row';
                d.textContent = 'Restored ' + i;
                p.appendChild(d);
            }
            "#,
        );
        assert!(
            !s6.full,
            "panel switching back to block children must take subtree path: {s6:?}"
        );

        // 5. Scroll the panel and verify suffix siblings still edit cleanly afterwards.
        let _ = page.edit("document.getElementById('panel').scrollTop = 30;");
        let s7 = page.edit("document.querySelector('#after .card').style.background = '#fee';");
        assert!(
            !s7.full,
            "suffix sibling paint-only update must still work: {s7:?}"
        );
    });
}

#[test]
fn contain_layout_size_and_strict_containers_take_subtree_path() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>
            html, body { margin: 0; font: 14px sans-serif; }
            .other { height: 20px; }
            #c1 { contain: layout size; width: 200px; height: 120px; }
            #c2 { contain: strict; width: 200px; height: 120px; }
            </style>
            <div class="other">top</div>
            <div id="c1"><div>a</div></div>
            <div id="c2"><div>b</div></div>
            <div class="other">bottom</div>"##,
        );
        let s1 = page.edit(
            "const d = document.createElement('div'); d.textContent = 'x'; document.getElementById('c1').appendChild(d);",
        );
        assert!(
            !s1.full,
            "contain: layout size should take subtree path: {s1:?}"
        );

        let s2 = page.edit(
            "const d = document.createElement('div'); d.textContent = 'y'; document.getElementById('c2').appendChild(d);",
        );
        assert!(!s2.full, "contain: strict should take subtree path: {s2:?}");
    });
}

#[test]
fn unsafe_boundaries_fall_back_conservatively_to_full_layout() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>
            html, body { margin: 0; font: 14px sans-serif; }
            #auto_h { width: 200px; overflow: hidden; }
            #visible_ov { width: 200px; height: 100px; overflow: visible; }
            #static_clip { width: 200px; height: 100px; overflow: hidden; }
            #pos_clip { position: relative; width: 200px; height: 100px; overflow: hidden; }
            </style>
            <div id="auto_h"><div>a</div></div>
            <div id="visible_ov"><div>b</div></div>
            <div id="static_clip"><div id="sc1">c</div></div>
            <div id="pos_clip"><div id="pc1">d</div></div>
            <div id="outside">out</div>"##,
        );

        // 1. Height: auto + overflow: hidden is NOT size-isolated -> Step::Full.
        let s1 = page.edit(
            "const d = document.createElement('div'); d.textContent = 'n'; document.getElementById('auto_h').appendChild(d);",
        );
        assert!(s1.full, "height:auto must fall back to full: {s1:?}");

        // 2. Fixed size + overflow: visible is NOT clip-isolated -> Step::Full.
        let s2 = page.edit(
            "const d = document.createElement('div'); d.textContent = 'n'; document.getElementById('visible_ov').appendChild(d);",
        );
        assert!(s2.full, "overflow:visible must fall back to full: {s2:?}");

        // 3. Absolute child inside non-positioned clipping container escapes CB -> Step::Full.
        let s3 = page.edit(
            "const d = document.createElement('div'); d.style.cssText = 'position:absolute;top:0;left:0;width:10px;height:10px'; document.getElementById('static_clip').appendChild(d);",
        );
        assert!(
            s3.full,
            "escaping position:absolute must fall back to full: {s3:?}"
        );

        // 4. Fixed child inside position:relative (no transform/contain) escapes CB -> Step::Full.
        let s4 = page.edit(
            "const d = document.createElement('div'); d.style.cssText = 'position:fixed;top:0;left:0;width:10px;height:10px'; document.getElementById('pos_clip').appendChild(d);",
        );
        assert!(
            s4.full,
            "escaping position:fixed must fall back to full: {s4:?}"
        );

        // 5. Float inside isolated container falls back conservatively -> Step::Full.
        let s5 = page.edit(
            "const d = document.createElement('div'); d.style.cssText = 'float:left;width:20px;height:20px'; document.getElementById('pos_clip').appendChild(d);",
        );
        assert!(
            s5.full,
            "float inside subtree must fall back to full: {s5:?}"
        );

        // Remove the float so subsequent checks start float-free.
        let _ = page.edit("document.getElementById('pos_clip').lastElementChild.remove();");

        // 6. Cross-boundary move from outside into isolated container -> Step::Full.
        let s6 = page.edit(
            "document.getElementById('pos_clip').appendChild(document.getElementById('outside'));",
        );
        assert!(
            s6.full,
            "cross-boundary node move must fall back to full: {s6:?}"
        );

        // 7. Root font-size change alongside subtree edit -> Step::Full.
        let s7 = page.edit(
            "document.documentElement.style.fontSize = '18px'; const d = document.createElement('div'); d.textContent = 'r'; document.getElementById('pos_clip').appendChild(d);",
        );
        assert!(
            s7.full,
            "root font-size change must fall back to full: {s7:?}"
        );
    });
}

#[test]
fn repeated_subtree_churn_keeps_geometry_and_slots_exact() {
    on_page(|| {
        let mut page = Kept::of(&multi_panel_page(25, 8));
        for step in 0..40 {
            let script = match step % 4 {
                0 => format!(
                    "const p = document.getElementById('panel'); const d = document.createElement('div'); d.className = 'row'; d.innerHTML = \"<span class='badge'></span> item {step}\"; p.appendChild(d);"
                ),
                1 => "const p = document.getElementById('panel'); if (p.firstElementChild) p.firstElementChild.remove();".to_owned(),
                2 => format!(
                    "const p = document.getElementById('panel'); const d = document.createElement('div'); d.className = 'row'; d.textContent = 'front {step}'; p.insertBefore(d, p.firstChild);"
                ),
                _ => "const p = document.getElementById('panel'); if (p.children.length > 2) p.appendChild(p.children[1]);".to_owned(),
            };
            let stats = page.edit(&script);
            assert!(
                !stats.full,
                "step {step} should stay on Step::Subtree: {stats:?}"
            );
        }
    });
}

/// Release microbenchmark comparing `Step::Subtree` against a full from-scratch layout on a
/// 2000-node multi-panel page when mutating a fixed-size scrollable panel, plus `hit_test`
/// latency. Run with:
/// `cargo test --release -p verve-layout --test incremental_subtree bench_ -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "performance benchmark"]
fn bench_d1_d2_subtree_and_hit_test() {
    on_page(|| {
        let html = multi_panel_page(500, 20);
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (800., 600.),
                ..Options::default()
            },
        )
        .expect("install");
        let encoded = serde_json::to_string(&html).unwrap();
        runtime
            .eval(&format!("document.body.innerHTML = {encoded};"))
            .expect("set html");

        let mut kept = engine();
        let u0 = document.update();
        let init_stats = kept.update_with_stats(&u0.snapshot, &u0.changes);

        let mut subtree_times = Vec::new();
        let mut full_times = Vec::new();
        let mut last_stats = UpdateStats::default();
        for step in 0..30 {
            let script = if step % 2 == 0 {
                format!(
                    "const p = document.getElementById('panel'); \
                     const d = document.createElement('div'); \
                     d.className = 'row'; \
                     d.innerHTML = \"<span class='badge'></span> <span class='tag'>Msg {step}</span>\"; \
                     p.appendChild(d);"
                )
            } else {
                "const p = document.getElementById('panel'); if (p.firstElementChild) p.firstElementChild.remove();".to_owned()
            };
            runtime.eval(&format!("{{ {script} }}")).expect("edit");
            let u = document.update();

            let t0 = Instant::now();
            last_stats = kept.update_with_stats(&u.snapshot, &u.changes);
            subtree_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(!last_stats.full, "expected Step::Subtree: {last_stats:?}");

            let mut fresh = engine();
            let t1 = Instant::now();
            let _ = fresh.update_with_stats(&u.snapshot, &Changes::default());
            full_times.push(t1.elapsed().as_secs_f64() * 1000.0);
        }

        subtree_times.sort_by(|a, b| a.total_cmp(b));
        full_times.sort_by(|a, b| a.total_cmp(b));
        let sub_p50 = subtree_times[subtree_times.len() / 2];
        let full_p50 = full_times[full_times.len() / 2];

        // Benchmark spatial `DisplayList::hit_test` across 2000 queries on the full page.
        let list = kept.display_list();
        let ht_start = Instant::now();
        let mut hits = 0usize;
        for i in 0..2000usize {
            let x = (i * 37 % 790) as f32 + 5.0;
            let y = (i * 53 % 590) as f32 + 5.0;
            if list.hit_test(x, y, &|_| None).is_some() {
                hits += 1;
            }
        }
        let ht_ms = ht_start.elapsed().as_secs_f64() * 1000.0;

        println!(
            "bench_d2_subtree: total_boxes={} subtree_relayout={} reused_chunks={} | Step::Subtree p50={:.3}ms vs Full p50={:.3}ms ({:.2}x)",
            init_stats.relayout_nodes,
            last_stats.relayout_nodes,
            last_stats.reused_chunks,
            sub_p50,
            full_p50,
            full_p50 / sub_p50
        );
        println!(
            "bench_d1_hit_test: 2000 queries on {} items ({} chunks, {} hits) = {:.3}ms ({:.2}us/query)",
            list.items.len(),
            list.chunks().len(),
            hits,
            ht_ms,
            ht_ms * 1000.0 / 2000.0
        );
    });
}

#[test]
fn hidden_child_mutations_skip_full_relayout() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>
            html, body { margin: 0; font: 14px sans-serif; }
            .card { width: 200px; height: 40px; }
            .hidden { display: none; }
            </style>
            <div class="card">Hello</div>
            <div id="h" class="hidden">secret</div>"##,
        );
        // Appending a `<script>` or `display: none` node under `<head>` or `<body>` must not
        // rebuild the whole box tree.
        let s1 = page.edit(
            "const s = document.createElement('script'); s.type = 'application/json'; s.textContent = '{}'; document.head.appendChild(s);",
        );
        assert!(
            !s1.full && s1.relayout_nodes == 0,
            "inserting <script> into <head> must skip relayout: {s1:?}"
        );

        let s2 = page.edit(
            "const d = document.createElement('div'); d.style.display = 'none'; d.textContent = 'x'; document.body.appendChild(d);",
        );
        assert!(
            !s2.full && s2.relayout_nodes == 0,
            "inserting display:none node into <body> must skip relayout: {s2:?}"
        );

        let s3 = page.edit("document.getElementById('h').remove();");
        assert!(
            !s3.full && s3.relayout_nodes == 0,
            "removing display:none node from <body> must skip relayout: {s3:?}"
        );
    });
}

#[test]
fn responsive_grid_and_padding_percent_cards_take_subtree_path() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>
            html, body { margin: 0; font: 14px sans-serif; }
            .grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 12px; width: 800px; }
            .cover-pad { position: relative; width: 100%; height: 0; padding-top: 56.25%; overflow: hidden; }
            .cover-ar { position: relative; width: 100%; aspect-ratio: 16 / 9; overflow: hidden; }
            .badge { position: absolute; right: 4px; bottom: 4px; background: #000; color: #fff; }
            </style>
            <div class="grid">
              <div id="c1" class="cover-pad"><div class="badge">01:23</div></div>
              <div id="c2" class="cover-ar"><div class="badge">04:56</div></div>
            </div>"##,
        );

        let s1 = page.edit(
            "const b = document.createElement('div'); b.className = 'badge'; b.textContent = 'HD'; document.getElementById('c1').appendChild(b);",
        );
        assert!(
            !s1.full,
            "16:9 padding-top percent card inside definite grid must take subtree path: {s1:?}"
        );

        let s2 = page.edit(
            "const b = document.createElement('div'); b.className = 'badge'; b.textContent = '4K'; document.getElementById('c2').appendChild(b);",
        );
        assert!(
            !s2.full,
            "aspect-ratio clipped card inside definite grid must take subtree path: {s2:?}"
        );
    });
}

#[test]
fn ghost_followed_oof_keeps_incremental_patch_exact() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>
            html, body { margin: 0; font: 14px sans-serif; }
            .wrap { position: relative; width: 400px; }
            #box { width: 120px; height: 24px; }
            .ghost { position: absolute; width: 50px; height: 20px; background: #ccf; }
            </style>
            <div class="wrap">
              <div id="box">hello</div>
              <div class="ghost">tip</div>
            </div>"##,
        );
        // Same-height text edit leaves the ghost position unchanged.
        let s1 = page.edit("document.getElementById('box').textContent = 'world';");
        assert!(
            !s1.full,
            "inline edit with unchanged ghost must stay incremental: {s1:?}"
        );

        // Changing flow height moves the ghost; incremental update must match fresh full layout.
        let s2 = page.edit("document.getElementById('box').style.height = '60px';");
        assert!(
            !s2.full,
            "height restyle moving ghost must stay incremental and exact: {s2:?}"
        );
    });
}
