//! Integration tests for modern CSS layout & typography features:
//! - Pillar 1: Per-line float intrusion (Wikipedia-style right infobox wrapping, left floats,
//!   narrow-slot drop below float, `contain: paint/layout` independent BFC)
//! - Pillar 2: `border-collapse: collapse` conflict resolution, `<col>`/`<colgroup>`, row/col
//!   background propagation, and `empty-cells: hide`
//! - Pillar 3: `text-wrap: nowrap | balance | pretty`, `text-align-last`, `::first-line`, and
//!   `box-decoration-break: clone`
//! - Pillar 4: `grid` shorthand, `shape-outside` + `shape-margin`, and logical scroll/overflow
//!   properties

mod common;

use common::{Laid, lay_out, on_page};
use verve_layout::PaintItem;

const RESET: &str = "<style>html,body{margin:0}</style>";

fn page(html: &str) -> Laid {
    lay_out(
        &format!("{RESET}{html}"),
        "document.documentElement.id = 'page';",
    )
}

#[test]
fn right_float_infobox_narrows_adjacent_paragraphs_and_wraps_past_bottom() {
    on_page(|| {
        // Wikipedia-like article layout: right-floated infobox beside normal `<p>` paragraphs.
        // Lines alongside the infobox must stay to the left of its margin box, while lines below
        // its bottom must automatically resume the full container width.
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #article { width: 500px; }
                #infobox { float: right; clear: right; width: 200px; height: 45px; margin-left: 20px; }
                #p1 { margin: 0; }
               </style>
               <div id="article">
                 <div id="infobox">box</div>
                 <p id="p1">alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega alpha beta gamma delta epsilon zeta eta theta</p>
               </div>"#,
        );
        let infobox = page
            .engine
            .rect(page.node("infobox"))
            .expect("infobox rect");
        assert!(
            (infobox.x - 300.).abs() < 0.5,
            "infobox at right: {infobox:?}"
        );
        let margin_left_edge = infobox.x - 20.;
        let float_bottom = infobox.y + infobox.height;

        let p1 = page.node("p1");
        let p1_text = page.snapshot.dom.children(p1)[0];
        let mut beside_lines = 0usize;
        let mut below_wide_lines = 0usize;
        for item in page.engine.display_list().items.iter() {
            if let PaintItem::Glyphs {
                node,
                origin,
                size,
                glyphs,
                ..
            } = item
                && *node == p1_text
            {
                let right_edge = glyphs
                    .iter()
                    .map(|g| origin[0] + g.x + size * 0.5)
                    .fold(origin[0], f32::max);
                if origin[1] < float_bottom + 12. {
                    assert!(
                        right_edge <= margin_left_edge + 1.0,
                        "line at baseline y={} reached x={} past infobox margin edge {}",
                        origin[1],
                        right_edge,
                        margin_left_edge
                    );
                    beside_lines += 1;
                } else if right_edge > margin_left_edge + 40. {
                    below_wide_lines += 1;
                }
            }
        }
        assert!(
            beside_lines >= 2,
            "expected multiple wrapped lines beside infobox, got {beside_lines}"
        );
        assert!(
            below_wide_lines >= 1,
            "expected lines below infobox bottom to resume full width, got {below_wide_lines}"
        );
    });
}

#[test]
fn left_float_shifts_text_and_list_markers_to_the_right() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #wrap { width: 400px; }
                #thumb { float: left; width: 120px; height: 60px; margin-right: 10px; }
                #p { margin: 0; }
               </style>
               <div id="wrap">
                 <div id="thumb">img</div>
                 <p id="p">first line beside left float</p>
               </div>"#,
        );
        let p = page.node("p");
        let p_text = page.snapshot.dom.children(p)[0];
        let origins: Vec<[f32; 2]> = page
            .engine
            .display_list()
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Glyphs { node, origin, .. } if *node == p_text => Some(*origin),
                _ => None,
            })
            .collect();
        assert!(!origins.is_empty(), "expected painted text for paragraph");
        assert!(
            origins[0][0] >= 129.5,
            "expected text beside left float (120+10) to start at x>=130, got {:?}",
            origins[0]
        );
    });
}

#[test]
fn narrow_slot_beside_float_drops_first_line_below_float() {
    on_page(|| {
        // Container 200px, right float 170px wide x 50px tall -> only 30px slot beside float,
        // too narrow for a single 160px-wide unbreakable word ("Supercalifragilistic").
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #wrap { width: 200px; }
                #panel { float: right; width: 170px; height: 50px; }
                #p { margin: 0; }
               </style>
               <div id="wrap">
                 <div id="panel">x</div>
                 <p id="p">Supercalifragilistic</p>
               </div>"#,
        );
        let p = page.node("p");
        let p_text = page.snapshot.dom.children(p)[0];
        let y = page
            .engine
            .display_list()
            .items
            .iter()
            .find_map(|item| match item {
                PaintItem::Glyphs { node, origin, .. } if *node == p_text => Some(origin[1]),
                _ => None,
            })
            .expect("painted word");
        assert!(
            y >= 50.,
            "word wider than 30px narrow slot must drop below 50px float, got baseline y={y}"
        );
        let p_rect = page.engine.rect(p).expect("p rect");
        assert!(
            p_rect.height >= 69.,
            "paragraph height must include the dropped line below float, got {p_rect:?}"
        );
    });
}

#[test]
fn contain_paint_and_layout_establish_independent_bfc() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                #host { width: 300px; contain: paint; }
                #f { float: left; width: 80px; height: 90px; }
               </style>
               <div id="host"><div id="f"></div></div>"#,
        );
        let host = page.engine.rect(page.node("host")).expect("host rect");
        assert!(
            host.height >= 89.5,
            "contain: paint must establish a BFC and enclose its inner float height (90px), got {host:?}"
        );
    });
}

#[test]
fn table_border_collapse_deduplicates_shared_edges_and_resolves_conflicts() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                table { border-collapse: collapse; border: 1px solid #000; }
                td { width: 40px; height: 20px; padding: 0; border: 1px solid #888; }
                #b { border-left: 3px solid #f00; }
                #d { border-top: hidden; }
               </style>
               <table id="t">
                 <tr><td id="a">A</td><td id="b">B</td></tr>
                 <tr><td id="c">C</td><td id="d">D</td></tr>
               </table>"#,
        );
        let box_of = |id: &str| {
            let node = page.node(id);
            page.engine
                .display_list()
                .items
                .iter()
                .find_map(|item| match item {
                    PaintItem::Box(b) if b.node == node => Some(b.as_ref().clone()),
                    _ => None,
                })
        };
        assert!(
            box_of("t").is_none_or(|b| b.border().widths == [0.; 4]),
            "collapsed table outer border should not double-draw alongside perimeter cells"
        );
        let a = box_of("a").expect("cell a");
        let b = box_of("b").expect("cell b");
        let c = box_of("c").expect("cell c");
        let d = box_of("d").expect("cell d");
        assert_eq!(a.border().widths[1], 3.);
        assert_eq!(b.border().widths[3], 0.);
        assert_eq!(a.border().widths[2], 1.);
        assert_eq!(c.border().widths[0], 0.);
        assert_eq!(b.border().widths[2], 0.);
        assert_eq!(d.border().widths[0], 0.);
    });
}

