//! How big boxes come out: replaced elements, shrink-to-fit floats, flex items and tables,
//! `calc()`, `min()`, `max()` and `clamp()`, the intrinsic width keywords, auto margins on an
//! absolute box, and layouts that settle in a later pass.

use super::page;
use crate::common::on_page;

#[test]
fn flex_basis_content_distinguishes_main_axis_percentages_from_auto() {
    on_page(|| {
        let page = page(
            r#"<div style="display:flex;flex-direction:column">
                 <div style="flex:1 1 content;height:100px;min-height:0">
                   <div id="content-full" style="height:100%;width:50px"></div>
                 </div>
               </div>
               <div style="display:flex;flex-direction:column">
                 <div style="flex:1 1 auto;height:100px;min-height:0">
                   <div id="auto-full" style="height:100%;width:50px"></div>
                 </div>
               </div>
               <div style="display:flex">
                 <div style="flex:1 1 content;height:100px;min-height:0">
                   <div id="row-cross" style="height:100%;width:50px"></div>
                 </div>
               </div>
               <div style="display:flex;flex-direction:column">
                 <div style="flex:1 1 content;height:200px;min-height:0">
                   <div style="height:50px;width:50px"></div>
                   <div id="content-half" style="height:50%;width:50px"></div>
                 </div>
               </div>"#,
        );
        assert_eq!(page.rect("content-full")[3], 0.);
        assert_eq!(page.rect("auto-full")[3], 100.);
        assert_eq!(page.rect("row-cross")[3], 100.);
        assert_eq!(page.rect("content-half")[3], 0.);
    });
}

#[test]
fn flex_basis_content_percentages_use_a_definite_flex_container() {
    on_page(|| {
        let page = page(
            r#"<div style="display:flex;flex-direction:column;height:200px">
                 <div id="item" style="flex:1 1 content;height:100px;min-height:0">
                   <div id="child" style="height:50%;width:50px"></div>
                 </div>
               </div>"#,
        );
        assert_eq!(page.rect("item")[3], 200.);
        assert_eq!(page.rect("child")[3], 100.);
    });
}

#[test]
fn percentage_flex_basis_uses_content_only_when_its_container_is_indefinite() {
    on_page(|| {
        let page = page(
            r#"<div style="display:flex;flex-direction:column">
                 <div id="indefinite-item" style="flex:0 1 50%;height:100px;min-height:0">
                   <div id="indefinite-child" style="height:50%"></div>
                   <div style="height:40px"></div>
                 </div>
               </div>
               <div style="display:flex;flex-direction:column;height:200px">
                 <div id="definite-item" style="flex:0 1 50%;height:80px;min-height:0">
                   <div id="definite-child" style="height:50%"></div>
                 </div>
               </div>"#,
        );
        assert_eq!(page.rect("indefinite-item")[3], 40.);
        assert_eq!(page.rect("indefinite-child")[3], 0.);
        assert_eq!(page.rect("definite-item")[3], 100.);
        assert_eq!(page.rect("definite-child")[3], 50.);
    });
}

#[test]
fn column_flex_replaced_item_cross_axis_minimum_overrides_maximum() {
    on_page(|| {
        let page = page(
            r#"<div style="display:flex;flex-direction:column;height:10px">
                 <img id="conflict" style="min-width:10px;max-width:5px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100' height='100'/%3E">
               </div>
               <div style="display:flex;flex-direction:column;height:10px">
                 <img id="maximum" style="max-width:5px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100' height='100'/%3E">
               </div>"#,
        );
        assert_eq!(page.rect("conflict")[2..], [10., 10.]);
        assert_eq!(page.rect("maximum")[2..], [5., 5.]);
    });
}

#[test]
fn replaced_elements_have_their_intrinsic_sizes() {
    on_page(|| {
        let page = page(
            r#"<canvas id="cv"></canvas><img id="im" width="40" height="20"><canvas id="c2" width="64"></canvas>"#,
        );
        assert_eq!(page.rect("cv")[2..], [300., 150.]);
        assert_eq!(page.rect("im")[2..], [40., 20.]);
        assert_eq!(page.rect("c2")[2..], [64., 150.]);
    });
}

