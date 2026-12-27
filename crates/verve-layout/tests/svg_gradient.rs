//! SVG 渐变增量重绘回归：带 id 的渐变只改变 `gradientTransform` 时，不能把
//! Obsidian 首页式的滚动回调升级成整页布局；跨 SVG 引用和 id/样式变化则优先保证正确性。

#![allow(clippy::unwrap_used)]

mod common;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Rect};
use verve_layout::{Fill, ImageKey, LayoutEngine, PaintItem, UpdateStats};

use common::incremental::{document, engine, run, same};
use common::on_page;

struct Page {
    runtime: Runtime,
    document: Document,
    engine: LayoutEngine,
}

impl Page {
    fn new(html: &str, script: &str) -> Self {
        let mut runtime = Runtime::new();
        let document = document(&mut runtime, html);
        if !script.is_empty() {
            run(&mut runtime, script);
        }
        let mut engine = engine();
        let update = document.update();
        engine.update(&update.snapshot, &update.changes);
        Self {
            runtime,
            document,
            engine,
        }
    }

    fn node(&self, id: &str) -> NodeId {
        let dom = self.document.dom();
        dom.query(dom.document, &format!("#{id}"))
            .unwrap_or_else(|| panic!("no element with id {id}"))
    }

    fn step(&mut self, script: &str) -> UpdateStats {
        run(&mut self.runtime, script);
        let update = self.document.update();
        let stats = self
            .engine
            .update_with_stats(&update.snapshot, &update.changes);
        let mut fresh = engine();
        fresh.update(&update.snapshot, &Changes::default());
        same(&self.engine, &fresh).unwrap_or_else(|why| {
            panic!("incremental result differs from a fresh layout after `{script}`: {why}")
        });
        stats
    }

    fn document_geometry(&self, scroll_top: f32) -> Vec<(NodeId, Rect)> {
        let mut rects: Vec<_> = self
            .engine
            .rects()
            .map(|(node, mut rect)| {
                rect.y += scroll_top;
                (node, rect)
            })
            .collect();
        rects.sort_by_key(|(node, _)| *node);
        rects
    }

    fn svg_key(&self, svg: NodeId) -> ImageKey {
        self.engine
            .display_list()
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::Image { node, image, .. } if *node == svg => Some(*image),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no SVG image for {svg:?}"))
    }

    fn svg_pixels(&self, svg: NodeId, width: u32, height: u32) -> Vec<u8> {
        let key = self.svg_key(svg);
        let list = self.engine.display_list();
        let vector = list
            .vectors
            .iter()
            .find(|vector| vector.key == key)
            .unwrap_or_else(|| panic!("no vector source for {svg:?}"));
        verve_layout::rasterize_svg(&vector.source, width, height)
            .unwrap_or_else(|| panic!("SVG for {svg:?} rasterizes"))
    }
}

fn changed_pixels(before: &[u8], after: &[u8]) -> usize {
    assert_eq!(before.len(), after.len());
    before
        .chunks_exact(4)
        .zip(after.chunks_exact(4))
        .filter(|(before, after)| before != after)
        .count()
}

fn changed_pixels_in(
    before: &[u8],
    after: &[u8],
    width: usize,
    height: usize,
    columns: std::ops::Range<usize>,
) -> usize {
    let mut changed = 0;
    for y in 0..height {
        for x in columns.clone() {
            let at = (y * width + x) * 4;
            if before[at..at + 4] != after[at..at + 4] {
                changed += 1;
            }
        }
    }
    changed
}

fn pixel_at(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
    let at = (y * width + x) * 4;
    pixels[at..at + 4].try_into().expect("one BGRA pixel")
}