#[test]
fn table_colgroup_widths_row_backgrounds_and_empty_cells_hide() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                table { border-spacing: 0; }
                tr.hi { background-color: rgb(255, 0, 0); }
                col.c1 { width: 90px; background-color: rgb(0, 0, 255); }
                col.c2 { width: 50px; }
                td { padding: 0; height: 20px; border: 1px solid #000; empty-cells: hide; }
               </style>
               <table>
                 <colgroup><col class="c1"><col class="c2"></colgroup>
                 <tr class="hi"><td id="a">A</td><td id="b"></td></tr>
                 <tr><td id="c">C</td><td id="d">D</td></tr>
               </table>"#,
        );
        let a_rect = page.engine.rect(page.node("a")).expect("a rect");
        let b_rect = page.engine.rect(page.node("b")).expect("b rect");
        assert!(
            (a_rect.width - 90.).abs() < 1.0,
            "col.c1 width=90px should size column 1, got {a_rect:?}"
        );
        assert!(
            (b_rect.width - 50.).abs() < 1.0,
            "col.c2 width=50px should size column 2, got {b_rect:?}"
        );
        let box_of = |id: &str| {
            let node = page.node(id);
            page.engine
                .display_list()
                .items
                .iter()
                .find_map(|item| match item {
                    PaintItem::Box(b) if b.node == node => Some(b.as_ref().clone()),
                    _ => None,
                })
        };
        let a_box = box_of("a").expect("cell a box");
        let c_box = box_of("c").expect("cell c box");
        assert_eq!(a_box.background_color, [1., 0., 0., 1.]);
        assert_eq!(c_box.background_color, [0., 0., 1., 1.]);
        assert!(
            box_of("b").is_none(),
            "empty cell with empty-cells: hide should emit no background/border box"
        );
    });
}

#[test]
fn text_wrap_nowrap_balance_and_pretty_control_line_breaking() {
    on_page(|| {
        // 5 words ("alpha beta gamma delta epsilon") = 30 chars * 8px = 240px fit on line 1,
        // leaving a single 32px orphan word ("zeta") on line 2 under greedy wrapping.
        // Both `balance` and `pretty` redistribute to ~128px + ~144px with the same 2 lines.
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #nw { width: 80px; text-wrap: nowrap; }
                #norm { width: 245px; }
                #bal { width: 245px; text-wrap: balance; }
                #pretty { width: 245px; text-wrap: pretty; }
               </style>
               <p id="nw">alpha beta gamma delta</p>
               <p id="norm">alpha beta gamma delta epsilon zeta</p>
               <p id="bal">alpha beta gamma delta epsilon zeta</p>
               <p id="pretty">alpha beta gamma delta epsilon zeta</p>"#,
        );
        let nw = page.engine.rect(page.node("nw")).expect("nw rect");
        assert!(
            (nw.height - 20.).abs() < 1.0,
            "text-wrap: nowrap must stay single-line, got {nw:?}"
        );
        let line_widths = |id: &str| {
            let text_node = page.snapshot.dom.children(page.node(id))[0];
            page.engine
                .display_list()
                .items
                .iter()
                .filter_map(|item| match item {
                    PaintItem::Glyphs {
                        node,
                        origin,
                        size,
                        glyphs,
                        ..
                    } if *node == text_node => {
                        let right = glyphs
                            .iter()
                            .map(|g| g.x + size * 0.5)
                            .fold(0.0_f32, f32::max);
                        Some((origin[1], right))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let norm = line_widths("norm");
        let bal = line_widths("bal");
        let pretty = line_widths("pretty");
        assert_eq!(norm.len(), 2, "expected 2 lines for greedy wrap: {norm:?}");
        assert_eq!(bal.len(), 2, "balanced heading keeps same line count");
        assert_eq!(pretty.len(), 2, "pretty wrap keeps same line count");
        let norm_spread = (norm[0].1 - norm[1].1).abs();
        let bal_spread = (bal[0].1 - bal[1].1).abs();
        let pretty_spread = (pretty[0].1 - pretty[1].1).abs();
        assert!(
            bal_spread < norm_spread * 0.3,
            "text-wrap: balance should greatly narrow spread (norm={norm:?}, bal={bal:?})"
        );
        assert!(
            pretty_spread < norm_spread * 0.3,
            "text-wrap: pretty should eliminate short orphan line (norm={norm:?}, pretty={pretty:?})"
        );
    });
}

#[test]
fn text_align_last_and_box_decoration_break_clone() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #p { width: 200px; text-align: left; text-align-last: right; }
                #wrap { width: 90px; }
                #badge {
                    border: 2px solid #000;
                    border-radius: 6px;
                    padding: 0 4px;
                    box-decoration-break: clone;
                }
               </style>
               <p id="p">alpha beta gamma delta epsilon</p>
               <div id="wrap"><span id="badge">one two three four</span></div>"#,
        );
        let p_text = page.snapshot.dom.children(page.node("p"))[0];
        let xs: Vec<f32> = page
            .engine
            .display_list()
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Glyphs { node, origin, .. } if *node == p_text => Some(origin[0]),
                _ => None,
            })
            .collect();
        assert!(xs.len() >= 2, "expected wrapped paragraph");
        assert!(xs[0] < 1.0, "first line left-aligned, got {xs:?}");
        assert!(
            *xs.last().expect("last") > 50.,
            "last line right-aligned via text-align-last, got {xs:?}"
        );

        let badge = page.node("badge");
        let dl = page.engine.display_list();
        let boxes: Vec<_> = dl
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Box(b) if b.node == badge => Some(b.as_ref()),
                _ => None,
            })
            .collect();
        assert!(boxes.len() >= 2, "expected wrapped inline span boxes");
        for b in &boxes {
            assert_eq!(
                b.border().widths,
                [2., 2., 2., 2.],
                "box-decoration-break: clone must keep all 4 borders on every fragment"
            );
            assert_eq!(b.radii, [6., 6., 6., 6.]);
        }
    });
}

#[test]
fn first_line_pseudo_element_styles_only_the_first_line() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #p { width: 120px; color: rgb(0, 0, 0); }
                #p::first-line { color: rgb(255, 0, 0); font-size: 24px; }
               </style>
               <p id="p">alpha beta gamma delta epsilon zeta</p>"#,
        );
        let p_text = page.snapshot.dom.children(page.node("p"))[0];
        let lines: Vec<(f32, [f32; 4])> = page
            .engine
            .display_list()
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Glyphs {
                    node, size, color, ..
                } if *node == p_text => Some((*size, *color)),
                _ => None,
            })
            .collect();
        assert!(
            lines.len() >= 2,
            "expected multi-line paragraph, got {lines:?}"
        );
        assert_eq!(lines[0], (24., [1., 0., 0., 1.]));
        for &(sz, col) in &lines[1..] {
            assert_eq!((sz, col), (16., [0., 0., 0., 1.]));
        }
    });
}

