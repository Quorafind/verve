//! 连续缩放沿用同一个引擎。每一步都用当次快照从零布局，避免往返后沿用旧尺寸的结果。

mod common;

use common::incremental::{Tables, carets_agree, engine, run, same, wheel_agrees};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;
use verve_layout::UpdateStats;

fn step(page: &mut Laid, size: (f32, f32), script: &str) -> (UpdateStats, usize) {
    if !script.is_empty() {
        run(&mut page.runtime, script);
    }
    page.document
        .set_viewport(&mut page.runtime, size.0, size.1);
    let update = page.document.update();
    assert_eq!(update.snapshot.viewport, size);
    let mut fresh = engine();
    let cold = fresh.update_with_stats(&update.snapshot, &Changes::default());
    let stats = page
        .engine
        .update_geometry(&update.snapshot, &update.changes);
    // 页面在绘制前就可以同步读几何和滚动量。
    assert_eq!(
        page.engine.scroll_offsets(),
        fresh.scroll_offsets(),
        "{size:?}"
    );
    Tables::of(&page.engine)
        .agree(&fresh)
        .unwrap_or_else(|why| panic!("before paint {size:?}, {script}: {why}"));
    let _ = page.engine.ensure_display_list();
    same(&page.engine, &fresh)
        .and_then(|()| carets_agree(&page.document, &page.engine, &fresh))
        .and_then(|()| wheel_agrees(&page.engine))
        .unwrap_or_else(|why| panic!("after paint {size:?}, {script}: {why}"));
    for (_, rect) in fresh.rects() {
        let x = rect.x + rect.width * 0.5;
        let y = rect.y + rect.height * 0.5;
        if (0.0..size.0).contains(&x) && (0.0..size.1).contains(&y) {
            assert_eq!(
                page.engine.hit_test(x, y),
                fresh.hit_test(x, y),
                "hit ({x}, {y}) at {size:?}, {script}"
            );
        }
    }
    page.snapshot = update.snapshot;
    (stats, cold.relayout_nodes)
}

#[test]
fn resizing_after_moves_and_opacity_keeps_the_tree_and_the_latest_position() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
            body {margin:0} main {position:relative;width:400px;height:240px}
            #card {position:absolute;left:9px;top:12px;width:100px;height:40px;background:red}
            p {margin:0;width:90px;font:10px sans-serif}
            </style><main><div id="card">move me</div></main><section></section>"#,
            "const card=document.getElementById('card').style;
             document.querySelector('section').innerHTML='<p>stable text</p>'.repeat(40)",
        );
        step(&mut page, (720., 450.), "");
        let (moved, _) = step(&mut page, (720., 450.), "card.left='42px';card.top='24px'");
        assert!(
            moved.moved && !moved.full && moved.relayout_nodes == 0,
            "{moved:?}"
        );
        let (resize, total) = step(&mut page, (721., 450.), "");
        assert!(
            !resize.full && resize.relayout_nodes < total / 2,
            "{resize:?} of {total}"
        );
        assert_eq!(page.rect("card"), [42., 24., 100., 40.]);
        let (faded, _) = step(&mut page, (721., 450.), "card.opacity='.6'");
        assert!(!faded.full && faded.relayout_nodes == 0, "{faded:?}");
        let (resize, total) = step(&mut page, (720., 444.), "");
        assert!(
            !resize.full && resize.relayout_nodes < total / 2,
            "{resize:?} of {total}"
        );
        assert_eq!(page.rect("card"), [42., 24., 100., 40.]);
    });
}

