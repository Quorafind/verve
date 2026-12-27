//! 视口变化时检查约束缓存。每步用同一份快照独立建树，先查同步几何，再查绘制。

mod common;

use common::incremental::{Tables, carets_agree, engine, run, same, wheel_agrees};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;

fn compare(page: &mut Laid, width: f32, height: f32) {
    page.document.set_viewport(&mut page.runtime, width, height);
    let update = page.document.update();
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    let stats = page
        .engine
        .update_geometry(&update.snapshot, &update.changes);
    let at = || format!("{width} × {height}, {stats:?}");
    assert_eq!(
        page.engine.scroll_offsets(),
        fresh.scroll_offsets(),
        "{}",
        at()
    );
    Tables::of(&page.engine)
        .agree(&fresh)
        .unwrap_or_else(|why| panic!("绘制前 {} {why}", at()));
    let _ = page.engine.ensure_display_list();
    same(&page.engine, &fresh)
        .and_then(|()| carets_agree(&page.document, &page.engine, &fresh))
        .and_then(|()| wheel_agrees(&page.engine))
        .unwrap_or_else(|why| panic!("绘制后 {} {why}", at()));
    for (_, rect) in fresh.rects() {
        let x = rect.x + rect.width * 0.5;
        let y = rect.y + rect.height * 0.5;
        if (0.0..width).contains(&x) && (0.0..height).contains(&y) {
            assert_eq!(page.engine.hit_test(x, y), fresh.hit_test(x, y), "{}", at());
        }
    }
    page.snapshot = update.snapshot;
}

const SIZES: [(f32, f32); 6] = [
    (524., 600.),
    (524., 328.),
    (923., 328.),
    (672.5, 537.25),
    (524., 600.),
    (800., 600.),
];

#[test]
fn vertical_grid_tracks_follow_both_axes_and_keep_fixed_descendants() {
    on_page(|| {
        for mode in ["vertical-rl", "vertical-lr"] {
            let html = format!(
                r#"<style>
                    html,body {{ margin:0; height:100% }}
                    main {{ display:grid; writing-mode:{mode}; width:75%; height:80%;
                            grid-template-columns:35% minmax(0,1fr);
                            grid-template-rows:40% 1fr; gap:3% }}
                    section {{ min-width:0; min-height:0; padding:2%; background:tan }}
                    #fixed {{ width:80px; height:54px; background:orange }}
                    #inset {{ position:absolute; top:12%; right:9%; width:18px; height:11px }}
                    aside {{ position:relative; writing-mode:horizontal-tb; background:teal }}
                </style><main><section>one two three four five six seven</section>
                <aside><div id="fixed">stable</div><div id="inset"></div></aside>
                <section>甲乙丙丁戊己庚</section></main>"#
            );
            let mut page = lay_out(&html, "");
            for (w, h) in SIZES {
                compare(&mut page, w, h);
                let [_, _, width, height] = page.rect("fixed");
                assert_eq!([width, height], [80., 54.]);
            }
        }
    });
}

#[test]
fn sticky_scroll_and_collapsing_margins_follow_signed_percentages() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html,body { margin:0; height:100% }
                #port { overflow:auto; width:65%; height:55% }
                #sticky { position:sticky; top:8px; background:orange; height:24px }
                section { margin:6% 0 -3% }
                p { margin:calc(18px - 5%) 0 4%; height:32px }
                #empty { margin:5% 0 -7% }
                aside { position:relative; height:730px }
                #tag { position:absolute; left:calc(22% - 70px); top:-3%;
                       width:38%; height:35px; background:blue }
            </style><div id="port"><div id="sticky">sticky</div>
            <section><p>First</p><div id="empty"></div><p>Second</p></section>
            <aside><div id="tag">Tag</div></aside></div>"#,
            "",
        );
        let port = page.node("port");
        for (w, h) in SIZES {
            page.document
                .set_scroll_offsets(&mut page.runtime, [(port, [0., 97.])]);
            compare(&mut page, w, h);
            assert_eq!(page.engine.scroll_offset(port), [0., 97.]);
        }
    });
}

#[test]
fn first_float_in_a_measured_block_moves_wrap_boundaries() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0; font:15px sans-serif }
                main { display:grid; grid-template-columns:minmax(0,1fr) max-content }
                #box { min-width:0; margin-top:9px }
                #float { float:left; width:36%; height:47px; margin:0 7px 5px 0; background:teal }
                p { margin:7px 0 -4px }
                footer { clear:both; height:15px; background:silver }
            </style><main><article id="box"><div><div id="float"></div></div>
            <p>one two three four five six seven eight nine ten eleven twelve thirteen
            fourteen fifteen sixteen seventeen eighteen nineteen twenty</p>
            <footer></footer></article><aside>fixed side</aside></main>"#,
            "",
        );
        for (w, h) in SIZES {
            compare(&mut page, w, h);
        }
        run(
            &mut page.runtime,
            "document.getElementById('float').style.height = '81px'",
        );
        for (w, h) in SIZES {
            compare(&mut page, w, h);
        }
    });
}

