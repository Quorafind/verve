//! 位置变更后同时验证用户看到的画面、命中和宿主保存的几何表。

mod common;

use common::incremental::{Tables, carets_agree, engine, run, same, wheel_agrees};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;
use verve_layout::UpdateStats;

fn scene(style: &str) -> Laid {
    let html = format!(
        r#"<style>
          body {{ margin:0 }}
          #stage {{ position:relative; width:400px; height:240px; background:silver }}
          #card {{ width:100px; height:40px; background:red; {style} }}
          #label {{ width:80px; height:20px; font:12px sans-serif; background:yellow }}
          #after {{ width:20px; height:12px; background:blue }}
        </style>
        <div id="stage"><div id="card"><div id="label">Move me</div></div><div id="after"></div></div>"#
    );
    lay_out(&html, "const card = document.getElementById('card').style;")
}

fn edit(page: &mut Laid, script: &str) -> UpdateStats {
    let mut tables = Tables::of(&page.engine);
    run(&mut page.runtime, script);
    let update = page.document.update();
    let stats = page
        .engine
        .update_with_stats(&update.snapshot, &update.changes);
    tables.follow(&mut page.engine, stats, &update.changes);
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    same(&page.engine, &fresh)
        .and_then(|()| tables.agree(&fresh))
        .and_then(|()| carets_agree(&page.document, &page.engine, &fresh))
        .and_then(|()| wheel_agrees(&page.engine))
        .unwrap_or_else(|why| panic!("{script}: {why}, {stats:?}"));
    page.snapshot = update.snapshot;
    stats
}

fn expect_move_only(stats: UpdateStats) {
    assert!(stats.changed && stats.moved && !stats.full, "{stats:?}");
    assert_eq!(stats.relayout_nodes, 0, "{stats:?}");
    assert_eq!(stats.shaped_runs, 0, "{stats:?}");
}

fn expect_card(page: &Laid, x: f32, y: f32) {
    page.expect_rects(&[("card", [x, y, 100., 40.]), ("label", [x, y, 80., 20.])]);
    page.expect_hits(&[(x + 90., y + 30., "card"), (x + 70., y + 15., "label")]);
}

#[test]
fn absolute_and_relative_text_subtrees_move_without_reflow() {
    on_page(|| {
        for position in ["absolute", "relative"] {
            let mut page = scene(&format!("position:{position}; left:30px; top:20px"));
            let after = page.rect("after");
            expect_card(&page, 30., 20.);
            for (x, y) in [(180, 20), (180, 120), (30, 20)] {
                let [old_x, old_y, ..] = page.rect("card");
                let stats = edit(&mut page, &format!("card.left='{x}px'; card.top='{y}px'"));
                expect_move_only(stats);
                expect_card(&page, x as f32, y as f32);
                page.expect_hits(&[(old_x + 90., old_y + 30., "stage")]);
                assert_eq!(page.rect("after"), after);
            }
            // 后续真实重排不得从旧布局缓存恢复已经被替换的坐标。
            edit(&mut page, "card.left='70px'; card.width='130px'");
            page.expect_rects(&[("card", [70., 20., 130., 40.])]);
        }
    });
}

#[test]
fn far_edge_offsets_move_from_the_containing_block() {
    on_page(|| {
        let mut page = scene("position:absolute; right:20px; bottom:10px");
        expect_card(&page, 280., 190.);
        edit(&mut page, "card.right='220px'; card.bottom='120px'");
        expect_card(&page, 80., 80.);
        page.expect_hits(&[(370., 220., "stage")]);
        edit(
            &mut page,
            "document.getElementById('stage').style.width='450px'",
        );
        expect_card(&page, 130., 80.);
    });
}

#[test]
fn opposing_insets_stretch_auto_dimensions_but_preserve_definite_sizes() {
    on_page(|| {
        let mut page = scene("position:absolute; left:30px; top:20px; right:10px; bottom:20px");
        edit(&mut page, "card.right='50px'; card.bottom='60px'");
        expect_card(&page, 30., 20.);
        edit(&mut page, "card.width='auto'; card.height='auto'");
        page.expect_rects(&[("card", [30., 20., 320., 160.])]);
        page.expect_hits(&[(330., 170., "card")]);
        edit(&mut page, "card.right='140px'; card.bottom='90px'");
        page.expect_rects(&[("card", [30., 20., 230., 130.])]);
        page.expect_hits(&[(330., 170., "stage"), (250., 140., "card")]);
        edit(&mut page, "card.left='80px'; card.top='40px'");
        page.expect_rects(&[("card", [80., 40., 180., 110.])]);
    });
}

