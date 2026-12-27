//! SVG 内部位置变化不能改变外围排版，也不能复用旧的跨图引用或 CSS 遮罩。

mod common;

use common::incremental::{engine, run, same};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;
use verve_layout::{PaintItem, UpdateStats, rasterize_svg};

fn change(page: &mut Laid, script: &str, deferred: bool) -> UpdateStats {
    run(&mut page.runtime, script);
    let update = page.document.update();
    let stats = if deferred {
        let stats = page
            .engine
            .update_geometry(&update.snapshot, &update.changes);
        let _ = page.engine.ensure_display_list();
        stats
    } else {
        page.engine
            .update_with_stats(&update.snapshot, &update.changes)
    };
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    same(&page.engine, &fresh).expect("绘图、几何和滚动表应与全量布局一致");
    page.snapshot = update.snapshot;
    stats
}

fn paint_only(stats: UpdateStats) {
    assert!(!stats.full, "{stats:?}");
    assert_eq!(stats.relayout_nodes, 0, "{stats:?}");
}

fn pixels(page: &Laid, id: &str) -> Vec<u8> {
    let list = page.list();
    let node = page.node(id);
    let key = list
        .items
        .iter()
        .find_map(|item| match item {
            PaintItem::Image {
                node: owner, image, ..
            } if *owner == node => Some(*image),
            _ => None,
        })
        .expect("SVG image");
    let vector = list
        .vectors
        .iter()
        .find(|v| v.key == key)
        .expect("SVG vector");
    rasterize_svg(&vector.source, 64, 32).expect("SVG pixels")
}

#[test]
fn moving_inner_rect_with_or_without_id_only_repaints() {
    on_page(|| {
        for attrs in ["", "id='moving'"] {
            let mut page = lay_out(
                &format!(
                    "<p>before</p><svg id='picture' width='64' height='32'>\
                 <rect {attrs} width='12' height='8'/></svg><p>after</p>"
                ),
                "window.shape = document.querySelector('rect')",
            );
            for (script, deferred) in [
                ("shape.setAttribute('x', '20')", false),
                ("shape.setAttribute('y', '10')", true),
                (
                    "shape.removeAttribute('x'); shape.setAttribute('y', '4')",
                    false,
                ),
            ] {
                let before = pixels(&page, "picture");
                paint_only(change(&mut page, script, deferred));
                assert!(before != pixels(&page, "picture"), "{attrs}: {script}");
            }
        }
    });
}

#[test]
fn moving_shared_rect_updates_external_use_and_gradient() {
    on_page(|| {
        let mut page = lay_out(
            r##"
            <svg width="64" height="32">
              <linearGradient id="color"><stop stop-color="red"/><stop offset="1" stop-color="blue"/></linearGradient>
              <rect id="tile" width="12" height="8" fill="url(#color)"/>
            </svg>
            <svg id="copy" width="64" height="32"><use id="placed" href="#tile"/></svg>
        "##,
            "",
        );
        for (script, deferred) in [
            (
                "document.getElementById('tile').setAttribute('x', '20')",
                true,
            ),
            (
                "document.getElementById('placed').setAttribute('y', '10')",
                false,
            ),
        ] {
            let before = pixels(&page, "copy");
            paint_only(change(&mut page, script, deferred));
            assert!(before != pixels(&page, "copy"), "{script}");
        }
    });
}

#[test]
fn moving_rect_inside_css_mask_refreshes_embedded_definition() {
    on_page(|| {
        for attrs in ["", "id='tile'"] {
            let mut page = lay_out(
                &format!(
                    r##"
                <svg width="64" height="32"><defs>
                  <mask id="cover" maskUnits="userSpaceOnUse" width="64" height="32">
                    <rect {attrs} width="12" height="8" fill="white"/>
                  </mask>
                </defs></svg>
                <div style="width:64px;height:32px;background:red;mask-image:url(#cover)"></div>
            "##
                ),
                "",
            );
            let mask = |page: &Laid| {
                let list = page.list();
                let vector = list
                    .vectors
                    .iter()
                    .find(|v| String::from_utf8_lossy(&v.source).contains("url(#cover)"))
                    .expect("CSS mask");
                rasterize_svg(&vector.source, 64, 32).expect("mask pixels")
            };
            let before = mask(&page);
            change(
                &mut page,
                "document.querySelector('rect').setAttribute('x', '20')",
                false,
            );
            assert!(before != mask(&page), "{attrs}");
        }
    });
}