#[test]
fn container_feedback_uses_the_element_not_anonymous_line_wrappers() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
              #panel { container-type:inline-size; display:flex; width:300px; height:90px;
                       padding:12px; border:3px solid }
              #two {container-type:size; width:50px; height:20px}
              #hidden {container-type:size; display:none}
              @media (max-width:690px) { #panel {width:245px} #two {container-type:normal} }
            </style>
            <div id="panel">alpha<div id="two"></div>beta</div><div id="hidden"></div>"#,
            "",
        );
        let panel = page.node("panel");
        let two = page.node("two");
        for (width, expected) in [(720., 300.), (680., 245.), (721., 300.)] {
            step(&mut page, (width, 500.), "");
            let mut measured = page.engine.size_container_rects();
            measured.sort_by_key(|&(id, _)| id);
            let mut want = vec![(panel, [expected, 90.])];
            if width > 690. {
                want.push((two, [50., 20.]));
            }
            want.sort_by_key(|&(id, _)| id);
            assert_eq!(measured, want, "viewport {width}");
        }
    });
}

#[test]
fn anonymous_lines_propagate_a_changed_wrapper_to_its_flex_items() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
              body {margin:0}
              #wrapper {display:contents}
              #wrapper span {display:inline-block; width:45px; height:22px}
              @media (max-width:700px) { #wrapper {display:flex; gap:28px} }
            </style>
            <div>text<span id="wrapper"><span id="a">A</span><span id="b">B</span></span><div>tail</div></div>"#,
            "",
        );
        for width in [800., 650., 651., 800., 650.] {
            let (stats, _) = step(&mut page, (width, 460.), "");
            if width < 700. {
                assert!(!stats.full, "{stats:?}");
                assert_eq!(page.rect("b")[0] - page.rect("a")[0], 73.);
            }
        }
    });
}

#[test]
fn font_only_changes_update_text_em_lengths_controls_and_column_gaps() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
              body {margin:0}
              main {font:12px/1.25 sans-serif;width:440px}
              #plain {width:107px; padding:4px; border:1px solid}
              #unit {width:7em; padding-left:calc(1em + 2px)}
              #cols {column-count:2; column-gap:normal; width:300px}
              #cols div {height:28px}
              input {font-size:inherit}
              @media (max-width:700px) {main {font-size:20px}}
            </style><main>
              <div id="plain">Several words wrap as their font size changes.</div>
              <div id="unit">relative</div>
              <div id="cols"><div>one</div><div>two</div></div>
              <input value="sample">
            </main>"#,
            "",
        );
        for (width, em) in [(730., 12.), (680., 20.), (700., 20.), (720., 12.)] {
            step(&mut page, (width, 400.), "");
            assert_eq!(page.rect("unit")[2], 8. * em + 2.);
            assert_eq!(page.rect("plain")[2], 117.);
        }
    });
}

#[test]
fn pure_dimensions_rewrap_plain_and_anonymous_lines() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
              body{margin:0;font:14px sans-serif}
              #holder,#para{width:45vw}
              #holder > div{height:18px}
            </style>
            <div id="holder">first two words then more text<div></div>last few longer words</div>
            <div id="para">A paragraph with enough text to wrap differently.</div>"#,
            "",
        );
        let mut heights = Vec::new();
        for w in [820., 450., 290., 430., 820.] {
            let (stats, _) = step(&mut page, (w, 500.), "");
            assert!(!stats.full, "{stats:?}");
            heights.push(page.rect("holder")[3] + page.rect("para")[3]);
        }
        assert!(heights[2] > heights[0]);
        assert_eq!(heights[0], heights[4]);
    });
}