#[test]
fn overflow_tracks_the_moving_box_and_clamps_a_pending_scroll() {
    on_page(|| {
        let mut page = scene("position:absolute; left:30px; top:20px");
        edit(
            &mut page,
            "document.getElementById('stage').style.overflow='auto'",
        );
        page.expect_extent("stage", [400., 240.]);
        edit(&mut page, "card.left='480px'; card.top='300px'");
        page.expect_extent("stage", [580., 340.]);
        page.expect_hits(&[(120., 50., "stage")]);
        let stage = page.node("stage");
        page.document
            .set_scroll_offsets(&mut page.runtime, [(stage, [180., 100.])]);
        edit(&mut page, "");
        assert_eq!(page.engine.scroll_offset(stage), [180., 100.]);
        expect_card(&page, 300., 200.);
        edit(&mut page, "card.left='220px'; card.top='120px'");
        page.expect_extent("stage", [400., 240.]);
        assert_eq!(page.engine.scroll_offset(stage), [0., 0.]);
        expect_card(&page, 220., 120.);
        page.expect_hits(&[(390., 230., "stage")]);
    });
}

#[test]
fn translate_properties_move_text_and_hit_targets_with_their_box() {
    on_page(|| {
        for (style, script) in [
            ("translate:30px 20px", "card.translate='180px 120px'"),
            (
                "transform:translate(30px,20px)",
                "card.transform='translate(180px,120px)'",
            ),
        ] {
            let mut page = scene(style);
            let after = page.rect("after");
            expect_card(&page, 30., 20.);
            expect_move_only(edit(&mut page, script));
            expect_card(&page, 180., 120.);
            page.expect_hits(&[(120., 50., "stage")]);
            assert_eq!(page.rect("after"), after);
        }
    });
}

#[test]
fn shortening_the_page_clamps_scroll_before_deferred_paint() {
    on_page(|| {
        let mut page = scene("position:absolute; left:30px; top:900px");
        let root = page.node("html");
        page.document
            .set_scroll_offsets(&mut page.runtime, [(root, [0., 300.])]);
        // 纯滚动会复用绘制列表，先只核对实际滚动与屏幕几何。
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        page.snapshot = update.snapshot;
        assert_eq!(page.engine.scroll_offset(root), [0., 300.]);
        assert_eq!(page.rect("card"), [30., 600., 100., 40.]);

        // PageLayout 在脚本读几何时就把偏移交给 Document。此时还没有绘制新列表。
        run(&mut page.runtime, "card.top='20px'");
        let update = page.document.update();
        let stats = page
            .engine
            .update_geometry(&update.snapshot, &update.changes);
        let mut fresh = engine();
        fresh.update(&update.snapshot, &Changes::default());
        assert_eq!(fresh.scroll_offset(root), [0., 0.]);
        assert_eq!(
            page.engine.scroll_offsets(),
            fresh.scroll_offsets(),
            "{stats:?}"
        );
        assert_eq!(page.engine.scroll_extent(root), fresh.scroll_extent(root));
        assert_eq!(page.rect("card"), [30., 20., 100., 40.]);
        let _ = page.engine.ensure_display_list();
        same(&page.engine, &fresh).expect("deferred list matches the new scroll range");
        expect_card(&page, 30., 20.);
    });
}

#[test]
fn adding_and_removing_a_transform_reparents_fixed_descendants() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body{margin:0}
                #host{position:relative;left:30px;top:20px;width:200px;height:120px}
                #pin{position:fixed;left:10px;top:5px;width:24px;height:16px;background:red}
            </style><div id="host"><div id="pin"></div></div>"#,
            "const host = document.getElementById('host').style;",
        );
        page.expect_rects(&[("pin", [10., 5., 24., 16.])]);
        edit(&mut page, "host.transform='translate(40px,50px)'");
        page.expect_rects(&[("pin", [80., 75., 24., 16.])]);
        page.expect_hits(&[(90., 80., "pin")]);
        edit(&mut page, "host.transform='translate(80px,60px)'");
        page.expect_rects(&[("pin", [120., 85., 24., 16.])]);
        edit(&mut page, "host.transform='none'");
        page.expect_rects(&[("pin", [10., 5., 24., 16.])]);
        page.expect_hits(&[(20., 10., "pin")]);
    });
}