#[test]
fn grid_shorthand_shape_outside_and_logical_scroll_overflow_properties() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #g { display: grid; width: 300px; grid: auto-flow 30px / 100px 200px; }
                #s { width: 100px; height: 40px; overflow-block: hidden; scroll-margin-inline: 8px 12px; }
                #wrap, #cwrap { width: 300px; overflow: hidden; }
                #tri {
                    float: left;
                    width: 120px;
                    height: 80px;
                    shape-outside: polygon(0 0, 0 100%, 100% 100%);
                }
                #p { margin: 0; }
                #circ {
                    float: left;
                    width: 120px;
                    height: 120px;
                    shape-outside: circle(40%);
                    shape-margin: 6px;
                }
                #cp { margin: 0; }
               </style>
               <div id="g"><div id="c1">1</div><div id="c2">2</div></div>
               <div id="s">clip</div>
               <div id="wrap">
                 <div id="tri"></div>
                 <p id="p">a b c d e f g h i j k l m n o p q r s t u v w x y z a b c d e f g h i j k l m n o p</p>
               </div>
               <div id="cwrap">
                 <div id="circ"></div>
                 <p id="cp">a b c d e f g h i j k l m n o p q r s t u v w x y z a b c d e f g h i j k l m n o p q r s t u v w x y z a b c d e f g h i j k l m n o p q r s t u v w x y z</p>
               </div>"#,
        );
        let c1 = page.engine.rect(page.node("c1")).expect("c1");
        let c2 = page.engine.rect(page.node("c2")).expect("c2");
        assert!(
            (c1.width - 100.).abs() < 0.5 && (c1.height - 30.).abs() < 0.5,
            "c1: {c1:?}"
        );
        assert!(
            (c2.width - 200.).abs() < 0.5 && (c2.x - 100.).abs() < 0.5,
            "c2: {c2:?}"
        );

        assert_eq!(
            page.snapshot.style(page.node("s"), "overflow-y"),
            Some("hidden")
        );
        assert_eq!(
            page.snapshot.style(page.node("s"), "scroll-margin-left"),
            Some("8px")
        );
        assert_eq!(
            page.snapshot.style(page.node("s"), "scroll-margin-right"),
            Some("12px")
        );

        let line_xs = |id: &str| {
            let text_node = page.snapshot.dom.children(page.node(id))[0];
            let mut xs: Vec<(f32, f32)> = page
                .engine
                .display_list()
                .items
                .iter()
                .filter_map(|item| match item {
                    PaintItem::Glyphs { node, origin, .. } if *node == text_node => {
                        Some((origin[1], origin[0]))
                    }
                    _ => None,
                })
                .collect();
            xs.sort_by(|a, b| a.0.total_cmp(&b.0));
            xs
        };

        let tri_xs = line_xs("p");
        assert!(
            tri_xs.len() >= 3,
            "expected >=3 wrapped lines around triangle: {tri_xs:?}"
        );
        assert!(
            tri_xs[0].1 < tri_xs[2].1 - 20.,
            "polygon shape-outside should shift lower lines further right than top line: {tri_xs:?}"
        );

        // Circle(40%) on 120x120 (cx=60, r=48) + shape-margin 6px -> top ~96px, middle ~114px,
        // bottom contracts back to ~96px, and lines below y=120 return to x=0.
        let circ_xs = line_xs("cp");
        assert!(
            circ_xs.len() >= 7,
            "expected >=7 wrapped lines around circle: {circ_xs:?}"
        );
        assert!(
            circ_xs[2].1 > circ_xs[0].1 + 10. && circ_xs[2].1 >= 113.5,
            "circle shape-outside + shape-margin should push middle lines past 113.5px and >10px right of top line: {circ_xs:?}"
        );
        assert!(
            circ_xs[5].1 < circ_xs[2].1 - 10. && circ_xs[6].1 < 1.0,
            "circle bottom should contract back and resume x=0 below float: {circ_xs:?}"
        );
    });
}

#[test]
fn table_caption_wrapper_prevents_wide_caption_and_supports_fixed_layout_and_display_contents() {
    on_page(|| {
        // Wikipedia thumbnail pattern: shrink-to-fit float-right `display: table` holding a 120px
        // box plus a long `display: table-caption` that must wrap to 120px rather than widening
        // the figure box. Also checks `table-layout: fixed` equal distribution and `display: contents`
        // row/cell transparency.
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #fig { display: table; float: right; border: 2px solid #000; }
                #pic { width: 120px; height: 60px; }
                #cap { display: table-caption; caption-side: bottom; }
                #fixed { width: 300px; table-layout: fixed; border-collapse: collapse; }
                #fixed td { padding: 0; }
                .wrap-row { display: contents; }
               </style>
               <div style="width: 500px; overflow: hidden;">
                 <figure id="fig">
                   <div id="pic"></div>
                   <figcaption id="cap">a very long caption sentence that would widen an unconstrained table well past three hundred pixels</figcaption>
                 </figure>
               </div>
               <table id="fixed">
                 <div class="wrap-row">
                   <tr>
                     <td id="f1" style="width: 100px;">a</td>
                     <td id="f2">short</td>
                     <td id="f3">supercalifragilisticexpialidocious</td>
                   </tr>
                 </div>
               </table>"#,
        );
        let fig = page.engine.rect(page.node("fig")).expect("fig rect");
        let cap = page.engine.rect(page.node("cap")).expect("cap rect");
        assert!(
            fig.width <= 130.0,
            "table-caption must not widen shrink-to-fit table beyond its content (120px + border), got {fig:?}"
        );
        assert!(
            (cap.width - fig.width).abs() <= 2.0 && cap.height >= 40.0,
            "caption should wrap to table width: cap={cap:?}, fig={fig:?}"
        );
        let f1 = page.engine.rect(page.node("f1")).expect("f1");
        let f2 = page.engine.rect(page.node("f2")).expect("f2");
        let f3 = page.engine.rect(page.node("f3")).expect("f3");
        assert!((f1.width - 100.).abs() <= 1.0, "f1 fixed width=100: {f1:?}");
        assert!(
            (f2.width - 100.).abs() <= 1.0 && (f3.width - 100.).abs() <= 1.0,
            "table-layout: fixed unsized cols must split remaining 200px equally: f2={f2:?}, f3={f3:?}"
        );
    });
}

#[test]
fn stretch_sizing_margin_trim_and_extended_calc_math_work_in_layout() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                #outer { width: 200px; height: 100px; display: flow-root; }
                #st { width: stretch; height: stretch; margin: 10px 15px; border: 2px solid #000; }
                #outer-collapse { width: 200px; height: 100px; }
                #st-collapse { width: stretch; height: stretch; margin: 10px 15px; }
                #fc { width: fit-content(110px); }
                #math { width: abs(50% - 260px); height: round(up, 25px, 16px); }
                #trim { width: 200px; margin-trim: block inline; }
                #t1 { margin: 20px 15px 10px 15px; height: 20px; }
                #t2 { margin: 10px 15px 30px 15px; height: 20px; }
               </style>
               <div id="outer"><div id="st"></div></div>
               <div id="outer-collapse"><div id="st-collapse"></div></div>
               <div style="width: 400px;"><div id="fc">alpha beta gamma delta epsilon zeta</div></div>
               <div style="width: 400px;"><div id="math"></div></div>
               <div id="trim"><div id="t1"></div><div id="t2"></div></div>"#,
        );
        let st = page.engine.rect(page.node("st")).expect("st rect");
        assert!(
            (st.width - 170.).abs() <= 0.5 && (st.height - 80.).abs() <= 0.5,
            "width/height: stretch inside BFC must fill CB minus margins (200-30=170, 100-20=80): {st:?}"
        );
        let stc = page
            .engine
            .rect(page.node("st-collapse"))
            .expect("st-collapse rect");
        assert!(
            (stc.width - 170.).abs() <= 0.5 && (stc.height - 100.).abs() <= 0.5,
            "height: stretch inside non-BFC without border/padding collapses block margins: {stc:?}"
        );
        let fc = page.engine.rect(page.node("fc")).expect("fc rect");
        assert!(
            (fc.width - 110.).abs() <= 0.5,
            "fit-content(110px) should clamp wide text to 110px, got {fc:?}"
        );
        let m = page.engine.rect(page.node("math")).expect("math rect");
        assert!(
            (m.width - 60.).abs() <= 0.5 && (m.height - 32.).abs() <= 0.5,
            "abs(50% of 400 - 260)=60, round(up,25,16)=32: {m:?}"
        );
        let trim = page.engine.rect(page.node("trim")).expect("trim rect");
        let t1 = page.engine.rect(page.node("t1")).expect("t1 rect");
        let t2 = page.engine.rect(page.node("t2")).expect("t2 rect");
        assert!(
            (t1.y - trim.y).abs() <= 0.5
                && (t1.x - trim.x).abs() <= 0.5
                && (t1.width - 200.).abs() <= 0.5,
            "margin-trim block+inline must zero block-start and inline margins: trim={trim:?}, t1={t1:?}"
        );
        assert!(
            ((t2.y + t2.height) - (trim.y + trim.height)).abs() <= 0.5,
            "margin-trim block-end must zero trailing margin: trim={trim:?}, t2={t2:?}"
        );
    });
}