#[test]
fn local_text_and_size_patches_survive_the_next_viewport_change() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
            main {width:420px;position:relative}
            #card {width:180px;height:46px;background:blue}
            #label {width:120px;font:12px sans-serif}
            #fixed {position:absolute;left:4px;right:95%;width:auto;height:31px}
            section p {margin:0;height:15px;width:115px}
            </style><main><div id="card"></div><div id="label">before</div><div id="fixed"></div></main>
            <section></section>"#,
            "document.querySelector('section').innerHTML='<p>stable</p>'.repeat(56)",
        );
        step(&mut page, (700., 490.), "");
        let edits = [
            "document.querySelector('#label').firstChild.data='changed words'",
            "document.querySelector('#card').style.width='141px'",
            "document.querySelector('#label').style.width='91px'",
            "document.querySelector('#fixed').style.height='47px'",
        ];
        for (i, edit) in edits.iter().enumerate() {
            let w = 700. + i as f32;
            let (local, _) = step(&mut page, (w, 490.), edit);
            assert!(!local.full, "{edit} {local:?}");
            let (resize, total) = step(&mut page, (w + 1., 490.), "");
            assert!(
                !resize.full && resize.relayout_nodes < total / 2,
                "after {edit} {resize:?} out of {total}"
            );
        }
        assert_eq!(page.rect("card")[2], 141.);
        assert_eq!(page.rect("label")[2], 91.);
        assert_eq!(page.rect("fixed")[3], 47.);
    });
}

#[test]
fn independent_grid_avoids_rewrapping_all_tracks_when_only_height_changes() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body {margin:0}
                main {display:grid; grid-auto-flow:column; width:max-content;
                      padding:0 7px; border:1px solid; font:10px sans-serif}
                article {display:grid; grid-row:1/span 2; grid-template-rows:subgrid}
                p {margin:0; overflow-wrap:anywhere}
                #last {height:20vh}
                @media (width < 690px) { main {font-size:14px} }
            </style><main id="grid"></main><div id="last"></div>"#,
            "document.getElementById('grid').innerHTML =
                '<article><p>the quick brown fox</p><p>over a log</p></article>'.repeat(16)",
        );
        let original = page.rect("grid");
        for height in [444., 521., 543.] {
            let (stats, total) = step(&mut page, (800., height), "");
            assert!(
                !stats.full && stats.relayout_nodes < total / 2,
                "{stats:?}, total={total}"
            );
            assert_eq!(page.rect("grid"), original);
        }
        step(&mut page, (657., 543.), "");
        assert!(page.rect("grid")[2] > original[2]);
        step(&mut page, (800., 543.), "");
        assert_eq!(page.rect("grid"), original);
        step(
            &mut page,
            (801., 544.),
            "document.querySelector('p').textContent = 'a much longer first line than before'",
        );
        assert!(page.rect("grid")[2] > original[2]);
    });
}

#[test]
fn grid_intrinsic_width_honors_padding_and_parent_dependent_limits() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body {margin:0}
                main {display:grid; box-sizing:border-box; width:max-content;
                      grid-template-columns:53px 77px; padding:0 8px; border:1px solid}
                #min {box-sizing:content-box; width:min-content}
                #bound {max-width:20%; padding:0 1%}
                #tracks {grid-template-rows:44px 19px}
                article {display:grid; grid-row:1/3; grid-template-rows:subgrid}
                @media (width < 700px) { #max {padding:0 12px} }
            </style>
            <main id="max"></main><main id="min"></main><main id="bound"></main>
            <main id="tracks"><article><div></div><div id="tail"></div></article></main>"#,
            "",
        );
        for w in [745., 605., 823., 541., 600., 694., 860.] {
            step(&mut page, (w, 411.), "");
            assert_eq!(page.rect("max")[2], if w < 700. { 156. } else { 148. });
            assert_eq!(page.rect("min")[2], 148.);
            assert!(page.rect("bound")[2] <= w * 0.2 + 0.01);
            assert_eq!(page.rect("tail")[3], 19.);
        }
    });
}

#[test]
fn sibling_padding_uses_the_remaining_space_after_intrinsic_grid_width() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                html,body{margin:0}
                main{display:flex; font:10px sans-serif; width:100%}
                #grid{display:grid; width:min-content; flex:none}
                aside{flex:1}
                #pad{padding-top:50%}
            </style><main><div id="grid"><div>hello hello hello hello</div></div>
            <aside id="remaining"><div id="pad"></div></aside></main>"#,
            "",
        );
        for width in [800., 651., 452., 716.] {
            step(&mut page, (width, 500.), "");
            let remaining = width - page.rect("grid")[2];
            assert_eq!(page.rect("grid")[2], 25.);
            assert_eq!(page.rect("remaining")[2], remaining);
            assert_eq!(page.rect("pad")[3], remaining / 2.);
        }
    });
}