#[test]
fn coordinates_can_be_driven_by_variables_on_the_box_or_its_parent() {
    on_page(|| {
        let mut page = scene("position:absolute; left:var(--x, 30px); top:var(--y, 20px)");
        expect_card(&page, 30., 20.);
        for (script, x, y) in [
            ("card.setProperty('--x','45px')", 45., 20.),
            (
                "document.getElementById('stage').style.setProperty('--y','50px')",
                45.,
                50.,
            ),
            ("card.setProperty('--x','140px')", 140., 50.),
            (
                "document.getElementById('stage').style.removeProperty('--y')",
                140.,
                20.,
            ),
            ("card.removeProperty('--x')", 30., 20.),
        ] {
            let stats = edit(&mut page, script);
            expect_move_only(stats);
            expect_card(&page, x, y);
        }
        // 同一个变量也影响后代尺寸时必须重排，更新命中与行内内容。
        edit(
            &mut page,
            "document.getElementById('label').style.width='var(--x,80px)'",
        );
        let resized = edit(&mut page, "card.setProperty('--x','50px')");
        assert!(resized.relayout_nodes > 0);
        assert_eq!(page.rect("label")[2], 50.);
    });
}

#[test]
fn absolute_percentage_size_and_offsets_use_the_containing_block() {
    on_page(|| {
        let mut page = scene("position:absolute; width:25%; height:25%; left:5%; top:10%");
        page.expect_rects(&[("card", [20., 24., 100., 60.])]);
        for (script, x, y) in [
            ("card.left='50%'; card.top='25%'", 200., 60.),
            (
                "card.left='auto'; card.top='auto'; card.right='10%'; card.bottom='25%'",
                260.,
                120.,
            ),
            ("card.right='-5%'; card.bottom='-10%'", 320., 204.),
            ("card.right='70%'; card.bottom='65%'", 20., 24.),
        ] {
            expect_move_only(edit(&mut page, script));
            page.expect_rects(&[("card", [x, y, 100., 60.])]);
            page.expect_hits(&[(x + 65., y + 28., "card")]);
        }
    });
}

fn sibling_cards() -> Laid {
    lay_out(
        r#"<style>
            body { margin:0 }
            #stage { position:relative; width:400px; height:240px; background:silver }
            #stage > div { position:absolute; width:100px; height:40px; background:red }
            #a { left:20px; top:10px }
            #b { left:150px; top:80px }
            #c { left:270px; top:150px }
        </style>
        <div id="stage"><div id="a">A</div><div id="b">B</div><div id="c">C</div></div>"#,
        "function moveCard(id, x, y) {
            const style = document.getElementById(id).style;
            style.left = x + 'px';
            style.top = y + 'px';
        }",
    )
}

#[test]
fn sibling_moves_extend_and_retract_shared_edges_in_one_update() {
    on_page(|| {
        let mut page = sibling_cards();
        let inside = [(110., 40., "a"), (240., 110., "b"), (360., 180., "c")];
        page.expect_extent("stage", [400., 240.]);
        page.expect_hits(&inside);

        // a 和 b 共同撑开右边，b 和 c 共同撑开下边。分开按旧兄弟位置
        // 计算回缩会错误地认为每条边都还有另一个盒子在维持。
        expect_move_only(edit(
            &mut page,
            "moveCard('a',470,60); moveCard('b',470,300); moveCard('c',180,300)",
        ));
        page.expect_extent("stage", [570., 340.]);
        page.expect_rects(&[
            ("a", [470., 60., 100., 40.]),
            ("b", [470., 300., 100., 40.]),
            ("c", [180., 300., 100., 40.]),
        ]);
        page.expect_hits(&[
            (110., 40., "stage"),
            (240., 110., "stage"),
            (360., 180., "stage"),
            (560., 90., "a"),
            (560., 330., "b"),
            (270., 330., "c"),
        ]);

        expect_move_only(edit(
            &mut page,
            "moveCard('c',270,150); moveCard('b',150,80); moveCard('a',20,10)",
        ));
        page.expect_extent("stage", [400., 240.]);
        page.expect_hits(&inside);
    });
}

#[test]
fn sibling_moves_with_one_width_change_still_reflow() {
    on_page(|| {
        let mut page = sibling_cards();
        let stats = edit(
            &mut page,
            "moveCard('a',40,150); moveCard('b',240,20); moveCard('c',180,100);
             document.getElementById('b').style.width='190px'",
        );
        assert!(stats.relayout_nodes > 0, "{stats:?}");
        page.expect_rects(&[
            ("a", [40., 150., 100., 40.]),
            ("b", [240., 20., 190., 40.]),
            ("c", [180., 100., 100., 40.]),
        ]);
        page.expect_extent("stage", [430., 240.]);
        page.expect_hits(&[(110., 40., "stage"), (420., 50., "b"), (270., 130., "c")]);
    });
}