#[test]
fn nested_atoms_keep_independent_measurements_across_repeated_widths() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0; font:14px sans-serif }
                main { display:grid; grid-template-columns:minmax(0,1fr) 28%; width:80% }
                article { min-width:0 }
                #outer { display:inline-block; max-width:77%; padding:2% }
                #inner { display:inline-flex; width:65%; align-items:baseline; gap:3% }
                #leaf { min-width:0; margin-left:-2%; background:orange }
                em { display:inline-block; width:38%; padding-right:4% }
            </style><main><article>start <span id="outer">before
            <span id="inner"><span id="leaf">small medium longer words</span>
            <span>next</span></span><em>one two three</em> after</span> end</article>
            <aside>other column</aside></main>"#,
            "",
        );
        // 多次探测不同宽度后修改叶节点，再逆序返回，不能重用编辑前的测量。
        let sizes = (0..16).map(|n| (460. + n as f32 * 23.25, 540.));
        for (w, h) in sizes.clone() {
            compare(&mut page, w, h);
        }
        run(
            &mut page.runtime,
            "document.getElementById('leaf').firstChild.data = 'replacement text '.repeat(4)",
        );
        for (w, h) in sizes.rev() {
            compare(&mut page, w, h);
        }
    });
}

#[test]
fn horizontal_leaf_padding_follows_grid_writing_mode_changes() {
    on_page(|| {
        // 网格物理宽高固定。切换父级书写方向后，子项的百分比基准随行内轴改变。
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                main { display:grid; width:340px; height:200px;
                       grid-template-columns:100%; grid-template-rows:100% }
                #leaf { writing-mode:horizontal-tb; padding:10%; min-width:0;
                        min-height:0; background:tan; font:16px/20px sans-serif }
                @media (max-width:700px) { main { writing-mode:vertical-rl } }
                @media (max-width:550px) { main { writing-mode:vertical-lr } }
            </style><main><div id="leaf">one two three four five six seven eight
            nine ten eleven twelve thirteen fourteen</div></main>"#,
            "",
        );
        for width in [840., 650., 510., 840., 510., 650., 840.] {
            compare(&mut page, width, 480.);
        }
    });
}

#[test]
fn horizontal_flex_leaves_distinguish_wrap_width_and_percentage_height() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html,body { height:100%; margin:0 }
                main { display:flex; align-items:baseline; width:80%; height:75%;
                       font:16px/20px sans-serif }
                #auto { flex:1 1 auto; min-width:0; padding:2%; background:tan }
                #sized { flex:0 0 120px; height:50%; background:teal }
            </style><main><div id="auto">one two three four five six seven eight
            nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen</div>
            <div id="sized">height follows parent</div></main>"#,
            "",
        );
        compare(&mut page, 520., 640.);
        let narrow = page.rect("auto")[3];
        let tall = page.rect("sized")[3];
        compare(&mut page, 520., 384.);
        assert_eq!(page.rect("auto")[3], narrow);
        assert!(page.rect("sized")[3] < tall);
        compare(&mut page, 960., 384.);
        assert!(page.rect("auto")[3] < narrow);
        compare(&mut page, 960., 640.);
        assert_eq!(page.rect("sized")[3], tall);
        compare(&mut page, 520., 640.);
        assert_eq!(page.rect("auto")[3], narrow);
    });
}

#[test]
fn fixed_opposing_insets_recover_after_negative_containing_block() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #fixed { position:fixed; left:10px; width:20px; top:240px;
                         bottom:240px; background:teal }
            </style><div id="fixed"></div>"#,
            "",
        );
        // 高度不足时临时放松的 bottom 不能变成下一轮的原始样式。
        for (width, height) in [
            (800., 300.),
            (800., 700.),
            (800., 360.),
            (800., 480.),
            (800., 700.),
            (580., 700.),
        ] {
            compare(&mut page, width, height);
            if height > 480. {
                assert_eq!(page.rect("fixed"), [10., 240., 20., height - 480.]);
            }
        }
    });
}

#[test]
fn orthogonal_atom_tracks_percentage_height_then_width() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html,body { margin:0; height:100% }
                #holder { height:50%; width:60%; font:16px/20px sans-serif }
                #atom { display:inline-block; writing-mode:vertical-rl; height:75%;
                        vertical-align:top; background:tan }
            </style><div id="holder">before <span id="atom">one two three four five
            six seven eight nine ten eleven twelve</span> after the vertical text</div>"#,
            "",
        );
        for (width, height) in [
            (800., 320.),
            (800., 720.),
            (800., 400.),
            (400., 400.),
            (400., 720.),
            (800., 320.),
        ] {
            compare(&mut page, width, height);
            assert_eq!(page.rect("holder")[3], height / 2.);
        }
    });
}

#[test]
fn height_only_resize_skips_unrelated_fixed_size_rows() {
    on_page(|| {
        const ROWS: usize = 64;
        let html = format!(
            "<style>body {{ margin:0 }} section {{ width:320px; height:32px }}</style>{}",
            "<section>stable text</section>".repeat(ROWS)
        );
        let mut page = lay_out(&html, "");
        for height in [360., 720., 480., 360.] {
            compare(&mut page, 800., height);
            let stats = page.engine.stats();
            assert!(!stats.full && stats.relayout_nodes < ROWS / 2, "{stats:?}");
        }
        compare(&mut page, 560., 360.);
    });
}