#[test]
fn stable_fixed_size_subtree_survives_distinct_widths_and_return() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #fixed { width:200px; height:240px }
                #fixed div { width:180px; height:24px }
                #fluid { width:50%; height:36px; background:blue }
            </style><div id="fixed"></div><div id="fluid"></div>"#,
            "document.getElementById('fixed').innerHTML =
                '<div><div>Stable text</div></div>'.repeat(8)",
        );
        for width in [810., 904., 752., 630., 798., 800.] {
            let (stats, total) = step(&mut page, (width, 600.), "");
            assert!(
                !stats.full && stats.relayout_nodes < total,
                "{width}: {stats:?}, total={total}"
            );
            page.expect_rects(&[
                ("fixed", [0., 0., 200., 240.]),
                ("fluid", [0., 240., width / 2., 36.]),
            ]);
            page.expect_hits(&[(width / 2. - 2., 255., "fluid")]);
        }
    });
}

#[test]
fn responsive_flex_grid_and_text_stay_current_across_edits() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0; font:16px sans-serif }
                main { display:grid; grid-template-columns:25% 1fr; gap:2vw }
                aside { height:15vh; background:blue }
                section { display:flex; flex-wrap:wrap; gap:8px }
                article { width:calc(50% - 8px); background:orange }
                @media (max-width:740px) {
                    main { grid-template-columns:1fr }
                    article { width:100% }
                }
            </style><main><aside>Menu</aside><section>
                <article id="title">Title</article><article id="other">Other</article>
            </section></main>"#,
            "const titleBox = document.getElementById('title');",
        );
        step(&mut page, (950., 630.), "");
        step(&mut page, (739., 510.), "");
        step(
            &mut page,
            (739., 510.),
            "titleBox.firstChild.data = 'Long line of text '.repeat(12)",
        );
        step(&mut page, (740., 650.), "titleBox.style.padding = '6px'");
        step(
            &mut page,
            (741., 650.),
            "const extra = document.createElement('article');
             extra.textContent = 'New item'; titleBox.parentNode.append(extra)",
        );
        step(
            &mut page,
            (950., 630.),
            "document.getElementById('other').remove()",
        );
        step(&mut page, (800., 600.), "");
    });
}

#[test]
fn resize_clamps_scrolled_content_and_updates_viewport_anchored_boxes() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #port { overflow:auto; width:50vw; height:50vh }
                #content { width:760px; height:500px; background:orange }
                #badge { position:fixed; right:10px; bottom:10px; width:60px; height:30px; background:blue }
            </style><div id="port"><div id="content">Scrollable text</div></div><div id="badge"></div>"#,
            "",
        );
        let port = page.node("port");
        page.document
            .set_scroll_offsets(&mut page.runtime, [(port, [300., 180.])]);
        for (width, height, offset) in [
            (720., 540., [300., 180.]),
            (1000., 760., [260., 120.]),
            (1560., 1040., [0., 0.]),
            (800., 600., [0., 0.]),
        ] {
            step(&mut page, (width, height), "");
            assert_eq!(page.engine.scroll_offset(port), offset);
            page.expect_rects(&[("badge", [width - 70., height - 40., 60., 30.])]);
            page.expect_hits(&[(width - 30., height - 20., "badge")]);
            // 将夹紧后的真实偏移送回文档，避免缩小时旧请求又把页面滚走。
            page.document
                .set_scroll_offsets(&mut page.runtime, [(port, offset)]);
        }
    });
}