#[test]
fn identified_gradient_transform_repaints_without_layout_during_scroll() {
    on_page(|| {
        let html = r##"
          <style>html, body { margin: 0 } html { background: #102030 } #logo { display: block }</style>
          <div style="height: 180px"></div>
          <svg id="logo" width="64" height="32" viewBox="0 0 64 32">
            <defs>
              <radialGradient id="rg" gradientUnits="userSpaceOnUse" cx="16" cy="16" r="14">
                <stop offset="0" stop-color="#ffffff"/>
                <stop offset="1" stop-color="#102030"/>
              </radialGradient>
              <linearGradient id="lg" gradientUnits="userSpaceOnUse"
                  x1="32" y1="0" x2="64" y2="0">
                <stop offset="0" stop-color="#ff0000"/>
                <stop offset="1" stop-color="#0000ff"/>
              </linearGradient>
            </defs>
            <rect width="32" height="32" fill="url(#rg)"/>
            <rect x="32" width="32" height="32" fill="url(#lg)"/>
          </svg>
          <div style="height: 2400px"></div>
        "##;
        let mut page = Page::new(html, "window.scrollTo(0, 180);");
        let logo = page.node("logo");
        let root = page.document.dom().html;
        let baseline_geometry = page.document_geometry(180.);
        let mut previous_key = page.svg_key(logo);
        let mut previous_pixels = page.svg_pixels(logo, 64, 32);
        let assert_visible = |page: &Page, top: f32| {
            let list = page.engine.display_list();
            let placed = list.placed(&|_| None);
            let background = placed.iter().find_map(|item| match item.item {
                PaintItem::Box(box_item)
                    if box_item.node == root
                        && box_item.fills_vec()
                            == vec![Fill::Color([16. / 255., 32. / 255., 48. / 255., 1.])] =>
                {
                    Some(item.in_window(box_item.bounds))
                }
                _ => None,
            });
            let background = background.expect("dark canvas background must remain painted");
            assert!(
                background.x <= 0.
                    && background.y <= 0.
                    && background.x + background.width >= 800.
                    && background.y + background.height >= 600.,
                "scrollY={top}: background must cover the viewport: {background:?}"
            );
            let image = placed.iter().find_map(|item| match item.item {
                PaintItem::Image { node, bounds, .. } if *node == logo => {
                    Some((item.in_window(*bounds), item.clip, item.opacity))
                }
                _ => None,
            });
            let (bounds, clip, opacity) = image.expect("SVG image must remain in the display list");
            let visible = bounds.intersection(&Rect::new(0., 0., 800., 600.));
            let visible = visible.and_then(|rect| match clip {
                Some(clip) => rect.intersection(&clip),
                None => Some(rect),
            });
            assert!(visible.is_some(), "scrollY={top}: SVG must remain visible");
            assert!(opacity > 0., "scrollY={top}: SVG must not be transparent");
            assert!(
                page.svg_pixels(logo, 64, 32)
                    .chunks_exact(4)
                    .any(|pixel| pixel[3] > 0),
                "scrollY={top}: SVG raster must not be transparent"
            );
        };
        assert_visible(&page, 180.);

        // 与 Obsidian 的滚动回调相同：先滚动，再更新两个带 id 的渐变，最后读取 scrollY。
        for (step, top) in [(1u32, 184.), (2, 190.), (3, 185.), (4, 178.)] {
            let script = format!(
                "window.scrollTo(0, {top}); \
                 document.getElementById('rg').setAttribute( \
                     'gradientTransform', 'translate({}, 0)'); \
                 document.getElementById('lg').setAttribute( \
                     'gradientTransform', 'rotate({}, 48, 16)'); \
                 if (window.scrollY !== {top}) throw new Error('unexpected scrollY');",
                step * 7,
                step * 11
            );
            let stats = page.step(&script);
            assert!(stats.changed, "step {step}: {stats:?}");
            assert!(
                !stats.full,
                "step {step}: a gradient-only change must not rebuild the box tree: {stats:?}"
            );
            assert_eq!(
                stats.relayout_nodes, 0,
                "step {step}: a gradient-only change must not lay out: {stats:?}"
            );
            assert_eq!(
                page.engine.scroll_offsets().get(&root).copied(),
                Some([0., top]),
                "step {step}: the scroll offset must still be applied"
            );
            assert_eq!(
                page.document_geometry(top),
                baseline_geometry,
                "step {step}: SVG geometry must stay put"
            );
            assert_visible(&page, top);

            let key = page.svg_key(logo);
            assert_ne!(
                key, previous_key,
                "step {step}: the drawing key must advance"
            );
            let pixels = page.svg_pixels(logo, 64, 32);
            let changed = changed_pixels(&previous_pixels, &pixels);
            let radial_changed = changed_pixels_in(&previous_pixels, &pixels, 64, 32, 0..32);
            let linear_changed = changed_pixels_in(&previous_pixels, &pixels, 64, 32, 32..64);
            assert!(
                changed > 64,
                "step {step}: both gradients must visibly change, only {changed} pixels differ"
            );
            assert!(
                radial_changed > 8,
                "step {step}: the identified radial gradient must change, only {radial_changed} pixels differ"
            );
            assert!(
                linear_changed > 8,
                "step {step}: the identified linear gradient must change, only {linear_changed} pixels differ"
            );
            previous_key = key;
            previous_pixels = pixels;
        }
    });
}

#[test]
fn gradients_from_hidden_defs_and_href_chains_stay_live() {
    on_page(|| {
        let html = r##"
          <style>html, body { margin: 0 } svg { display: block }</style>
          <svg id="sprite" style="display: none" width="64" height="32"
              viewBox="0 0 64 32">
            <linearGradient id="base" gradientUnits="userSpaceOnUse"
                x1="0" y1="0" x2="64" y2="0">
              <stop offset="0" stop-color="#ff0000"/>
              <stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
            <radialGradient id="radial" gradientUnits="userSpaceOnUse"
                cx="32" cy="16" r="14">
              <stop offset="0" stop-color="#ffffff"/>
              <stop offset="1" stop-color="#004020"/>
            </radialGradient>
            <symbol id="inner" viewBox="0 0 64 32">
              <rect width="64" height="32" fill="url(#base)"/>
            </symbol>
            <symbol id="outer" viewBox="0 0 64 32">
              <use href="#inner" width="64" height="32"/>
            </symbol>
          </svg>
          <svg id="via-url" width="64" height="32" viewBox="0 0 64 32">
            <rect width="64" height="32" fill="url(#radial)"/>
          </svg>
          <svg id="via-href" width="64" height="32" viewBox="0 0 64 32">
            <use href="#outer" width="64" height="32"/>
          </svg>
        "##;
        let mut page = Page::new(html, "");
        let via_url = page.node("via-url");
        let via_href = page.node("via-href");
        let url_before = page.svg_pixels(via_url, 64, 32);
        let href_before = page.svg_pixels(via_href, 64, 32);

        let stats = page.step(
            "document.getElementById('base').setAttribute( \
                 'gradientTransform', 'rotate(45, 32, 16)'); \
             document.getElementById('radial').setAttribute( \
                 'gradientTransform', 'translate(14, 0)');",
        );
        assert!(stats.changed, "{stats:?}");

        let url_after = page.svg_pixels(via_url, 64, 32);
        let href_after = page.svg_pixels(via_href, 64, 32);
        assert!(
            changed_pixels(&url_before, &url_after) > 64,
            "url(#id) must pick up a gradient changed in hidden defs"
        );
        assert!(
            changed_pixels(&href_before, &href_after) > 64,
            "a use/href chain must pick up a gradient changed in hidden defs"
        );
    });
}

#[test]
fn gradient_transform_refreshes_css_mask_pixels() {
    on_page(|| {
        let html = r##"
          <svg width="64" height="32">
            <defs>
              <linearGradient id="shade" gradientUnits="userSpaceOnUse" x2="64">
                <stop offset="0" stop-color="black"/>
                <stop offset="1" stop-color="white"/>
              </linearGradient>
              <mask id="fade" maskUnits="userSpaceOnUse" width="64" height="32">
                <rect width="64" height="32" fill="url(#shade)"/>
              </mask>
            </defs>
          </svg>
          <div style="width:64px;height:32px;background:red;mask-image:url(#fade)"></div>
        "##;
        let mut page = Page::new(html, "");
        let mask_pixels = |page: &Page| {
            let list = page.engine.display_list();
            let vector = list
                .vectors
                .iter()
                .find(|vector| String::from_utf8_lossy(&vector.source).contains("url(#fade)"))
                .expect("serialized CSS mask");
            verve_layout::rasterize_svg(&vector.source, 64, 32).unwrap()
        };
        let before = mask_pixels(&page);
        page.step(
            "document.getElementById('shade').setAttribute('gradientTransform', 'translate(16,0)')",
        );
        let after = mask_pixels(&page);
        assert!(pixel_at(&before, 64, 32, 16)[3] > pixel_at(&after, 64, 32, 16)[3]);
    });
}

#[test]
fn an_external_marker_keeps_its_gradient_live() {
    on_page(|| {
        let html = r##"
          <svg width="64" height="32">
            <defs>
              <linearGradient id="ink" gradientUnits="userSpaceOnUse" x2="16">
                <stop offset="0" stop-color="red"/>
                <stop offset="1" stop-color="blue"/>
              </linearGradient>
              <marker id="tip" markerUnits="userSpaceOnUse" markerWidth="16" markerHeight="16">
                <rect width="16" height="16" fill="url(#ink)"/>
              </marker>
            </defs>
          </svg>
          <svg id="line" width="64" height="32">
            <path d="M0 4 L32 4" stroke="black" marker-end="url(#tip)"/>
          </svg>
        "##;
        let mut page = Page::new(html, "");
        let line = page.node("line");
        let before = page.svg_pixels(line, 64, 32);
        let stats = page.step(
            "document.getElementById('ink').setAttribute('gradientTransform', 'translate(8,0)')",
        );
        assert_eq!(stats.relayout_nodes, 0);
        assert!(changed_pixels(&before, &page.svg_pixels(line, 64, 32)) > 64);
    });
}

#[test]
fn retargeting_gradient_ids_discards_stale_definitions() {
    on_page(|| {
        let html = r##"
          <style>html, body { margin: 0 } svg { display: block }</style>
          <svg style="display: none">
            <linearGradient id="slot">
              <stop offset="0" stop-color="#ff0000"/>
              <stop offset="1" stop-color="#ff0000"/>
            </linearGradient>
            <linearGradient id="backup">
              <stop offset="0" stop-color="#0000ff"/>
              <stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
          </svg>
          <svg id="host" width="32" height="32" viewBox="0 0 32 32">
            <rect width="32" height="32" fill="url(#slot)"/>
          </svg>
        "##;
        let mut page = Page::new(html, "");
        let host = page.node("host");
        let before = page.svg_pixels(host, 32, 32);
        assert_eq!(pixel_at(&before, 32, 8, 8), [0, 0, 255, 255]);

        let stats = page.step(
            "document.getElementById('slot').id = 'retired'; \
             document.getElementById('backup').id = 'slot';",
        );
        assert!(stats.changed, "{stats:?}");
        let after = page.svg_pixels(host, 32, 32);
        assert_eq!(
            pixel_at(&after, 32, 8, 8),
            [255, 0, 0, 255],
            "url(#slot) must resolve the replacement gradient, not the old cache entry"
        );
        assert!(changed_pixels(&before, &after) > 800, "{stats:?}");
    });
}

#[test]
fn attribute_selector_restyle_on_an_identified_gradient_repaints_correctly() {
    on_page(|| {
        let html = r##"
          <style>
            html, body { margin: 0 }
            #g[data-phase="hot"] .hot-stop { stop-color: rgb(0, 255, 0); }
            #g[gradientTransform] .hot-stop { stop-color: rgb(0, 0, 255); }
          </style>
          <svg id="host" width="32" height="32" viewBox="0 0 32 32">
            <defs>
              <linearGradient id="g" data-phase="cold">
                <stop class="hot-stop" offset="0" stop-color="rgb(255, 0, 0)"/>
              </linearGradient>
            </defs>
            <rect width="32" height="32" fill="url(#g)"/>
          </svg>
        "##;
        let mut page = Page::new(html, "");
        let host = page.node("host");
        let before = page.svg_pixels(host, 32, 32);
        assert_eq!(pixel_at(&before, 32, 8, 8), [0, 0, 255, 255]);

        let stats = page.step("document.getElementById('g').setAttribute('data-phase', 'hot');");
        assert!(stats.changed, "{stats:?}");
        let after = page.svg_pixels(host, 32, 32);
        assert_eq!(
            pixel_at(&after, 32, 8, 8),
            [0, 255, 0, 255],
            "a CSS attribute-selector restyle must reach the copied gradient"
        );
        assert!(changed_pixels(&before, &after) > 800, "{stats:?}");

        page.step(
            "document.getElementById('g').setAttribute('gradientTransform', 'translate(1,0)');",
        );
        assert_eq!(
            pixel_at(&page.svg_pixels(host, 32, 32), 32, 8, 8),
            [255, 0, 0, 255],
            "a selector on gradientTransform itself must also refresh the color"
        );
    });
}

#[test]
fn external_gradient_dependency_repaints_only_its_consumers_without_layout() {
    on_page(|| {
        let html = r##"
          <style>html, body { margin: 0 } svg { display: block }</style>
          <svg id="producer" width="64" height="32" viewBox="0 0 64 32">
            <defs>
              <linearGradient id="shared" gradientUnits="userSpaceOnUse"
                  x1="0" y1="0" x2="64" y2="0">
                <stop offset="0" stop-color="#ff0000"/>
                <stop offset="1" stop-color="#0000ff"/>
              </linearGradient>
            </defs>
            <rect width="64" height="32" fill="url(#shared)"/>
          </svg>
          <svg id="consumer" width="64" height="32" viewBox="0 0 64 32">
            <rect width="64" height="32" fill="url(#shared)"/>
          </svg>
          <svg id="independent" width="64" height="32" viewBox="0 0 64 32">
            <defs>
              <linearGradient id="other">
                <stop offset="0" stop-color="#00ff00"/>
              </linearGradient>
            </defs>
            <rect width="64" height="32" fill="url(#other)"/>
          </svg>
          <svg style="display: none">
            <linearGradient id="shared">
              <stop offset="0" stop-color="#ff00ff"/>
            </linearGradient>
          </svg>
        "##;
        let mut page = Page::new(html, "");
        let producer = page.node("producer");
        let consumer = page.node("consumer");
        let independent = page.node("independent");
        let producer_before = page.svg_pixels(producer, 64, 32);
        let consumer_before = page.svg_pixels(consumer, 64, 32);
        let independent_before = page.svg_pixels(independent, 64, 32);

        // 先按树序解析到可见 producer 里的共享渐变，而不是后面的同 id 定义。
        let sample = pixel_at(&consumer_before, 64, 1, 1);
        assert!(
            sample[2] > 200 && sample[1] < 20,
            "consumer must depend on producer's red-to-blue gradient, got {sample:?}"
        );

        let stats = page.step(
            "document.getElementById('shared').setAttribute( \
                 'gradientTransform', 'rotate(45, 32, 16)');",
        );
        assert!(stats.changed, "{stats:?}");
        assert!(
            !stats.full,
            "an external gradient-only repaint must not rebuild the box tree: {stats:?}"
        );
        assert_eq!(
            stats.relayout_nodes, 0,
            "an external gradient-only repaint must not lay out: {stats:?}"
        );

        let producer_after = page.svg_pixels(producer, 64, 32);
        let consumer_after = page.svg_pixels(consumer, 64, 32);
        let independent_after = page.svg_pixels(independent, 64, 32);
        assert!(
            changed_pixels(&producer_before, &producer_after) > 64,
            "the producer's own drawing must change"
        );
        assert!(
            changed_pixels(&consumer_before, &consumer_after) > 64,
            "the SVG consuming the external id must change"
        );
        assert_eq!(
            changed_pixels(&independent_before, &independent_after),
            0,
            "an SVG with an unrelated gradient must keep its pixels"
        );
    });
}