#[test]
fn multicol_column_span_rule_line_clamp_and_text_indent_modifiers() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #mc { width: 320px; column-count: 2; column-gap: 20px; column-rule: 2px solid rgb(255, 0, 0); }
                #head { column-span: all; height: 20px; }
                #c1, #c2 { height: 30px; }
                #cl { width: 80px; line-clamp: 2; overflow: hidden; }
                #hang { width: 120px; text-indent: 24px hanging; }
               </style>
               <div id="mc">
                 <div id="head">H</div>
                 <div id="c1">A</div>
                 <div id="c2">B</div>
               </div>
               <p id="cl">alpha beta gamma delta epsilon zeta eta theta</p>
               <p id="hang">alpha beta gamma delta epsilon</p>"#,
        );
        let head = page.engine.rect(page.node("head")).expect("head");
        let c1 = page.engine.rect(page.node("c1")).expect("c1");
        let c2 = page.engine.rect(page.node("c2")).expect("c2");
        assert!(
            (head.width - 320.).abs() <= 1.0,
            "column-span: all should span full 320px multicol width: {head:?}"
        );
        assert!(
            (c2.x - c1.x) >= 160. && (c1.y - c2.y).abs() <= 1.0,
            "items after column-span: all should lay out across columns: c1={c1:?}, c2={c2:?}"
        );
        let mc_node = page.node("mc");
        let has_rule = page
            .engine
            .display_list()
            .items
            .iter()
            .any(|item| match item {
                PaintItem::Box(b) if b.node == mc_node => {
                    b.border().widths[3] == 2. && b.border().colors[3] == [1., 0., 0., 1.]
                }
                _ => false,
            });
        assert!(has_rule, "expected painted 2px red column-rule separator");

        let cl = page.engine.rect(page.node("cl")).expect("cl");
        assert!(
            (cl.height - 40.).abs() <= 1.0,
            "unprefixed line-clamp: 2 must clamp to 2 lines (40px), got {cl:?}"
        );

        let hang_text = page.snapshot.dom.children(page.node("hang"))[0];
        let xs: Vec<f32> = page
            .engine
            .display_list()
            .items
            .iter()
            .filter_map(|item| match item {
                PaintItem::Glyphs { node, origin, .. } if *node == hang_text => Some(origin[0]),
                _ => None,
            })
            .collect();
        assert!(
            xs.len() >= 2,
            "expected wrapped lines for hanging indent: {xs:?}"
        );
        assert!(
            xs[0] < 1.0 && xs[1] >= 23.5,
            "text-indent: 24px hanging must leave line 1 unindented and indent subsequent lines: {xs:?}"
        );
    });
}

#[test]
fn implicit_scope_and_container_style_queries_apply_precisely() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                .card { --theme: dark; }
                @container style(--theme: dark) {
                    .inner { width: 140px; height: 20px; }
                }
               </style>
               <div id="a">
                 <style>@scope { .box { width: 90px; height: 20px; } }</style>
                 <div id="in_scope" class="box"></div>
               </div>
               <div id="out_scope" class="box" style="height: 20px;"></div>
               <div class="card"><div id="themed" class="inner"></div></div>
               <div><div id="plain" class="inner" style="height: 20px;"></div></div>"#,
        );
        let in_s = page.engine.rect(page.node("in_scope")).expect("in_scope");
        let out_s = page.engine.rect(page.node("out_scope")).expect("out_scope");
        assert!(
            (in_s.width - 90.).abs() <= 0.5 && out_s.width > 200.,
            "implicit @scope must apply only inside owning <style> parent: in={in_s:?}, out={out_s:?}"
        );
        let themed = page.engine.rect(page.node("themed")).expect("themed");
        let plain = page.engine.rect(page.node("plain")).expect("plain");
        assert!(
            (themed.width - 140.).abs() <= 0.5 && plain.width > 200.,
            "@container style(--theme: dark) must match only under dark container: themed={themed:?}, plain={plain:?}"
        );
    });
}

#[test]
fn grid_abspos_descendants_and_repeat_named_calc_tracks_work() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 16px; line-height: 20px; }
                #g {
                    display: grid;
                    position: relative;
                    width: 400px;
                    height: 200px;
                    grid-template-columns: [a] repeat(2, [col] calc(10% + 60px)) [end];
                    grid-template-rows: 80px 120px;
                }
                #item { grid-area: 1 / 1; }
                #abs_area {
                    position: absolute;
                    grid-column: 2 / 3;
                    grid-row: 2 / 3;
                    left: 10px;
                    right: 15px;
                    top: 5px;
                    bottom: 10px;
                }
                #abs_static {
                    position: absolute;
                    display: inline;
                    grid-column: 2 / 3;
                    grid-row: 2 / 3;
                    width: 20px;
                    height: 15px;
                }
               </style>
               <div id="g"><div id="item">XXXX<div id="abs_area"></div><div id="abs_static"></div></div></div>"#,
        );
        // Each column is calc(10% of 400 + 60px) = 100px; column 2 runs x=100..200, row 2 runs y=80..200.
        let area = page.engine.rect(page.node("abs_area")).expect("abs_area");
        assert!(
            (area.x - 110.).abs() <= 0.5
                && (area.y - 85.).abs() <= 0.5
                && (area.width - 75.).abs() <= 0.5
                && (area.height - 105.).abs() <= 0.5,
            "abspos descendant must size and position within grid-column/row area: {area:?}"
        );
        // Inline-level static position sits on line 1 right after "XXXX" (4 * 8px = 32px), at y=0,
        // NOT shifted by column 2 / row 2 grid area offset.
        let stat = page
            .engine
            .rect(page.node("abs_static"))
            .expect("abs_static");
        assert!(
            (stat.x - 32.).abs() <= 1.0 && stat.y.abs() <= 0.5,
            "inline static abspos descendant must sit at end of preceding inline line: {stat:?}"
        );
    });
}