#[test]
fn absolute_child_leaving_grid_uses_its_new_static_position() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #host { display:grid; position:relative; width:360px; height:120px;
                        grid-template-columns:120px 240px }
                #wrapper { display:contents }
                #target { position:absolute; grid-column:2 / 3; top:10px;
                          width:40px; height:24px; background:blue }
                @media (max-width:700px) {
                    #host { display:block }
                    #wrapper { display:block; margin-left:30px; height:80px }
                }
            </style><div id="host"><div id="wrapper"><div id="target"></div></div></div>"#,
            "",
        );
        // 同一 DOM 节点从第二列变为普通块的跨父绝对定位后代。
        // 自动横向位置来自新占位盒，不能再减去上次网格列的起点。
        for width in [620., 840., 660., 800.] {
            step(&mut page, (width, 600.), "");
        }
    });
}

fn boxless_scene(css: &str, content: &str) -> Laid {
    let html = format!(
        r#"<style>
            body {{ margin:0; font:14px/20px sans-serif }}
            #stable {{ width:180px; height:100px }}
            #stable div {{ width:160px; height:20px }}
            #flow {{ position:relative; width:360px }}
            {css}
        </style><div id="stable"></div><div id="flow">{content}</div>"#
    );
    lay_out(
        &html,
        "document.getElementById('stable').innerHTML =
            '<div><div>Independent</div></div>'.repeat(5)",
    )
}

fn check_box_change(page: &mut Laid, width: f32) {
    let (stats, total) = step(page, (width, 600.), "");
    assert!(
        !stats.full && stats.relayout_nodes < total,
        "{width}: {stats:?}, total={total}"
    );
    page.expect_rects(&[("stable", [0., 0., 180., 100.])]);
}

#[test]
fn contents_children_change_containing_block_when_a_wrapper_gains_a_box() {
    on_page(|| {
        let mut page = boxless_scene(
            "#wrap { display:contents; position:relative; width:200px }
             #child { width:50%; flex:none; background:silver }
             #pin { position:absolute; right:0; top:3px; width:20px; height:12px; background:blue }
             @media (max-width:779px) { #wrap { display:grid; grid-template-columns:1fr } }
             @media (max-width:749px) { #wrap { display:flex } }
             @media (max-width:699px) { #wrap { display:block } }",
            r#"Leading text<div id="wrap"><div id="child">Words that wrap onto more lines</div><div id="pin"></div></div>Following text"#,
        );
        // 每一种布局都从同一无盒状态进入，再回到无盒状态。
        for width in [660., 810., 720., 820., 760., 800.] {
            check_box_change(&mut page, width);
            let boxed = width < 780.;
            assert_eq!(page.engine.rect(page.node("wrap")).is_some(), boxed);
            assert_eq!(page.rect("child")[2], if boxed { 100. } else { 180. });
            let [x, y, ..] = page.rect("pin");
            assert_eq!(x, if boxed { 180. } else { 340. });
            page.expect_hits(&[(x + 5., y + 5., "pin")]);
        }
    });
}

#[test]
fn revealing_a_block_splits_anonymous_lines_and_moves_following_siblings() {
    on_page(|| {
        let mut page = boxless_scene(
            "#extra { display:none; width:50%; height:60px; background:orange }
             #extra::before { content:'new line'; display:block }
             #tail { height:18px; background:blue }
             #flow::before { content:'start ' }
             @media (max-width:700px) { #extra { display:block } }",
            r#"<span>before</span><div id="extra">middle</div><span>after</span><div id="tail"></div>"#,
        );
        let original = page.rect("tail");
        for width in [700., 701., 630., 800.] {
            check_box_change(&mut page, width);
            let shown = width <= 700.;
            assert_eq!(page.engine.rect(page.node("extra")).is_some(), shown);
            let tail = page.rect("tail");
            if shown {
                assert!(tail[1] >= original[1] + 60.);
                assert_eq!(page.rect("extra")[2], 180.);
                page.expect_hits(&[(170., page.rect("extra")[1] + 55., "extra")]);
            } else {
                assert_eq!(tail, original);
            }
            page.expect_hits(&[(10., tail[1] + 5., "tail")]);
        }
    });
}

#[test]
fn flipped_flex_preserves_the_static_position_of_an_absolute_child() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #host { position:relative; display:flex; writing-mode:vertical-rl;
                        direction:rtl; flex-flow:column nowrap; width:200px; height:120px }
                #pin { position:absolute; align-self:flex-start; width:20px; height:16px }
                @media (max-width:700px) { #x { margin-left:1px } }
            </style><div id="x"></div><div id="host"><div id="pin"></div></div>"#,
            "",
        );
        let pin = page.rect("pin");
        // 旁支变更使每步都要更新盒树，不能在复用时对同一条轴再次翻转。
        for width in [650., 800., 650., 800.] {
            step(&mut page, (width, 600.), "");
            assert_eq!(page.rect("x")[0], if width < 700. { 1. } else { 0. });
            assert_eq!(page.rect("pin"), pin);
        }
    });
}