/// A wrapping inline-block in a block of 200 px, on a page that also has a box with a percentage
/// `padding` (which makes the layout settle with a second pass): the atom is as wide as its room,
/// 200 px, and wraps. Chromium: 200 px on 3 lines (with its fonts; the lines here are the
/// measurer's). The second pass used to leave the atom at its max-content width.
#[test]
fn a_wrapping_inline_block_is_as_wide_as_its_room_when_a_percentage_forces_a_second_pass() {
    on_page(|| {
        let page = page(
            r#"<div style="padding: 5%; height: 10px">x</div>
            <div style="width: 200px; font: 14px sans-serif"><span id="ib" style="display: inline-block">one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen</span></div>"#,
        );
        let [_, _, width, height] = page.rect("ib");
        assert_eq!(width, 200., "the atom is as wide as the block it is in");
        assert!(height > 30., "and it wraps: {height} px high");
    });
}

/// A float, a block that clears it, and an absolute box with auto insets (which makes the layout
/// follow ghosts, a later pass): the block that clears starts below the float.
#[test]
fn a_block_that_clears_a_float_starts_below_it_when_a_later_pass_runs() {
    on_page(|| {
        let page = page(
            r#"<div style="padding: 5%; height: 10px">x</div>
            <div style="position: relative"><div id="f" style="float: left; width: 50px; height: 100px"></div>
            <div id="after" style="clear: both; height: 20px"></div>
            <div style="position: absolute; width: 10px; height: 10px"></div></div>"#,
        );
        let float = page.rect("f");
        let after = page.rect("after");
        assert_eq!(
            after[1],
            float[1] + float[3],
            "#after starts below the float"
        );
    });
}

#[test]
fn absolute_auto_margins_resolve_to_zero_when_an_inset_on_that_axis_is_auto() {
    on_page(|| {
        let page = page(
            r#"<div style="position:relative;width:200px;height:40px">
                 <div id="right_mid" style="position:absolute;top:0;bottom:0;right:2px;width:28px;height:20px;margin:auto"></div>
                 <div id="both_mid" style="position:absolute;top:0;bottom:0;left:0;right:0;width:28px;height:20px;margin:auto"></div>
               </div>"#,
        );
        // Right-aligned (`200 - 2 - 28 = 170`), vertically centred (`(40 - 20) / 2 = 10`).
        assert_eq!(page.rect("right_mid"), [170., 10., 28., 20.]);
        // Both horizontal insets given: centred on both axes (`(200 - 28) / 2 = 86`).
        assert_eq!(page.rect("both_mid"), [86., 10., 28., 20.]);
    });
}

