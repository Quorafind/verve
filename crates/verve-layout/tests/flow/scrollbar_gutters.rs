use crate::common::{lay_out, on_page};
use verve_dom::Rect;

#[test]
fn a_top_level_svg_root_contributes_to_viewport_scroll_overflow() {
    on_page(|| {
        for (direction, left) in [("ltr", 0.), ("rtl", -1200.)] {
            let mut page = lay_out("", "");
            let address = format!(
                concat!(
                    "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'",
                    "%20id='drawing'%20width='2000px'%20height='100px'",
                    "%20style='direction:{}'/%3E"
                ),
                direction
            );
            page.document.navigate_initial(&mut page.runtime, &address);
            for _ in 0..50 {
                page.document.pump_loads(&mut page.runtime);
                if !page.document.is_loading() {
                    break;
                }
            }
            let update = page.document.update();
            page.engine.update(&update.snapshot, &update.changes);
            page.snapshot = update.snapshot;

            assert_eq!(page.snapshot.dom.html, page.node("drawing"));
            assert_eq!(page.rect("drawing"), [left, 0., 2000., 100.]);
            page.expect_extent("drawing", [2000., 600.]);
        }
    });
}

#[test]
fn vertical_root_places_out_of_flow_text_inside_the_viewport_without_gutters() {
    on_page(|| {
        let page = lay_out(
            r#"<style>
                html { writing-mode: vertical-rl }
                body { margin: 0 }
                #container { position: relative }
                #child { position: absolute; width: 100px; height: 80px }
            </style><div id="container"><div id="child">国。</div></div>"#,
            "",
        );
        assert_eq!(page.rect("child"), [700., 0., 100., 80.]);
    });
}

#[test]
fn propagated_body_clip_only_clips_at_the_viewport() {
    on_page(|| {
        for (overflow, width, height) in [
            ("clip visible", 792., 600.),
            ("visible clip", 800., 592.),
            ("clip", 800., 600.),
        ] {
            let page = lay_out(
                &format!(
                    r#"<style>
                        html {{ scrollbar-width: thin }}
                        body {{ margin: 0; width: 40px; height: 40px; overflow: {overflow} }}
                        #large {{ width: 1200px; height: 1000px; background: blue }}
                    </style><div id="large"></div>"#
                ),
                "",
            );
            page.expect_hits(&[(100., 100., "large")]);
            assert_eq!(
                page.engine.client_box(page.node("html")),
                Some(Rect::new(0., 0., width, height)),
                "{overflow}"
            );
            assert_eq!(
                page.engine.clamped_scroll(page.node("html"), [50.; 2]),
                Some(([0.; 2], [50.; 2]))
            );
        }
    });
}

#[test]
fn body_scroll_container_follows_root_overflow_and_containment() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin: 0; width: 100px; height: 100px; overflow: auto;
                       scrollbar-gutter: stable both-edges; scrollbar-width: thin }
                #large { width: 200px; height: 200px }
            </style><div id="large"></div>"#,
            "const root = document.documentElement.style;",
        );
        let body = page.snapshot.dom.body;
        for (change, local) in [
            ("", false),
            ("root.overflow = 'hidden'", true),
            ("root.overflow = 'visible'", false),
            ("root.contain = 'paint'", true),
            ("root.contain = 'none'", false),
            ("document.body.style.contain = 'size'", true),
        ] {
            if !change.is_empty() {
                crate::common::incremental::run(&mut page.runtime, change);
                let update = page.document.update();
                page.engine.update(&update.snapshot, &update.changes);
            }
            assert_eq!(
                page.engine.clamped_scroll(body, [5.; 2]).is_some(),
                local,
                "{change}"
            );
            let client = page.engine.client_box(body).expect("body");
            assert_eq!(client.width, if local { 84. } else { 100. }, "{change}");
        }
    });
}

#[test]
fn thin_stable_both_edges_reserves_inline_sides() {
    on_page(|| {
        let page = lay_out(
            r#"<style>
                html, body { margin: 0 }
                .box { width: 100px; height: 100px; overflow: auto;
                       scrollbar-width: thin; scrollbar-gutter: stable both-edges }
                .child { width: 100%; height: 20px }
                #rtl { direction: rtl }
                #vertical { writing-mode: vertical-rl }
                #vertical .child { width: 20px; height: 100% }
            </style>
            <div class="box" id="ltr"><div class="child" id="ltr-child"></div></div>
            <div class="box" id="rtl"><div class="child" id="rtl-child"></div></div>
            <div class="box" id="vertical"><div class="child" id="vertical-child"></div></div>"#,
            "",
        );
        for (name, expected) in [
            ("ltr", Rect::new(8., 0., 84., 100.)),
            ("rtl", Rect::new(8., 0., 84., 100.)),
            ("vertical", Rect::new(0., 8., 100., 84.)),
        ] {
            assert_eq!(
                page.engine.client_box(page.node(name)),
                Some(expected),
                "{name}"
            );
        }
        for (parent, child, expected) in [
            ("ltr", "ltr-child", [8., 0., 84., 20.]),
            ("rtl", "rtl-child", [8., 0., 84., 20.]),
            ("vertical", "vertical-child", [80., 8., 20., 84.]),
        ] {
            let parent_rect = page.engine.rect(page.node(parent)).expect("parent");
            let child_rect = page.engine.rect(page.node(child)).expect("child");
            assert_eq!(
                [
                    child_rect.x - parent_rect.x,
                    child_rect.y - parent_rect.y,
                    child_rect.width,
                    child_rect.height,
                ],
                expected,
                "{child}"
            );
        }
    });
}