#[test]
fn anonymous_lines_keep_nested_atoms_after_earlier_boxes_change_indices() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0; font:14px/20px sans-serif }
                #extra { display:none; height:40px }
                @media (max-width:700px) { #extra { display:block } }
                #lines { width:320px }
                .flex { display:inline-flex; gap:4px }
                .block { display:inline-block; padding:2px }
            </style><div id="extra"><div><b>Inserted before the lines</b></div></div>
            <div id="lines">A <span class="flex" id="first"><span>one</span><span>two</span></span> B
                <div>Separate block</div>
                C <span class="block" id="second">text <span class="flex" id="nested"><span>three</span><span>four</span></span></span> D
            </div>"#,
            "",
        );
        // 两段行内内容分属不同匿名盒。前面的子树出现时，内外两层原子都要改用新序号。
        let atoms = ["first", "second", "nested"].map(|id| (id, page.rect(id)));
        for width in [650., 800., 650., 800.] {
            step(&mut page, (width, 600.), "");
            let shift = if width < 700. { 40. } else { 0. };
            for (id, [x, y, w, h]) in atoms {
                page.expect_rects(&[(id, [x, y + shift, w, h])]);
            }
        }
    });
}

#[test]
fn min_content_height_remeasures_percentage_children_after_edits() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0; font:14px/1.25 sans-serif }
                #parent { height:240px }
                #panel { width:240px; height:75%; min-height:min-content }
                #fixed { height:40%; background:orange }
                #copy { min-height:35%; background:blue }
            </style><div id="parent"><div id="panel">
                <div id="fixed">Heading</div><div id="copy">Short copy</div>
            </div></div><div>Following block</div>"#,
            "const outerBox = document.getElementById('parent');
             const panelBox = document.getElementById('panel');
             const copyBox = document.getElementById('copy');",
        );
        let initial = page.rect("fixed");
        // 同一宽度下改变百分比基准，再让换行内容撑高容器，最后逐项还原。
        for script in [
            "outerBox.style.height = '400px'",
            "panelBox.style.width = '128px'",
            "copyBox.firstChild.data = 'Many words on several lines '.repeat(6)",
            "outerBox.style.height = '120px'",
            "copyBox.style.fontSize = '21px'",
            "panelBox.style.width = '240px'",
            "outerBox.style.height = '240px'",
            "copyBox.firstChild.data = 'Short copy'",
            "copyBox.style.fontSize = '14px'",
        ] {
            let (stats, _) = step(&mut page, (800., 600.), script);
            assert!(!stats.full, "{script}: {stats:?}");
        }
        assert_eq!(page.rect("fixed"), initial);
    });
}