#[test]
fn fixed_menu_with_flex_zero_basis_items_fits_its_full_label_width() {
    on_page(|| {
        let page = page(
            r#"<style>
                 .menu { position:fixed; left:40px; top:20px; display:flex; flex-direction:column; overflow:hidden; border:1px solid #ccc; }
                 .scroll { display:flex; flex-direction:column; overflow:hidden; padding:6px; }
                 .item { display:flex; align-items:center; gap:8px; padding:4px 8px; white-space:nowrap; font-size:16px; }
                 .icon { flex:0 1 auto; width:16px; height:16px; }
                 .title { flex:1 0 0; }
               </style>
               <div id="menu" class="menu">
                 <div class="scroll">
                   <div>
                     <div id="row" class="item">
                       <div id="icon" class="icon"></div>
                       <div id="title" class="title">Open in new tab</div>
                     </div>
                   </div>
                 </div>
               </div>"#,
        );
        let menu = page.rect("menu");
        let icon = page.rect("icon");
        let title = page.rect("title");
        // Headless measurer: 15 chars * 8px = 120px title; icon 16 + gap 8 + title 120 + item pad 16 + scroll pad 12 + border 2 = 174px.
        assert!(
            (icon[2] - 16.).abs() < 0.1,
            "icon must not collapse: {icon:?}"
        );
        assert!(
            title[2] >= 119. && title[2] <= 121.,
            "title width: {title:?}"
        );
        assert!(
            (menu[2] - 174.).abs() < 1.,
            "menu must shrink-to-fit full label width, got {menu:?}"
        );
    });
}

#[test]
fn floated_nav_pills_with_block_links_shrink_to_fit_and_align_right() {
    on_page(|| {
        let page = page(
            r##"<style>
                 body { margin: 0; font-size: 16px; }
                 [class*="span"] { float: left; margin-left: 20px; }
                 .span15 { width: 600px; }
                 @media (min-width: 768px) and (max-width: 979px) {
                   .span15 { float: none; display: block; width: auto; margin-left: 180px; }
                 }
                 .filters { float: right; margin: 0; padding: 0; list-style: none; }
                 .nav-pills:before, .nav-pills:after { display: table; content: ""; }
                 .nav-pills:after { clear: both; }
                 .nav-pills > li { float: left; }
                 .nav-pills > li > a { display: block; padding: 8px 12px; margin-right: 2px; line-height: 14px; }
               </style>
               <div id="wrap" class="span15">
                 <ul id="filters" class="filters nav-pills">
                   <li id="li0"><a id="a0" href="#">top 10</a></li>
                   <li id="li1"><a id="a1" href="#">top 20</a></li>
                   <li id="li2"><a id="a2" href="#">all</a></li>
                 </ul>
               </div>"##,
        );
        // Default test viewport is 800px wide, so the `@media (min-width: 768px) and (max-width: 979px)`
        // rule applies: `.span15` is `width: auto; margin-left: 180px` -> x=180, width=620, right=800.
        let wrap = page.rect("wrap");
        let filters = page.rect("filters");
        let li0 = page.rect("li0");
        let li1 = page.rect("li1");
        let li2 = page.rect("li2");
        let a0 = page.rect("a0");
        assert!(
            (wrap[0] - 180.).abs() < 0.5 && (wrap[2] - 620.).abs() < 0.5,
            "wrap={wrap:?}"
        );
        // All three floated `li` items must share one horizontal row and shrink to their block `a`.
        assert!(
            (li0[1] - li1[1]).abs() < 0.5 && (li1[1] - li2[1]).abs() < 0.5,
            "rows: {li0:?} {li1:?} {li2:?}"
        );
        assert!(
            a0[2] < 100.,
            "block link inside float must shrink-to-fit, got {a0:?}"
        );
        assert!(
            (li0[0] + li0[2] - li1[0]).abs() < 0.5,
            "li1 should follow li0: {li0:?} {li1:?}"
        );
        assert!(
            (li1[0] + li1[2] - li2[0]).abs() < 0.5,
            "li2 should follow li1: {li1:?} {li2:?}"
        );
        // Right-floated `ul.filters` must hug the right edge of `.span15` (x=800).
        let right = filters[0] + filters[2];
        assert!(
            (right - (wrap[0] + wrap[2])).abs() < 1.,
            "filters right={right}, wrap={wrap:?}"
        );
        assert!(
            filters[2] < 300.,
            "filters width should shrink to its pills, got {filters:?}"
        );
    });
}

#[test]
fn shrink_to_fit_ancestors_do_not_stretch_nested_block_leaves() {
    on_page(|| {
        let page = page(
            r#"<style>body { margin: 0; font-size: 16px; line-height: 20px; }</style>
               <div id="abs" style="position:absolute;top:0;left:0">
                 <div id="abs_child">hello</div>
               </div>
               <div style="display:flex;flex-direction:column;align-items:flex-start;width:400px">
                 <div id="flex_item"><div id="flex_child">world</div></div>
               </div>
               <div id="capped" style="float:left;max-width:24px">
                 <div id="wrapped" style="overflow-wrap:break-word">abcdefgh</div>
               </div>"#,
        );
        let abs = page.rect("abs");
        let flex_item = page.rect("flex_item");
        let capped = page.rect("capped");
        let wrapped = page.rect("wrapped");
        // HeadlessMeasurer uses 0.5em = 8px per char: "hello" / "world" = 40px, not 800px / 400px.
        assert!(
            (abs[2] - 40.).abs() < 1.,
            "abs should shrink-to-fit, got {abs:?}"
        );
        assert!(
            (flex_item[2] - 40.).abs() < 1.,
            "flex_item should shrink-to-fit, got {flex_item:?}"
        );
        // 8 chars * 8px = 64px wrapped into 24px -> 3 lines -> 60px tall.
        assert!((capped[2] - 24.).abs() < 1., "capped width: {capped:?}");
        assert!(
            wrapped[3] >= 59.,
            "wrapped block inside capped float must wrap height: {wrapped:?}"
        );
    });
}

#[test]
fn html_table_presentational_hints_center_and_auto_columns_match_hn_layout() {
    on_page(|| {
        // Hacker News has no doctype, and in quirks mode a table does not take the alignment of the
        // `<center>` it is in. Markup set on a page's body leaves the page's mode alone, so that
        // rule of the quirks sheet is written out here.
        let page = page(
            r##"<style>body { margin: 0; font-size: 16px; line-height: 20px; }
                       table { text-align: start }</style>
               <center>
                 <table id="hnmain" border="0" cellpadding="0" cellspacing="0" width="85%" bgcolor="#f6f6ef">
                   <tr>
                     <td id="bar" bgcolor="#ff6600">
                       <table id="nav" border="0" cellpadding="0" cellspacing="0" width="100%">
                         <tr>
                           <td id="logo" style="width:18px;padding-right:4px">Y</td>
                           <td id="links">Hacker News</td>
                           <td id="login" style="text-align:right">login</td>
                         </tr>
                       </table>
                     </td>
                   </tr>
                   <tr style="height:10px"></tr>
                   <tr>
                     <td>
                       <table id="list" border="0" cellpadding="0" cellspacing="0">
                         <tr>
                           <td id="rank" align="right" valign="top">1.</td>
                           <td id="vote" valign="top">^</td>
                           <td id="title">Story Title</td>
                         </tr>
                       </table>
                     </td>
                   </tr>
                 </table>
               </center>"##,
        );
        // 85% of 800px = 680px, horizontally centred inside `<center>` at x = (800 - 680) / 2 = 60.
        let main = page.rect("hnmain");
        assert!(
            (main[0] - 60.).abs() < 1. && (main[2] - 680.).abs() < 1.,
            "hnmain={main:?}"
        );
        // Presentational `bgcolor` must produce a painted background and `table` resets `<center>` text-align.
        assert_eq!(
            page.snapshot.style(page.node("bar"), "background-color"),
            Some("rgb(255, 102, 0)")
        );
        // Explicit-width logo column (22px) must not absorb free space from `<table width="100%">`.
        let logo = page.rect("logo");
        let links = page.rect("links");
        assert!(
            logo[2] <= 24.,
            "fixed logo cell should stay compact: {logo:?}"
        );
        assert!(
            (links[0] - (logo[0] + logo[2])).abs() < 1.,
            "links follow logo: {logo:?} {links:?}"
        );
        // Empty `<tr style="height:10px">` adds a 10px vertical gap before the list row.
        let bar = page.rect("bar");
        let list = page.rect("list");
        assert!(
            (list[1] - (bar[1] + bar[3]) - 10.).abs() < 1.,
            "bar={bar:?} list={list:?}"
        );
        // Auto-width inner table shrinks to its content: narrow rank & vote columns hug the title.
        let rank = page.rect("rank");
        let vote = page.rect("vote");
        let title = page.rect("title");
        assert!(
            list[2] < 200.,
            "auto-width table must shrink-to-fit: {list:?}"
        );
        assert!(
            (rank[0] - main[0]).abs() < 1.,
            "rank starts at left of table: {rank:?} {main:?}"
        );
        assert!(
            rank[2] < 30. && vote[2] < 30.,
            "narrow columns: {rank:?} {vote:?}"
        );
        assert!(
            (title[0] - (vote[0] + vote[2])).abs() < 1.,
            "title hugs vote: {vote:?} {title:?}"
        );
    });
}

#[test]
fn mixed_calc_min_max_clamp_resolve_across_block_flex_and_grid() {
    on_page(|| {
        let page = page(
            r#"<div style="width:400px">
                 <div id="lin" style="width:calc(50% - 20px);height:10px"></div>
                 <div id="neg" style="width:calc(50% - 300px);height:10px"></div>
                 <div id="min1" style="width:min(50%, 180px);height:10px"></div>
                 <div id="max1" style="width:max(20%, 100px);height:10px"></div>
                 <div id="cl1" style="width:clamp(50px, 50%, 180px);height:10px"></div>
                 <div id="nest" style="width:calc(min(50%, 200px) - 2rem);height:10px"></div>
                 <div id="vpad" style="width:100px;padding-top:calc(10% + 5px);height:10px"></div>
                 <div id="mneg" style="width:60px;margin-left:calc(10% - 30px);height:10px"></div>
                 <div style="display:flex;width:400px">
                   <div id="fx" style="flex:0 0 calc(50% - 10px);height:10px"></div>
                 </div>
                 <div style="display:grid;grid-template-columns:200px 200px;width:400px">
                   <div id="gr" style="width:calc(50% + 15px);height:10px"></div>
                 </div>
               </div>
               <div style="width:80px">
                 <div id="cl_lo" style="width:clamp(50px, 50%, 180px);height:10px"></div>
               </div>"#,
        );
        assert_eq!(page.engine.unsupported(), 0);
        assert!(
            (page.rect("lin")[2] - 180.).abs() < 0.5,
            "{:?}",
            page.rect("lin")
        );
        assert!(
            (page.rect("neg")[2] - 0.).abs() < 0.5,
            "{:?}",
            page.rect("neg")
        );
        assert!(
            (page.rect("min1")[2] - 180.).abs() < 0.5,
            "{:?}",
            page.rect("min1")
        );
        assert!(
            (page.rect("max1")[2] - 100.).abs() < 0.5,
            "{:?}",
            page.rect("max1")
        );
        assert!(
            (page.rect("cl1")[2] - 180.).abs() < 0.5,
            "{:?}",
            page.rect("cl1")
        );
        assert!(
            (page.rect("cl_lo")[2] - 50.).abs() < 0.5,
            "{:?}",
            page.rect("cl_lo")
        );
        assert!(
            (page.rect("nest")[2] - 168.).abs() < 0.5,
            "{:?}",
            page.rect("nest")
        );
        // padding-top = 10% of 400 + 5 = 45, total border-box height = 45 + 10 = 55.
        assert!(
            (page.rect("vpad")[3] - 55.).abs() < 0.5,
            "{:?}",
            page.rect("vpad")
        );
        // margin-left = 10% of 400 - 30 = +10.
        assert!(
            (page.rect("mneg")[0] - 10.).abs() < 0.5,
            "{:?}",
            page.rect("mneg")
        );
        assert!(
            (page.rect("fx")[2] - 190.).abs() < 0.5,
            "{:?}",
            page.rect("fx")
        );
        // 50% of 200px grid track + 15px = 115px.
        assert!(
            (page.rect("gr")[2] - 115.).abs() < 0.5,
            "{:?}",
            page.rect("gr")
        );
    });
}

#[test]
fn intrinsic_width_keywords_size_boxes_and_clamp_to_available_space() {
    on_page(|| {
        // HeadlessMeasurer uses 8px per glyph at 16px font-size.
        // "AA BBBB" -> min-content = 32px ("BBBB"), max-content = 56px (7 chars).
        let page = page(
            r#"<div style="width:200px;font-size:16px">
                 <div id="min_w" style="width:min-content">AA BBBB</div>
                 <div id="max_w" style="width:max-content">AA BBBB</div>
                 <div id="fit_wide" style="width:fit-content">AA BBBB</div>
                 <div id="fit_center" style="width:fit-content;margin:0 auto">ABCD</div>
                 <div id="fit_bb" style="width:fit-content;padding:0 10px;box-sizing:border-box">ABCD</div>
                 <div id="fit_max" style="width:fit-content;max-width:40px">AA BBBB</div>
               </div>
               <div style="width:44px;font-size:16px">
                 <div id="fit_narrow" style="width:fit-content">AA BBBB</div>
               </div>"#,
        );
        assert_eq!(page.engine.unsupported(), 0);
        assert!(
            (page.rect("min_w")[2] - 32.).abs() < 0.5,
            "{:?}",
            page.rect("min_w")
        );
        assert!(
            (page.rect("max_w")[2] - 56.).abs() < 0.5,
            "{:?}",
            page.rect("max_w")
        );
        assert!(
            (page.rect("fit_wide")[2] - 56.).abs() < 0.5,
            "{:?}",
            page.rect("fit_wide")
        );
        // Centred 32px box inside 200px container -> x = 84.
        assert!(
            (page.rect("fit_center")[2] - 32.).abs() < 0.5,
            "{:?}",
            page.rect("fit_center")
        );
        assert!(
            (page.rect("fit_center")[0] - 84.).abs() < 0.5,
            "{:?}",
            page.rect("fit_center")
        );
        // Border-box fit-content with 10px horizontal padding -> 32 + 20 = 52px.
        assert!(
            (page.rect("fit_bb")[2] - 52.).abs() < 0.5,
            "{:?}",
            page.rect("fit_bb")
        );
        // Clamped by max-width: 40px.
        assert!(
            (page.rect("fit_max")[2] - 40.).abs() < 0.5,
            "{:?}",
            page.rect("fit_max")
        );
        // Narrow 44px container clamps fit-content between min (32) and max (56) -> 44px.
        assert!(
            (page.rect("fit_narrow")[2] - 44.).abs() < 0.5,
            "{:?}",
            page.rect("fit_narrow")
        );
    });
}

#[test]
fn incremental_restyle_between_fixed_calc_and_intrinsic_width() {
    on_page(|| {
        let mut page = page(
            r#"<div style="width:400px;font-size:16px">
                 <div id="t" style="width:100px;height:20px">ABCD</div>
               </div>"#,
        );
        assert!((page.rect("t")[2] - 100.).abs() < 0.5);

        for (css, want) in [
            ("calc(50% - 20px)", 180.),
            ("fit-content", 32.),
            ("min(50%, 120px)", 120.),
            ("80px", 80.),
        ] {
            page.runtime
                .eval(&format!(
                    "document.getElementById('t').style.width = '{css}'"
                ))
                .expect("script runs");
            let update = page.document.update();
            assert!(page.engine.update(&update.snapshot, &update.changes));
            page.snapshot = update.snapshot;
            assert!(
                (page.rect("t")[2] - want).abs() < 0.5,
                "after width={css}: got {:?}, want {want}",
                page.rect("t")
            );
        }
    });
}

#[test]
fn login_tip_fit_content_height_and_svg_auto_intrinsic_size() {
    on_page(|| {
        let page = page(
            r#"<style>
                .lt-col { display: flex; justify-content: flex-end; height: 1px; width: 400px; }
                .login-tip { box-sizing: border-box; padding: 18px; width: 360px; height: fit-content; }
                .login-btn { position: relative; display: flex; align-items: center; justify-content: center; height: 40px; }
                .lt-col svg { width: auto; height: auto; }
                .tv-icon { position: absolute; left: 0; bottom: 0; }
               </style>
               <div class="lt-col">
                 <div id="tip" class="login-tip">
                   <div style="height:22px">Title</div>
                   <div style="height:20px;margin-bottom:20px">Desc</div>
                   <div id="btn" class="login-btn">Login
                     <svg id="tv" class="tv-icon" width="50" height="58" viewBox="0 0 50 58"><rect width="50" height="58"/></svg>
                     <svg id="tv_h" class="tv-icon" width="50" height="58" viewBox="0 0 50 58" style="height:29px"></svg>
                   </div>
                 </div>
               </div>"#,
        );
        let tip = page.engine.rect(page.node("tip")).expect("tip rect");
        assert!(
            tip.height >= 130.,
            "height:fit-content flex item must not collapse to 1px container stretch, got {tip:?}"
        );
        let btn = page.engine.rect(page.node("btn")).expect("btn rect");
        let tv = page.engine.rect(page.node("tv")).expect("tv rect");
        assert!(
            (tv.width - 50.).abs() < 0.5 && (tv.height - 58.).abs() < 0.5,
            "SVG with width=50 height=58 under CSS width:auto height:auto must keep 50x58, got {tv:?}"
        );
        assert!(
            (tv.x - btn.x).abs() < 0.5 && ((tv.y + tv.height) - (btn.y + btn.height)).abs() < 0.5,
            "tv-icon must hug bottom-left of login-btn ({btn:?}), got {tv:?}"
        );
        let tv_h = page.engine.rect(page.node("tv_h")).expect("tv_h rect");
        assert!(
            (tv_h.width - 25.).abs() < 0.5 && (tv_h.height - 29.).abs() < 0.5,
            "SVG with explicit CSS height:29px and width:auto must scale by ratio to 25x29, got {tv_h:?}"
        );
    });
}

/// CSS Sizing 3 §5.1: a content size is as good a limit as a length, on a box with a size of its
/// own too.
#[test]
fn a_content_size_limits_a_box_that_has_a_size_of_its_own() {
    on_page(|| {
        let page = page(
            r#"<style>.in { width: 60px; height: 30px }</style>
            <div id="most" style="width: 200px; max-width: min-content"><div class="in"></div></div>
            <div id="least" style="width: 10px; min-width: max-content"><div class="in"></div></div>
            <div id="low" style="height: 5px; min-height: min-content"><div class="in"></div></div>
            <div id="high" style="height: 90px; max-height: max-content"><div class="in"></div></div>
            <div id="loose" style="width: 200px; max-width: max-content; min-width: 80px"><div class="in"></div></div>"#,
        );
        assert_eq!(page.rect("most")[2], 60.);
        assert_eq!(page.rect("least")[2], 60.);
        assert_eq!(page.rect("low")[3], 30.);
        assert_eq!(page.rect("high")[3], 30.);
        assert_eq!(page.rect("loose")[2], 80., "a least width wins over a most");
    });
}

/// A limit that is the height of the content is measured at the box's own width, and a child that
/// is as high as a share of the box's `height` is still that: it is not nothing for being asked
/// about while the limit is not known.
#[test]
fn the_height_of_the_content_limits_a_box_as_it_is_laid_out() {
    on_page(|| {
        let page = page(
            r#"<style>
              .all { height: 100% } .deep { height: 40px } .cut { max-height: max-content }
            </style>
            <div style="height: 400px; width: 400px; position: relative">
              <div id="px" class="cut" style="float: left; height: 300px"><div class="all"><div class="deep"></div></div></div>
              <div id="share" class="cut" style="position: absolute; height: 50%"><div class="all"><div class="deep"></div></div></div>
              <div id="auto" class="cut" style="position: absolute"><div class="all"><div class="deep"></div></div></div>
            </div>
            <div style="width: 200px">
              <div id="half" style="width: 50%; height: 300px; max-height: max-content"><div style="float: left; width: 50px; height: 20px"></div><div style="float: left; width: 50px; height: 20px"></div><div style="clear: both"></div></div>
            </div>"#,
        );
        assert_eq!(page.rect("px")[3], 300.);
        assert_eq!(page.rect("share")[3], 200.);
        assert_eq!(page.rect("auto")[3], 40.);
        assert_eq!(page.rect("half")[3], 20., "both floats fit side by side");
    });
}