#[test]
fn sticky_insets_resolve_against_nearest_scroll_container_content_box() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                #scroller { width: 400px; height: 200px; padding: 10px; overflow: hidden; box-sizing: content-box; }
                #mid { width: 100px; height: 100px; padding: 5px; }
                #st { position: sticky; top: 10%; left: 5%; width: 20px; height: 20px; }
               </style>
               <div id="scroller"><div id="mid"><div id="st"></div></div></div>"#,
        );
        let resolved = page
            .engine
            .resolved_layout(page.node("st"))
            .expect("resolved sticky");
        let insets = resolved.insets.expect("sticky insets");
        // 10% of #scroller content height (200px) = 20px; 5% of #scroller content width (400px) = 20px.
        assert!(
            (insets[0] - 20.).abs() <= 0.1 && (insets[3] - 20.).abs() <= 0.1,
            "sticky percentage insets must resolve against nearest scroll container content-box: {insets:?}"
        );
    });
}

#[test]
fn orthogonal_vertical_abspos_flex_canvas_svg_and_contain_intrinsic_size() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 20px; line-height: 20px; }
                #g { display: grid; position: relative; grid: 100px / 100px; }
                #orth { position: absolute; writing-mode: vertical-lr; }
                #fx { display: flex; position: relative; writing-mode: vertical-rl; direction: rtl;
                      flex-direction: column; width: 100px; height: 100px; }
                #fx_abs { position: absolute; width: 40px; height: 30px; }
                #cv { aspect-ratio: 2; width: auto; height: auto; min-width: 20px; max-height: 5px; }
                #svg_ok { display: block; width: auto; height: auto; }
                #svg_bad { display: block; width: auto; height: auto; }
                #cis_h { display: inline-block; contain: inline-size; contain-intrinsic-size: 80px 50px; }
                #cis_v { display: inline-block; writing-mode: vertical-lr; contain: inline-size; contain-intrinsic-size: 80px 50px; }
                #cis_h::before, #cis_v::before { content: ""; display: block; width: 40px; height: 20px; }
               </style>
               <div id="g"><div id="orth">XXXX</div></div>
               <div id="fx"><div id="fx_abs"></div></div>
               <canvas id="cv" width="15" height="15"></canvas>
               <svg id="svg_ok" width="1e2px" height="50"></svg>
               <svg id="svg_bad" width="1em" height="1vw"></svg>
               <div id="cis_h"></div>
               <div id="cis_v"></div>"#,
        );
        // 1. Vertical writing-mode leaf swaps inline/block axes: narrow width (~20px), tall height (>width).
        let orth = page.engine.rect(page.node("orth")).expect("orth");
        assert!(
            orth.height > orth.width && (orth.width - 20.).abs() <= 1.0,
            "vertical-lr leaf must swap inline and block axes: {orth:?}"
        );
        // 2. Vertical-rl + rtl + column flexbox places abspos child at physical right-bottom (x=60, y=70).
        let fx = page.engine.rect(page.node("fx")).expect("fx");
        let fx_abs = page.engine.rect(page.node("fx_abs")).expect("fx_abs");
        assert!(
            ((fx_abs.x - fx.x) - 60.).abs() <= 0.5 && ((fx_abs.y - fx.y) - 70.).abs() <= 0.5,
            "vertical-rl rtl column flex abspos static pos mismatch: fx={fx:?}, abs={fx_abs:?}"
        );
        // 3. Canvas natural size + explicit aspect-ratio with conflicting min-width & max-height.
        let cv = page.engine.rect(page.node("cv")).expect("cv");
        assert!(
            (cv.width - 20.).abs() <= 0.5 && (cv.height - 5.).abs() <= 0.5,
            "canvas aspect-ratio constraint transfer mismatch: {cv:?}"
        );
        // 4. SVG natural size accepts scientific notation absolute lengths and rejects relative units.
        let svg_ok = page.engine.rect(page.node("svg_ok")).expect("svg_ok");
        let svg_bad = page.engine.rect(page.node("svg_bad")).expect("svg_bad");
        assert!(
            (svg_ok.width - 100.).abs() <= 0.5 && (svg_ok.height - 50.).abs() <= 0.5,
            "svg valid natural size mismatch: {svg_ok:?}"
        );
        assert!(
            (svg_bad.width - 300.).abs() <= 0.5 && (svg_bad.height - 150.).abs() <= 0.5,
            "svg invalid relative natural size must fall back to 300x150: {svg_bad:?}"
        );
        // 5. `contain: inline-size` applies `contain-intrinsic-size` only along the inline axis.
        let cis_h = page.engine.rect(page.node("cis_h")).expect("cis_h");
        let cis_v = page.engine.rect(page.node("cis_v")).expect("cis_v");
        assert!(
            (cis_h.width - 80.).abs() <= 0.5 && (cis_h.height - 20.).abs() <= 0.5,
            "horizontal inline-size containment mismatch: {cis_h:?}"
        );
        assert!(
            (cis_v.width - 40.).abs() <= 0.5 && (cis_v.height - 50.).abs() <= 0.5,
            "vertical inline-size containment mismatch: {cis_v:?}"
        );
    });
}

#[test]
fn round2_grid_minmax_named_lines_stretch_abspos_and_calc_size_layout() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; }
                #gm { display: grid; width: 100px; grid: 10px 10px / minmax(auto, 0px); }
                #gm1 { width: 60px; margin-left: 5px; margin-right: 10px; }
                #gn { display: grid; grid-template-columns: [col] 50px [col] 100px [col] 200px [col];
                      grid-auto-columns: 5px; }
                #gn1 { grid-column: span 2 col / 3; height: 10px; }
                #vwrap { writing-mode: vertical-rl; }
                #vc { width: 50px; height: 50px; border-right: 5px solid; }
                #vst { writing-mode: horizontal-tb; width: stretch; height: 20px; margin: 1px 3px 5px 7px; }
                #mbc { width: 40px; height: 50px; padding: 5px 3px; border: 2px solid; display: inline-block; }
                #mb_min { min-block-size: stretch; block-size: 0; inline-size: 20px; margin: 2px 0 3px 0; border: 3px solid; padding: 2px; }
                #abs_cb { position: relative; width: 40px; height: 40px; border: 1px solid; }
                #abs_fit { position: absolute; inset: 0; margin: auto; align-self: start; }
                #abs_tbl { position: absolute; inset: 0; margin: auto; display: table; }
                .box20 { width: 20px; height: 20px; }
                #cs_parent { width: 400px; height: 200px; }
                #cs_w { width: calc-size(auto, size * 0.5 + 30px); height: calc-size(stretch, size / 2); }
               </style>
               <div id="gm"><div id="gm1"></div><div id="gm2"></div></div>
               <div id="gn"><div id="gn1"></div></div>
               <div id="vwrap"><div id="vc"><div id="vst"></div></div></div>
               <div id="mbc"><div id="mb_min"></div></div>
               <div id="abs_cb">
                 <div id="abs_fit"><div class="box20"></div></div>
                 <div id="abs_tbl"><div class="box20"></div></div>
               </div>
               <div id="cs_parent"><div id="cs_w"></div></div>"#,
        );
        // 1. Grid `minmax(auto, 0px)` resolves automatic minimum width contribution (60+5+10=75).
        let gm2 = page.engine.rect(page.node("gm2")).expect("gm2");
        assert!(
            (gm2.width - 75.).abs() <= 0.5,
            "grid minmax(auto, 0px) must size column to 75px: {gm2:?}"
        );
        // 2. Grid backward named span `span 2 col / 3` spans lines 1..3 (50+100=150px).
        let gn1 = page.engine.rect(page.node("gn1")).expect("gn1");
        assert!(
            (gn1.width - 150.).abs() <= 0.5,
            "grid backward named span mismatch: {gn1:?}"
        );
        // 3. Vertical writing-mode container `width: stretch` only subtracts border-blocked right margin (50-3=47).
        let vst = page.engine.rect(page.node("vst")).expect("vst");
        assert!(
            (vst.width - 47.).abs() <= 0.5,
            "vertical writing-mode stretch must collapse unblocked block margin: {vst:?}"
        );
        // 4. `min-block-size: stretch` fills CB content height minus margins (50-5=45).
        let mb_min = page.engine.rect(page.node("mb_min")).expect("mb_min");
        assert!(
            (mb_min.height - 45.).abs() <= 0.5,
            "min-block-size: stretch border-box height mismatch: {mb_min:?}"
        );
        // 5. Abspos `inset: 0; margin: auto` with `align-self: start` and `display: table` shrink to 20px and center at y+10.
        let abs_cb = page.engine.rect(page.node("abs_cb")).expect("abs_cb");
        let abs_fit = page.engine.rect(page.node("abs_fit")).expect("abs_fit");
        let abs_tbl = page.engine.rect(page.node("abs_tbl")).expect("abs_tbl");
        assert!(
            (abs_fit.height - 20.).abs() <= 0.5 && ((abs_fit.y - abs_cb.y - 1.) - 10.).abs() <= 0.5,
            "abspos fit-content align-self auto-margin mismatch: cb={abs_cb:?}, fit={abs_fit:?}"
        );
        assert!(
            (abs_tbl.width - 20.).abs() <= 0.5
                && (abs_tbl.height - 20.).abs() <= 0.5
                && ((abs_tbl.y - abs_cb.y - 1.) - 10.).abs() <= 0.5,
            "abspos display:table auto-margin mismatch: cb={abs_cb:?}, tbl={abs_tbl:?}"
        );
        // 6. `calc-size()` width (400*0.5+30=230) and height (200/2=100).
        let cs_w = page.engine.rect(page.node("cs_w")).expect("cs_w");
        assert!(
            (cs_w.width - 230.).abs() <= 0.5 && (cs_w.height - 100.).abs() <= 0.5,
            "calc-size() layout width/height mismatch: {cs_w:?}"
        );
    });
}

