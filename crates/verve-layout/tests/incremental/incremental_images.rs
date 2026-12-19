//! Incremental layout oracle tests for asynchronous image arrivals: verifies that fixed-size
//! `<img>`, auto-sized `<img>` (block & inline), CSS background/mask/border images, and hidden
//! images avoid `Step::Full` while staying bit-for-bit identical to a fresh layout from scratch.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use verve_dom::Changes;
use verve_layout::UpdateStats;

use crate::common::incremental::{document, engine, same};
use crate::common::on_page;

/// Minimal valid 1×1 red PNG (with standard IHDR dimensions patchable for larger natural sizes).
const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// Builds a minimal valid SVG header declaring `width` × `height` for deterministic intrinsic sizes.
fn svg_bytes(width: u32, height: u32) -> Arc<[u8]> {
    Arc::from(
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}"><rect width="100%" height="100%" fill="red"/></svg>"#
        )
        .into_bytes(),
    )
}

fn deliver_and_compare(
    runtime: &mut verve::Runtime,
    doc: &verve_dom::Document,
    eng: &mut verve_layout::LayoutEngine,
    url: &str,
    mime: &str,
    bytes: Arc<[u8]>,
    label: &str,
) -> UpdateStats {
    doc.set_image_bytes(runtime, url, Some(mime), bytes);
    let update = doc.update();
    let _ = eng.update(&update.snapshot, &update.changes);
    let stats = eng.stats();
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    if let Err(err) = same(eng, &fresh) {
        panic!("{label}: {err}");
    }
    stats
}

#[test]
fn fixed_size_img_and_css_images_arrive_via_paint_only_without_relayout() {
    on_page(|| {
        let html = r#"
            <style>
              body { margin: 0; font: 14px sans-serif }
              #card { width: 160px; height: 90px; background-image: url("http://h/bg.png"); background-size: cover; }
              #mask { width: 40px; height: 40px; background: #09f; mask-image: url("http://h/mask.png"); }
              #bimg { width: 60px; height: 30px; border: 6px solid transparent; border-image: url("http://h/border.png") 4 stretch; }
              #hidden { display: none; }
            </style>
            <img id="fixed" src="http://h/thumb.png" style="display: block; width: 120px; height: 68px">
            <div id="card"></div>
            <div id="mask"></div>
            <div id="bimg"></div>
            <img id="hidden" src="http://h/off.png" width="50" height="50">
            <p>Trailing text stays stable.</p>
        "#;
        let mut rt = verve::Runtime::new();
        let doc = document(&mut rt, html);
        let mut eng = engine();
        let initial = doc.update();
        eng.update(&initial.snapshot, &initial.changes);

        for (url, label) in [
            ("http://h/thumb.png", "fixed-size img"),
            ("http://h/bg.png", "background-image"),
            ("http://h/mask.png", "mask-image"),
            ("http://h/border.png", "border-image-source"),
        ] {
            let stats = deliver_and_compare(
                &mut rt,
                &doc,
                &mut eng,
                url,
                "image/png",
                Arc::from(PNG_1X1),
                label,
            );
            assert!(!stats.full, "{label} should not full-layout: {stats:?}");
            assert_eq!(stats.relayout_nodes, 0, "{label}: {stats:?}");
        }

        let s_hidden = deliver_and_compare(
            &mut rt,
            &doc,
            &mut eng,
            "http://h/off.png",
            "image/png",
            Arc::from(PNG_1X1),
            "hidden img",
        );
        assert!(!s_hidden.full, "hidden img should skip: {s_hidden:?}");
        assert_eq!(s_hidden.relayout_nodes, 0, "{s_hidden:?}");
        assert!(
            !s_hidden.changed,
            "hidden img should not rebuild display list: {s_hidden:?}"
        );
    });
}

#[test]
fn auto_sized_block_and_inline_images_arrive_incrementally_matching_oracle() {
    on_page(|| {
        let html = r#"
            <style>body { margin: 0; font: 14px sans-serif }</style>
            <div style="width: 300px">
              <img id="blk" src="http://h/blk.svg" style="display: block">
              <p>Before <img id="inl" src="http://h/inl.svg"> after</p>
              <div id="tail">Tail block</div>
            </div>
        "#;
        let mut rt = verve::Runtime::new();
        let doc = document(&mut rt, html);
        let mut eng = engine();
        let initial = doc.update();
        eng.update(&initial.snapshot, &initial.changes);

        let s_blk = deliver_and_compare(
            &mut rt,
            &doc,
            &mut eng,
            "http://h/blk.svg",
            "image/svg+xml",
            svg_bytes(180, 90),
            "auto block img",
        );
        assert!(
            !s_blk.full,
            "auto block img should patch incrementally: {s_blk:?}"
        );
        let blk_id = doc.dom().query(doc.dom().body, "#blk").unwrap();
        let blk_rect = eng.rect(blk_id).unwrap();
        assert!((blk_rect.width - 180.).abs() < 0.5 && (blk_rect.height - 90.).abs() < 0.5);

        let s_inl = deliver_and_compare(
            &mut rt,
            &doc,
            &mut eng,
            "http://h/inl.svg",
            "image/svg+xml",
            svg_bytes(64, 32),
            "auto inline img",
        );
        assert!(
            !s_inl.full,
            "auto inline img should patch incrementally: {s_inl:?}"
        );
        let inl_id = doc.dom().query(doc.dom().body, "#inl").unwrap();
        let inl_rect = eng.rect(inl_id).unwrap();
        assert!((inl_rect.width - 64.).abs() < 0.5 && (inl_rect.height - 32.).abs() < 0.5);
    });
}