#[test]
fn thin_stable_both_edges_hidden_none_and_two_axes() {
    on_page(|| {
        let page = lay_out(
            r#"<style>
                html, body { margin: 0 }
                .box { width: 100px; height: 100px; overflow: auto;
                       scrollbar-width: thin; scrollbar-gutter: stable both-edges }
                .large { width: 150px; height: 150px }
                #hidden { overflow: hidden }
                #none { scrollbar-width: none }
            </style>
            <div class="box" id="hidden"><div class="large"></div></div>
            <div class="box" id="none"><div class="large"></div></div>
            <div class="box" id="both"><div class="large"></div></div>"#,
            "",
        );
        for (name, expected) in [
            ("hidden", Rect::new(8., 0., 84., 100.)),
            ("none", Rect::new(0., 0., 100., 100.)),
            ("both", Rect::new(8., 0., 84., 92.)),
        ] {
            assert_eq!(
                page.engine.client_box(page.node(name)),
                Some(expected),
                "{name}"
            );
        }
        assert_eq!(
            page.engine.clamped_scroll(page.node("both"), [200., 200.]),
            Some(([0., 0.], [66., 58.]))
        );
    });
}

#[test]
fn mirror_gutter_updates_across_layout_modes_and_overflow_changes() {
    on_page(|| {
        for display in ["block", "flex", "grid"] {
            let mut page = lay_out(
                &format!(
                    r#"<style>
                    body {{ margin: 0 }}
                    #box {{ display: {display}; width: 100px; height: 100px;
                            overflow: auto; scrollbar-width: thin;
                            scrollbar-gutter: stable both-edges }}
                    #child {{ width: 100%; height: 20px }}
                    </style><div id="box"><div id="child"></div></div>"#
                ),
                "const box = document.getElementById('box'), child = box.firstChild;",
            );
            assert_eq!(page.rect("child"), [8., 0., 84., 20.], "{display}");
            for (change, expected) in [
                ("child.style.height = '150px'", [8., 0., 84., 150.]),
                ("box.style.scrollbarWidth = 'auto'", [15., 0., 70., 150.]),
                ("box.style.scrollbarWidth = 'none'", [0., 0., 100., 150.]),
                ("box.style.scrollbarWidth = 'thin'", [8., 0., 84., 150.]),
                ("box.style.overflow = 'clip'", [0., 0., 100., 150.]),
                ("box.style.overflow = 'visible'", [0., 0., 100., 150.]),
            ] {
                crate::common::incremental::run(&mut page.runtime, change);
                let update = page.document.update();
                page.engine.update(&update.snapshot, &update.changes);
                assert_eq!(page.rect("child"), expected, "{display}: {change}");
            }
        }
    });
}

#[test]
fn only_the_root_reserves_viewport_gutters_and_empty_tracks_stay_blank() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html { scrollbar-width: thin; direction: rtl }
                body { margin: 0; overflow: auto; scrollbar-gutter: stable both-edges }
                #fixed { position: fixed; inset: 0 }
            </style><div id="fixed"></div>"#,
            "const root = document.documentElement.style;",
        );
        assert_eq!(page.rect("fixed"), [0., 0., 800., 600.]);
        for (change, expected) in [
            ("root.scrollbarGutter = 'stable'", [8., 0., 792., 600.]),
            (
                "root.scrollbarGutter = 'stable both-edges'",
                [8., 0., 784., 600.],
            ),
            ("root.writingMode = 'vertical-rl'", [0., 8., 800., 584.]),
            ("root.scrollbarWidth = 'none'", [0., 0., 800., 600.]),
        ] {
            crate::common::incremental::run(&mut page.runtime, change);
            let update = page.document.update();
            page.engine.update(&update.snapshot, &update.changes);
            assert_eq!(page.rect("fixed"), expected, "{change}");
            assert!(
                !page
                    .items_of("html")
                    .iter()
                    .any(|item| matches!(item, verve_layout::PaintItem::Scroller { .. })),
                "{change}"
            );
        }
    });
}

#[test]
fn root_viewport_units_match_unconditional_scrollbar_gutters() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html { overflow: auto; scrollbar-gutter: stable both-edges }
                body { margin: 0 }
                #fixed { position: fixed; inset: 0 }
                #units { position: fixed; inset-inline-start: 0; inset-block-start: 0;
                         width: 100vw; height: 100vh }
            </style><div id="fixed"></div><div id="units"></div>"#,
            "const root = document.documentElement.style;",
        );
        for (change, size) in [
            ("", [800., 600.]),
            ("root.overflowY = 'scroll'", [800., 600.]),
            ("root.scrollbarWidth = 'thin'", [784., 600.]),
            (
                "root.overflowY = 'auto'; root.writingMode = 'vertical-rl'",
                [800., 584.],
            ),
            ("root.scrollbarWidth = 'none'", [800., 600.]),
            ("root.removeProperty('scrollbar-width')", [800., 600.]),
            ("root.scrollbarColor = 'red blue'", [800., 570.]),
        ] {
            if !change.is_empty() {
                crate::common::incremental::run(&mut page.runtime, change);
                let update = page.document.update();
                page.engine.update(&update.snapshot, &update.changes);
            }
            for id in ["fixed", "units"] {
                let [_, _, width, height] = page.rect(id);
                assert_eq!([width, height], size, "{id}: {change}");
            }
        }
    });
}