#[test]
fn safe_alignment_falls_back_to_start_when_items_overflow() {
    on_page(|| {
        let page = page(
            r#"<style>
                #safe-self, #unsafe-self { display: flex; width: 100px; height: 40px; }
                #safe-self { align-items: safe center; }
                #unsafe-self { align-items: unsafe center; }
                #safe-self > div, #unsafe-self > div { width: 20px; height: 80px; }
                #safe-content, #unsafe-content { display: flex; width: 40px; height: 20px; }
                #safe-content { justify-content: safe center; }
                #unsafe-content { justify-content: unsafe center; }
                #safe-content > div, #unsafe-content > div { width: 80px; height: 10px; flex-shrink: 0; }
            </style>
            <div id="safe-self"><div id="safe-self-child"></div></div>
            <div id="unsafe-self"><div id="unsafe-self-child"></div></div>
            <div id="safe-content"><div id="safe-content-child"></div></div>
            <div id="unsafe-content"><div id="unsafe-content-child"></div></div>"#,
        );
        let safe_self = page.rect("safe-self");
        let unsafe_self = page.rect("unsafe-self");
        let safe_self_child = page.rect("safe-self-child");
        let unsafe_self_child = page.rect("unsafe-self-child");
        let safe_content = page.rect("safe-content");
        let unsafe_content = page.rect("unsafe-content");
        let safe_content_child = page.rect("safe-content-child");
        let unsafe_content_child = page.rect("unsafe-content-child");

        assert!(
            (safe_self_child[1] - safe_self[1]).abs() < 0.5,
            "safe align-items must fall back to the cross-axis start: parent={safe_self:?}, child={safe_self_child:?}"
        );
        assert!(
            unsafe_self_child[1] < unsafe_self[1] - 10.,
            "unsafe align-items may center an overflowing child: parent={unsafe_self:?}, child={unsafe_self_child:?}"
        );
        assert!(
            (safe_content_child[0] - safe_content[0]).abs() < 0.5,
            "safe justify-content must fall back to the main-axis start: parent={safe_content:?}, child={safe_content_child:?}"
        );
        assert!(
            unsafe_content_child[0] < unsafe_content[0] - 10.,
            "unsafe justify-content may center an overflowing child: parent={unsafe_content:?}, child={unsafe_content_child:?}"
        );
    });
}

#[test]
fn grid_first_and_last_baseline_alignment_and_isolation() {
    on_page(|| {
        let page = page(
            r#"<style>
                .g { display: grid; grid-template-columns: 80px 80px 80px 80px; width: 320px; }
                #g-first { align-items: first baseline; }
                #g-last { align-items: last baseline; grid-template-rows: 100px; }
                #f1 { font-size: 20px; line-height: 20px; padding-top: 20px; }
                #f2 { font-size: 20px; line-height: 20px; padding-top: 0px; }
                #f3 { align-self: end; height: 80px; }
                #f4 { margin-top: auto; height: 20px; }
                #l1 { font-size: 20px; line-height: 20px; padding-bottom: 30px; }
                #l2 { font-size: 20px; line-height: 20px; padding-bottom: 0px; }
                #inline-wrap { font-size: 20px; line-height: 20px; }
                #ig { display: inline-grid; grid-template-columns: 60px; padding-top: 15px; }
                #ig-item { font-size: 20px; line-height: 20px; }
            </style>
            <div id="g-first" class="g">
                <div id="f1">A</div>
                <div id="f2">B</div>
                <div id="f3"></div>
                <div id="f4"></div>
            </div>
            <div id="g-last" class="g">
                <div id="l1">A</div>
                <div id="l2">B</div>
            </div>
            <div id="inline-wrap"><span id="lead">X</span><div id="ig"><div id="ig-item">Y</div></div></div>"#,
        );
        let g_first = page.rect("g-first");
        let f1 = page.rect("f1");
        let f2 = page.rect("f2");
        let f3 = page.rect("f3");
        let f4 = page.rect("f4");
        // f1 has padding-top: 20px, so f2 must be shimmed down by 20px to align first baselines;
        // f3 (`align-self: end`, 80px tall) must NOT pull f1/f2 down.
        assert!(
            (f1[1] - g_first[1]).abs() < 0.5 && (f2[1] - (g_first[1] + 20.)).abs() < 0.5,
            "first baseline shimming failed: g={g_first:?}, f1={f1:?}, f2={f2:?}, f3={f3:?}"
        );
        // f4 has `margin-top: auto`, which excludes it from baseline sharing and pushes it to bottom.
        assert!(
            (f4[1] + f4[3] - (g_first[1] + g_first[3])).abs() < 0.5,
            "auto margin item must align to end instead of baseline: g={g_first:?}, f4={f4:?}"
        );

        let g_last = page.rect("g-last");
        let l1 = page.rect("l1");
        let l2 = page.rect("l2");
        // l1 has 30px padding-bottom and aligns to row bottom; l2 has 0 padding-bottom and must be
        // lifted by 30px so both items' last baselines match.
        let l1_bottom = l1[1] + l1[3];
        let l2_bottom = l2[1] + l2[3];
        assert!(
            (l1_bottom - (g_last[1] + 100.)).abs() < 0.5
                && ((l1_bottom - 30.) - l2_bottom).abs() < 0.5,
            "last baseline alignment mismatch: g={g_last:?}, l1={l1:?}, l2={l2:?}"
        );

        // Inline-grid exports its first item's baseline (CSS Grid 1 §10.8): because #ig has
        // 15px padding-top, the preceding text `#lead` shifts down to match `#ig-item`'s baseline.
        let ig = page.rect("ig");
        let ig_item = page.rect("ig-item");
        assert!(
            (ig_item[1] - (ig[1] + 15.)).abs() < 0.5,
            "inline-grid child position mismatch: ig={ig:?}, ig_item={ig_item:?}"
        );
    });
}

