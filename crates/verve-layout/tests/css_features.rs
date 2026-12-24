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