#[test]
fn font_and_size_breakpoints_reflow_grid_flex_and_generated_inlines() {
    on_page(|| {
        let mut page = boxless_scene(
            r#"#flow { font-size:14px; line-height:1.25 }
               #grid { display:grid; grid-template-columns:1fr 1fr }
               #row { display:flex; flex-wrap:wrap }
               .item { width:140px }
               .label::before { content:'Prefix '; font-size:12px }
               .marker::before { content:''; display:inline-block; width:8px; height:8px; background:orange }
               @media (max-width:700px) {
                   #flow { width:260px; font-size:20px }
                   .item { width:152px }
                   .label::before { font-size:18px }
                   .marker::before { width:24px; height:18px }
               }"#,
            r#"<div id="grid"><div class="label">Grid text wraps here</div><div class="marker">Cell</div></div>
               <div id="row"><div class="item">First flex item</div><div class="item">Second flex item</div></div>
               <div>Ordinary <span>nested <span class="label">inline text</span></span>
                   <span class="marker">after marker</span></div>"#,
        );
        let wide = page.rect("row");
        for width in [650., 800., 650., 800.] {
            check_box_change(&mut page, width);
            if width < 700. {
                assert!(page.rect("row")[3] > wide[3]);
            } else {
                assert_eq!(page.rect("row"), wide);
            }
        }
    });
}

#[test]
fn explicit_grid_width_equal_to_the_intrinsic_result_survives_resize() {
    on_page(|| {
        let mut page = boxless_scene(
            "#grid { display:grid; width:max-content; font:12px sans-serif }",
            r#"<div id="grid"><div id="label">one</div></div>"#,
        );
        let short = page.rect("grid")[2];
        let edit = |page: &mut Laid, width, script: &str| {
            let (stats, _) = step(page, (width, 600.), script);
            assert!(!stats.full, "{script}: {stats:?}");
        };
        edit(
            &mut page,
            800.,
            "document.getElementById('label').firstChild.data = 'much longer grid content'",
        );
        let long = page.rect("grid")[2];
        assert!(long > short && long < page.rect("flow")[2]);
        check_box_change(&mut page, 720.);
        assert_eq!(page.rect("grid")[2], long);

        // 直接用布局实测值，避免 DOM offsetWidth 取整后不再等于临时约束。
        edit(
            &mut page,
            720.,
            &format!("document.getElementById('grid').style.width = '{long}px'"),
        );
        check_box_change(&mut page, 800.);
        assert_eq!(page.rect("grid")[2], long);
        edit(
            &mut page,
            800.,
            "document.getElementById('label').firstChild.data = 'one'",
        );
        check_box_change(&mut page, 720.);
        assert_eq!(page.rect("grid")[2], long);
        edit(
            &mut page,
            720.,
            "document.getElementById('grid').style.width = 'max-content'",
        );
        check_box_change(&mut page, 800.);
        assert_eq!(page.rect("grid")[2], short);
    });
}

#[test]
fn explicit_end_inset_replaces_the_negative_imcb_clamp_across_resize() {
    on_page(|| {
        let mut page = boxless_scene(
            "#flow { width:100%; height:40px }
             #pin { position:absolute; top:0; left:75%; right:50%; width:auto; height:24px; background:blue }",
            r#"<div id="pin"></div>"#,
        );
        // 初始两侧偏移之和超过包含块宽度，求解器把 right 临时夹到 200px。
        page.expect_rects(&[("pin", [600., 100., 0., 24.])]);
        let (stats, _) = step(
            &mut page,
            (800., 600.),
            "document.getElementById('pin').style.right = '200px'",
        );
        assert!(!stats.full, "{stats:?}");
        page.expect_rects(&[("pin", [600., 100., 0., 24.])]);
        // 跨过零宽边界后应按脚本写入的固定值计算，不能恢复最初的 50%。
        for (width, expected) in [(1000., 50.), (720., 0.), (960., 40.), (800., 0.)] {
            check_box_change(&mut page, width);
            let x = width * 0.75;
            page.expect_rects(&[("pin", [x, 100., expected, 24.])]);
            if expected > 0. {
                page.expect_hits(&[(x + expected / 2., 112., "pin")]);
            }
        }
    });
}