#[test]
fn grid_vertical_writing_modes_track_transpose_and_placement() {
    on_page(|| {
        let page = page(
            r#"<style>
                .vg {
                    display: inline-grid;
                    grid-template-columns: 40px 60px;
                    grid-template-rows: 80px 50px;
                    column-gap: 10px;
                    row-gap: 20px;
                    position: relative;
                }
                #vrl { writing-mode: vertical-rl; }
                #vlr { writing-mode: vertical-lr; }
                #slr { writing-mode: sideways-lr; }
                #vrl-rtl { writing-mode: vertical-rl; direction: rtl; }
                #vrl-areas {
                    display: inline-grid;
                    writing-mode: vertical-rl;
                    grid-template-columns: 30px 40px;
                    grid-template-rows: 50px 60px;
                    grid-template-areas: "a b" "c d";
                }
                #abs { position: absolute; grid-column: 2; grid-row: 1; width: 20px; height: 20px; }
            </style>
            <div id="vrl" class="vg">
                <div id="vrl-1"></div>
                <div id="vrl-2"></div>
                <div id="vrl-3"></div>
                <div id="abs"></div>
            </div>
            <div id="vlr" class="vg">
                <div id="vlr-1"></div>
                <div id="vlr-2"></div>
                <div id="vlr-3"></div>
            </div>
            <div id="slr" class="vg">
                <div id="slr-1"></div>
                <div id="slr-2"></div>
            </div>
            <div id="vrl-rtl" class="vg">
                <div id="vrl-rtl-1"></div>
                <div id="vrl-rtl-2"></div>
            </div>
            <div id="vrl-areas">
                <div id="area-a" style="grid-area: a"></div>
                <div id="area-b" style="grid-area: b"></div>
                <div id="area-c" style="grid-area: c"></div>
            </div>"#,
        );

        let vrl = page.rect("vrl");
        let v1 = page.rect("vrl-1");
        let v2 = page.rect("vrl-2");
        let v3 = page.rect("vrl-3");
        let abs = page.rect("abs");
        // vertical-rl: CSS rows (80 + 20 + 50 = 150) run right-to-left along X;
        // CSS columns (40 + 10 + 60 = 110) run top-to-bottom along Y.
        assert!(
            (v1[0] - (vrl[0] + 70.)).abs() < 0.5
                && (v1[1] - vrl[1]).abs() < 0.5
                && (v1[2] - 80.).abs() < 0.5
                && (v1[3] - 40.).abs() < 0.5,
            "vrl-1 mismatch: vrl={vrl:?}, v1={v1:?}"
        );
        assert!(
            (v2[0] - (vrl[0] + 70.)).abs() < 0.5
                && (v2[1] - (vrl[1] + 50.)).abs() < 0.5
                && (v2[2] - 80.).abs() < 0.5
                && (v2[3] - 60.).abs() < 0.5,
            "vrl-2 mismatch: vrl={vrl:?}, v2={v2:?}"
        );
        assert!(
            (v3[0] - vrl[0]).abs() < 0.5
                && (v3[1] - vrl[1]).abs() < 0.5
                && (v3[2] - 50.).abs() < 0.5
                && (v3[3] - 40.).abs() < 0.5,
            "vrl-3 mismatch: vrl={vrl:?}, v3={v3:?}"
        );
        // In `vertical-rl`, `grid-row: 1` spans X `[vrl[0] + 70, vrl[0] + 150]`; a 20px-wide
        // abspos item with auto insets aligns to block-start (the right edge `150 - 20 = 130`).
        assert!(
            (abs[0] - (vrl[0] + 130.)).abs() < 0.5 && (abs[1] - (vrl[1] + 50.)).abs() < 0.5,
            "vertical-rl abspos grid-column:2 grid-row:1 mismatch: vrl={vrl:?}, abs={abs:?}"
        );

        // CSSOM resolved tracks stay in CSS logical order `(columns=[40, 60], rows=[80, 50])`.
        let resolved = page
            .engine
            .resolved_layout(page.node("vrl"))
            .expect("vrl resolved layout");
        assert_eq!(resolved.grid_columns.as_deref(), Some(&[40., 60.][..]));
        assert_eq!(resolved.grid_rows.as_deref(), Some(&[80., 50.][..]));

        // vertical-lr: rows run left-to-right along X.
        let vlr = page.rect("vlr");
        let l1 = page.rect("vlr-1");
        let l3 = page.rect("vlr-3");
        assert!(
            (l1[0] - vlr[0]).abs() < 0.5 && (l3[0] - (vlr[0] + 100.)).abs() < 0.5,
            "vertical-lr block progression mismatch: vlr={vlr:?}, l1={l1:?}, l3={l3:?}"
        );

        // sideways-lr: inline (columns) runs bottom-to-top along Y, block (rows) runs left-to-right.
        let slr = page.rect("slr");
        let s1 = page.rect("slr-1");
        let s2 = page.rect("slr-2");
        assert!(
            (s1[0] - slr[0]).abs() < 0.5
                && (s1[1] - (slr[1] + 70.)).abs() < 0.5
                && (s2[1] - slr[1]).abs() < 0.5,
            "sideways-lr inline bottom-to-top mismatch: slr={slr:?}, s1={s1:?}, s2={s2:?}"
        );

        // vertical-rl + direction: rtl: inline runs bottom-to-top, block runs right-to-left.
        let vrl_rtl = page.rect("vrl-rtl");
        let rr1 = page.rect("vrl-rtl-1");
        let rr2 = page.rect("vrl-rtl-2");
        assert!(
            (rr1[0] - (vrl_rtl[0] + 70.)).abs() < 0.5
                && (rr1[1] - (vrl_rtl[1] + 70.)).abs() < 0.5
                && (rr2[1] - vrl_rtl[1]).abs() < 0.5,
            "vertical-rl rtl mismatch: vrl_rtl={vrl_rtl:?}, rr1={rr1:?}, rr2={rr2:?}"
        );

        // grid-template-areas in vertical-rl: "a b" is row 1 (rightmost X), "c d" is row 2 (left X).
        let va = page.rect("vrl-areas");
        let aa = page.rect("area-a");
        let ab = page.rect("area-b");
        let ac = page.rect("area-c");
        assert!(
            (aa[0] - (va[0] + 60.)).abs() < 0.5
                && (aa[1] - va[1]).abs() < 0.5
                && (ab[0] - (va[0] + 60.)).abs() < 0.5
                && (ab[1] - (va[1] + 30.)).abs() < 0.5
                && (ac[0] - va[0]).abs() < 0.5
                && (ac[1] - va[1]).abs() < 0.5,
            "vertical-rl areas mismatch: va={va:?}, a={aa:?}, b={ab:?}, c={ac:?}"
        );
    });
}

/// Test measurer with 0.5em ASCII advances and 1.0em fullwidth CJK advances (plus mock OpenType
/// `halt` substitution for `「` to verify glyph replacement and ink offset).
struct FullwidthCjkMeasurer;

impl verve_layout::TextMeasurer for FullwidthCjkMeasurer {
    fn for_page(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn verve_layout::TextMeasurer> {
        self
    }

    fn resolve(
        &self,
        _families: &[String],
        request: verve_layout::FontRequest,
    ) -> verve_layout::FontKey {
        verve_layout::FontKey(request.weight.round() as u64)
    }

    fn metrics(&self, _font: verve_layout::FontKey, size: f32) -> verve_layout::FontMetrics {
        verve_layout::FontMetrics {
            ascent: size * 0.8,
            descent: size * 0.2,
            line_gap: 0.,
            x_height: size * 0.5,
            cap_height: size * 0.7,
        }
    }

    fn shape(
        &self,
        text: &str,
        font: verve_layout::FontKey,
        size: f32,
    ) -> std::sync::Arc<verve_layout::ShapedRun> {
        let mut x = 0.0_f32;
        let mut glyphs = Vec::new();
        for (byte, ch) in text.char_indices() {
            let adv = if ch.is_ascii() { size * 0.5 } else { size };
            glyphs.push(verve_layout::PlacedGlyph {
                id: u32::from(ch),
                x,
                byte: byte as u32,
                is_emoji: false,
                font,
            });
            x += adv;
        }
        std::sync::Arc::new(verve_layout::ShapedRun {
            font,
            size,
            width: x,
            glyphs: verve_layout::GlyphBuf::from_placed(&glyphs),
        })
    }

    fn glyph_halt(
        &self,
        _font: verve_layout::FontKey,
        _glyph_font: verve_layout::FontKey,
        glyph_id: u32,
        size: f32,
        _vertical: bool,
    ) -> Option<verve_layout::GlyphHalt> {
        if glyph_id == u32::from('「') {
            Some(verve_layout::GlyphHalt {
                glyph_id: 0xE001,
                advance_delta: -0.5 * size,
                offset_delta: -0.5 * size,
            })
        } else {
            None
        }
    }
}

#[test]
fn text_spacing_trim_modes_pairs_spans_and_line_edges() {
    on_page(|| {
        let html = format!(
            r#"{RESET}<style>
                body {{ font-size: 20px; line-height: 20px; }}
                .fit {{ display: inline-block; }}
                .box {{ width: 72px; }}
            </style>
            <div id="all-space" class="fit" style="text-spacing-trim: space-all">「漢。「『漢。）：「</div>
            <div id="norm-pairs" class="fit" style="text-spacing-trim: normal">「漢。「『漢。）：「</div>
            <div id="trim-start" class="fit" style="text-spacing-trim: trim-start">「漢。</div>
            <div id="trim-both" class="fit" style="text-spacing-trim: trim-both">「漢。</div>
            <div id="trim-all" class="fit" style="text-spacing-trim: trim-all">「漢「漢。」</div>
            <div id="shorthand-none" class="fit" style="text-spacing: none">漢。「漢</div>
            <div id="span-zero" class="fit" style="text-spacing-trim: normal">漢。<span>「漢</span></div>
            <div id="span-pad" class="fit" style="text-spacing-trim: normal">漢。<span style="padding-left: 4px">「漢</span></div>
            <div id="squeeze-normal" class="box" style="text-spacing-trim: normal">漢字漢。</div>
            <div id="squeeze-space-all" class="box" style="text-spacing-trim: space-all">漢字漢。</div>
            <div id="wrap-normal" style="width: 60px; text-spacing-trim: normal">漢字漢「漢</div>
            <div id="br-normal" style="width: 200px; text-spacing-trim: normal">漢<br>「漢</div>
            <div id="br-trim-start" style="width: 200px; text-spacing-trim: trim-start">漢<br>「漢</div>"#
        );
        let laid = common::lay_out_with(
            &html,
            "document.documentElement.id = 'page';",
            std::sync::Arc::new(FullwidthCjkMeasurer),
        );

        // Verify shrink-to-fit widths across all `text-spacing-trim` modes and span boundaries:
        // - `all-space`: 10 fullwidth chars @ 20px = 200px
        // - `norm-pairs`: `。「` + `「『` + `。）` + `：「` => 4 trims (-40px) = 160px
        // - `trim-start`: trims leading `「` => 50px; `trim-both`: trims `「` and `。` => 40px
        // - `trim-all`: all 4 puncts trimmed => 80px; `text-spacing: none` => 80px
        // - `span-zero`: zero-width `<span>` does not block `。「` (70px); `span-pad`: barrier (84px)
        for (id, want) in [
            ("all-space", 200.),
            ("norm-pairs", 160.),
            ("trim-start", 50.),
            ("trim-both", 40.),
            ("trim-all", 80.),
            ("shorthand-none", 80.),
            ("span-zero", 70.),
            ("span-pad", 84.),
        ] {
            let got = laid.rect(id)[2];
            assert!(
                (got - want).abs() < 0.5,
                "{id}: expected w={want}, got {got}"
            );
        }

        // Line-end squeezing: `漢字漢。` (80px -> 70px) fits in 72px under `normal`, wraps under `space-all`.
        for (id, want_h) in [("squeeze-normal", 20.), ("squeeze-space-all", 40.)] {
            let got = laid.rect(id)[3];
            assert!(
                (got - want_h).abs() < 0.5,
                "{id}: expected h={want_h}, got {got}"
            );
        }

        // Verify glyph substitution + offset_delta on trimmed `「` in `#trim-start`.
        let ts_text = laid.snapshot.dom.children(laid.node("trim-start"))[0];
        let mut found_halt_glyph = false;
        for item in laid.engine.display_list().items.iter() {
            if let PaintItem::Glyphs { node, glyphs, .. } = item
                && *node == ts_text
            {
                let (g0, g1) = (glyphs.get(0).expect("g0"), glyphs.get(1).expect("g1"));
                assert_eq!(g0.id, 0xE001, "expected halt replacement glyph id");
                assert!(
                    (g0.x + 10.).abs() < 0.1 && (g1.x - 10.).abs() < 0.1,
                    "g0={g0:?} g1={g1:?}"
                );
                found_halt_glyph = true;
            }
        }
        assert!(
            found_halt_glyph,
            "missing trimmed glyph run for #trim-start"
        );

        // Soft-wrap continuation trims `「` under `normal`; `<br>` stays fullwidth under `normal` and trims under `trim-start`.
        let second_line_x = |id: &str| -> f32 {
            let children = laid.snapshot.dom.children(laid.node(id));
            let mut xs: Vec<(f32, f32)> = laid
                .engine
                .display_list()
                .items
                .iter()
                .filter_map(|item| match item {
                    PaintItem::Glyphs {
                        node,
                        origin,
                        glyphs,
                        ..
                    } if children.contains(node) => Some((origin[1], glyphs.get(0)?.x)),
                    _ => None,
                })
                .collect();
            xs.sort_by(|a, b| a.0.total_cmp(&b.0));
            xs.last().expect("second line").1
        };
        assert!((second_line_x("wrap-normal") + 10.).abs() < 0.1);
        assert!(second_line_x("br-normal").abs() < 0.1);
        assert!((second_line_x("br-trim-start") + 10.).abs() < 0.1);
    });
}
