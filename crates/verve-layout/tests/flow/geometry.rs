//! The boxes `client*` and `offset*` are read from: each element's padding box in its border box,
//! and its place in the padding edge of its `offsetParent`, unrounded and in layout coordinates.
//! The numbers are those Electron 39.8.10 answered for markup like the fixture
//! `tests/electron/apps/geometry`'s (rounded there), or its own, said in the comments.

use crate::common::{Laid, lay_out, on_page};
use verve_dom::Rect;

const RESET: &str = "<style>html,body{margin:0}.s{overflow:auto;scrollbar-width:none}</style>";

/// A page whose `<body>` and root element have an id, so that they can be named.
fn page(html: &str, script: &str) -> Laid {
    let script =
        format!("document.body.id = 'body'; document.documentElement.id = 'html'; {script}");
    lay_out(&format!("{RESET}{html}"), &script)
}

#[test]
fn flex_static_position_distinguishes_normal_auto_and_own_writing_mode() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 div { display:flex; position:relative; align-items:center; width:80px; height:40px }
                 span { position:absolute; width:20px; height:10px }
                 #normal, #reverse { align-self:normal }
                 #vertical { writing-mode:vertical-rl }
                 #vertical span { align-self:self-start }
                 #orthogonal { writing-mode:horizontal-tb }
               </style>
               <div><span id="auto"></span><span id="normal"></span></div>
               <div style="flex-wrap:wrap-reverse"><span id="reverse"></span></div>
               <div id="vertical"><span id="parallel"></span><span id="orthogonal"></span></div>"#,
            "",
        );
        laid.expect_rects(&[
            ("auto", [0., 15., 20., 10.]),
            ("normal", [0., 0., 20., 10.]),
            ("reverse", [0., 70., 20., 10.]),
            ("parallel", [60., 80., 20., 10.]),
            ("orthogonal", [0., 80., 20., 10.]),
        ]);
    });
}

#[test]
fn reparented_flex_abspos_static_alignment_in_reversed_axes() {
    on_page(|| {
        let page = page(
            r#"<style>
                section { position: relative; }
                div { display: flex; width: 100px; height: 100px; direction: rtl;
                      justify-content: flex-start; align-items: flex-start; }
                i { position: absolute; width: 30px; height: 20px; }
                #vertical { writing-mode: vertical-rl; }
                #vertical i { width: 20px; height: 35px; }
                #end { align-items: flex-end; }
               </style>
               <section><div id="rtl"><i id="wide"></i></div></section>
               <section><div id="vertical"><i id="tall"></i></div></section>
               <section><div id="end"><i id="bottom"></i></div></section>"#,
            "",
        );
        for (container, child, expected) in [
            ("rtl", "wide", [70., 0.]),
            ("vertical", "tall", [80., 65.]),
            ("end", "bottom", [70., 80.]),
        ] {
            let parent = page.engine.rect(page.node(container)).expect("container");
            let rect = page.engine.rect(page.node(child)).expect("child");
            assert_eq!([rect.x - parent.x, rect.y - parent.y], expected, "{child}");
        }
    });
}

impl Laid {
    /// `[x, y, width, height]` of the element's `client*` box.
    fn client(&self, id: &str) -> Option<[f32; 4]> {
        let Rect {
            x,
            y,
            width,
            height,
        } = self.engine.client_box(self.node(id))?;
        Some([x, y, width, height])
    }

    /// The `offsetParent` of the element and its place from that parent's padding edge.
    fn offset(&self, id: &str) -> (Option<String>, [f32; 4]) {
        let place = self
            .engine
            .offset_box(self.node(id))
            .unwrap_or_else(|| panic!("{id} has no place"));
        let rect = place.rect;
        (
            place.parent.map(|parent| self.name(parent)),
            [rect.x, rect.y, rect.width, rect.height],
        )
    }
}

fn parent(name: &str) -> Option<String> {
    Some(name.to_owned())
}

#[test]
fn classic_scrollbar_gutters_change_client_size_without_changing_border_box() {
    on_page(|| {
        let page = page(
            r#"<style>
                html { scrollbar-gutter: stable; scrollbar-width: thin }
                .scroller { width: 100px; height: 100px; overflow: auto }
                .stable { scrollbar-gutter: stable; scrollbar-width: auto }
                .thin { scrollbar-width: thin }
                #rtl { direction: rtl }
                #vertical { writing-mode: vertical-rl }
                #hidden { scrollbar-width: none }
                .wide { width: 150px; height: 20px }
                #tall { height: 200px }
               </style>
               <div id="rtl" class="scroller stable"><div id="tall"></div></div>
               <div id="vertical" class="scroller stable"><div class="wide"></div></div>
               <div id="both" class="scroller thin"><div style="width:100px;height:150px"></div></div>
               <div id="fits" class="scroller thin"></div>
               <div id="hidden" class="scroller stable"><div class="wide"></div></div>"#,
            "",
        );
        assert_eq!(page.client("rtl"), Some([15., 0., 85., 100.]));
        assert_eq!(page.offset("rtl").1[2..], [100., 100.]);
        assert_eq!(page.offset("tall").1[0], 15.);
        assert_eq!(page.client("vertical"), Some([0., 0., 100., 85.]));
        assert_eq!(page.client("both"), Some([0., 0., 92., 92.]));
        assert_eq!(page.client("fits"), Some([0., 0., 100., 100.]));
        assert_eq!(page.client("hidden"), Some([0., 0., 100., 100.]));
        assert_eq!(
            page.engine.scroll_extent(page.node("hidden")),
            Some([150., 100.])
        );
        assert_eq!(
            page.engine.clamped_scroll(page.node("both"), [200., 200.]),
            Some(([0., 0.], [8., 58.]))
        );
        assert_eq!(
            page.engine
                .clamped_scroll(page.node("hidden"), [200., 200.]),
            Some(([0., 0.], [50., 0.]))
        );
        let root = page.client("html").expect("viewport client box");
        assert_eq!(root[2], page.offset("body").1[2]);
    });
}

#[test]
fn root_classic_scrollbars_share_the_viewport_origin_with_fixed_boxes() {
    on_page(|| {
        for (mode, expected_port, expected_gutters, expected_tracks) in [
            (
                "direction: rtl",
                Rect::new(8., 0., 784., 592.),
                [0., 8., 8., 8.],
                [false, true],
            ),
            (
                "writing-mode: vertical-rl; direction: rtl",
                Rect::new(8., 8., 792., 584.),
                [8., 0., 8., 8.],
                [true, true],
            ),
            (
                "writing-mode: vertical-lr",
                Rect::new(0., 8., 792., 584.),
                [8., 8., 8., 0.],
                [false, false],
            ),
            (
                "writing-mode: sideways-lr",
                Rect::new(0., 8., 792., 584.),
                [8., 8., 8., 0.],
                [true, false],
            ),
        ] {
            let mut page = page(
                &format!(
                    r#"<style>
                    html {{ {mode}; overflow: scroll; scrollbar-width: thin;
                            scrollbar-gutter: stable both-edges }}
                    body {{ width: 1000px; height: 1000px }}
                    #fixed {{ position: fixed; top: 0; left: 0; width: 20px; height: 10px }}
                    </style><div id="fixed"></div>"#
                ),
                "",
            );
            let scroller = page
                .items_of("html")
                .into_iter()
                .find_map(|item| match item {
                    verve_layout::PaintItem::Scroller {
                        viewport,
                        scrollbar_style: Some(style),
                        ..
                    } => Some((viewport, style.gutters, style.tracks_on_start)),
                    _ => None,
                });
            assert_eq!(
                scroller,
                Some((expected_port, expected_gutters, expected_tracks)),
                "{mode}",
            );
            assert_eq!(
                page.engine.rect(page.node("fixed")),
                Some(Rect::new(expected_port.x, expected_port.y, 20., 10.)),
                "{mode}",
            );
            page.expect_extent("html", [1000., 1000.]);
            let [top, left] = expected_tracks;
            let delta = [if left { -20. } else { 20. }, if top { -20. } else { 20. }];
            let before = page.rect("body");
            page.scroll_to("html", delta[0], delta[1]);
            assert_eq!(
                page.rect("body"),
                [before[0] - delta[0], before[1] - delta[1], 1000., 1000.],
                "{mode}"
            );
            assert_eq!(
                page.rect("fixed"),
                [expected_port.x, expected_port.y, 20., 10.],
                "{mode}"
            );
        }
    });
}

#[test]
fn overflow_clip_margin_counts_only_visible_descendant_overflow() {
    on_page(|| {
        let page = page(
            r#"<style>
                .scroller { width: 100px; height: 100px; overflow: auto; scrollbar-width: thin }
                .clip { width: 100px; height: 100px; overflow: clip }
                .child { width: 200px; height: 200px; position: relative; top: -50px; left: -50px }
               </style>
               <div id="small" class="scroller"><div><div class="clip" style="overflow-clip-margin:10px"><div class="child"></div></div></div></div>
               <div id="large" class="scroller"><div class="clip" style="overflow-clip-margin:100px"><div class="child"></div></div></div>
               <div id="empty" class="scroller"><div class="clip" style="overflow-clip-margin:100px"></div></div>
               <div id="hidden" class="scroller"><div class="clip" style="overflow:hidden;overflow-clip-margin:100px"><div class="child"></div></div></div>"#,
            "",
        );
        for (name, extent, client) in [
            ("small", 110., 92.),
            ("large", 150., 92.),
            ("empty", 100., 100.),
            ("hidden", 100., 100.),
        ] {
            assert_eq!(
                page.engine.scroll_extent(page.node(name)),
                Some([extent; 2])
            );
            assert_eq!(page.client(name), Some([0., 0., client, client]));
        }
    });
}

#[test]
fn a_client_box_is_the_padding_box_in_the_border_box() {
    on_page(|| {
        let page = page(
            r#"<div id="b" style="width:100px;height:50px;border-style:solid;border-width:1px 2px 4px 6px;padding:3px 5px 7px 9px"></div>
               <div id="gone" style="display:none"></div><div id="wrap" style="display:contents"></div>
               <div><span id="inline">x</span></div>"#,
            "",
        );
        // Electron: `clientTop` 1, `clientLeft` 6, `clientWidth` 114, `clientHeight` 60.
        assert_eq!(page.client("b"), Some([6., 1., 114., 60.]));
        // The root element's is the viewport; no box and an inline element have none.
        assert_eq!(page.client("html"), Some([0., 0., 800., 600.]));
        for id in ["gone", "wrap", "inline"] {
            assert_eq!(page.client(id), None, "{id}");
        }
    });
}

#[test]
fn offsets_are_from_the_padding_edge_of_the_nearest_positioned_ancestor() {
    on_page(|| {
        let page = page(
            r#"<div id="o1" style="position:relative;left:5px;top:3px;width:150px;height:80px;border:2px solid;padding:4px">
                 <div id="sc" class="s" style="width:100px;height:50px;margin:6px 0 0 8px;border:1px solid;padding:2px">
                   <div id="k" style="margin:20px 0 0 5px;width:200px;height:150px"></div></div></div>
               <div id="o2" class="s" style="position:relative;width:120px;height:60px;border:3px solid;padding:5px">
                 <div id="abs" style="position:absolute;top:40px;left:15px;width:10px;height:10px"></div></div>"#,
            "",
        );
        // The relative box is moved by its offsets, and its child is from its padding edge.
        assert_eq!(page.offset("o1"), (parent("body"), [5., 3., 162., 92.]));
        assert_eq!(page.offset("sc"), (parent("o1"), [12., 10., 106., 56.]));
        assert_eq!(page.offset("k"), (parent("o1"), [20., 33., 200., 150.]));
        assert_eq!(page.offset("abs"), (parent("o2"), [15., 40., 10., 10.]));
    });
}

#[test]
fn a_scroll_is_not_in_an_offset_and_a_transform_is_not_either() {
    on_page(|| {
        let mut page = page(
            r#"<div id="o" class="s" style="position:relative;width:120px;height:60px">
                 <div style="height:200px;width:90px"></div><div id="below" style="width:10px;height:10px"></div></div>
               <div id="t" style="margin-left:10px;width:60px;height:30px;transform:translate(20px,30px) scale(2)">
                 <div style="height:4px"></div><div id="in" style="margin-left:5px;width:10px;height:10px"></div></div>"#,
            "",
        );
        let before = page.offset("below");
        page.scroll_to("o", 0., 25.);
        assert_eq!(page.offset("below"), before);
        assert_eq!(before, (parent("o"), [0., 200., 10., 10.]));
        // The box stays where it is laid out, and what is in it is from its padding edge: a
        // transformed ancestor is an `offsetParent` in Chromium (Electron 39.8.10).
        assert_eq!(page.offset("t"), (parent("body"), [10., 60., 60., 30.]));
        assert_eq!(page.offset("in"), (parent("t"), [5., 4., 10., 10.]));
    });
}

#[test]
fn what_holds_fixed_boxes_is_an_offset_parent_like_a_positioned_box() {
    on_page(|| {
        let page = page(
            r#"<div id="f" style="filter:blur(0px);width:60px;height:30px"><div id="f-in" style="width:10px;height:10px"></div></div>
               <div id="w" style="will-change:transform;width:60px;height:30px"><div id="w-in" style="width:10px;height:10px"></div></div>
               <div id="c" style="contain:layout;width:60px;height:30px"><div id="c-in" style="width:10px;height:10px"></div></div>
               <div id="p" style="perspective:100px;width:60px;height:30px"><div id="p-in" style="width:10px;height:10px"></div></div>
               <div id="plain" style="width:60px;height:30px"><div id="plain-in" style="width:10px;height:10px"></div></div>"#,
            "",
        );
        for holder in ["f", "w", "c", "p"] {
            assert_eq!(
                page.offset(&format!("{holder}-in")).0,
                parent(holder),
                "{holder}"
            );
        }
        assert_eq!(page.offset("plain-in").0, parent("body"));
    });
}

#[test]
fn a_cell_is_the_parent_of_what_is_static_in_it_and_a_table_of_the_cell() {
    on_page(|| {
        let page = page(
            r#"<table id="t" style="border-spacing:3px"><tr><td id="td" style="width:50px;height:30px;padding:2px;border:1px solid">
                 <div id="in" style="width:10px;height:10px"></div></td></tr></table>
               <table><tr><td id="rel" style="position:relative;width:50px;height:30px"></td></tr></table>"#,
            "",
        );
        // Electron: the cell is at (3, 3) in the table, past its border spacing.
        assert_eq!(page.offset("td"), (parent("t"), [3., 3., 56., 36.]));
        assert_eq!(page.offset("in").0, parent("td"));
        assert_eq!(page.offset("t").0, parent("body"));
        // A positioned cell skips the table, which only a static element takes.
        assert_eq!(page.offset("rel").0, parent("body"));
    });
}

#[test]
fn body_and_the_root_element_are_at_the_origin_with_no_parent() {
    on_page(|| {
        let page = lay_out(
            "<style>html{margin:0}body{margin:5px 7px;border:3px solid;padding:2px 4px}</style><div id=\"a\" style=\"width:10px;height:10px\"></div>",
            "document.body.id = 'body'; document.documentElement.id = 'html';",
        );
        // Electron: `body.offsetTop` and `offsetLeft` are 0 whatever its margin, and what is in
        // it is from the document's origin, not from the body's border or padding.
        assert_eq!(page.offset("body"), (None, [0., 0., 786., 20.]));
        assert_eq!(page.offset("a"), (parent("body"), [14., 10., 10., 10.]));
    });
}

#[test]
fn a_fixed_box_is_in_the_viewport_and_a_sticky_one_is_where_it_was_pushed() {
    on_page(|| {
        let mut page = page(
            r#"<div id="fix" style="position:fixed;left:30px;top:20px;width:40px;height:30px"></div>
               <div id="st" class="s" style="width:100px;height:50px;border:1px solid"><div style="height:20px"></div>
                 <div id="stick" style="position:sticky;top:0;height:10px;width:30px"></div><div style="height:200px"></div></div>
               <div style="height:1000px"></div>"#,
            "",
        );
        page.scroll_to("html", 0., 40.);
        assert_eq!(page.offset("fix"), (None, [30., 20., 40., 30.]));
        // The sticky box is held at the top of its container: it was 20 down in the content and
        // the container is scrolled by 40, so it is pushed 20 (Electron: 20 more than in flow).
        let flow = page.offset("stick").1[1];
        page.scroll_to("st", 0., 40.);
        let place = page.offset("stick");
        assert_eq!(place.0, parent("body"));
        assert_eq!(place.1[1], flow + 20.);
    });
}

#[test]
fn an_inline_element_is_at_its_first_line_and_as_big_as_all_of_them() {
    on_page(|| {
        let page = page(
            r#"<div id="box" style="position:relative;font:0/0 Arial"><i style="display:inline-block;width:30px;height:10px"></i><span id="span"><i style="display:inline-block;width:20px;height:10px"></i><br><i style="display:inline-block;width:50px;height:10px"></i></span></div>"#,
            "",
        );
        // Electron: `offsetLeft` 30 and `offsetTop` 10 (the first line's), `offsetWidth` 50 and
        // `offsetHeight` 10 (the lines' bounding box: from 0 to 50, from 10 to 20).
        assert_eq!(page.offset("span"), (parent("box"), [30., 10., 50., 10.]));
    });
}

#[test]
fn a_slotted_node_passes_over_a_positioned_ancestor_in_the_shadow_tree() {
    on_page(|| {
        let page = page(
            r#"<div id="host" style="width:60px;height:30px"><div id="slotted" style="width:20px;height:10px"></div></div>
               <div id="host2" style="position:relative;width:60px;height:30px"></div>"#,
            "document.getElementById('host').attachShadow({ mode: 'open' }).innerHTML = '<div id=\"pos\" style=\"position:relative;margin-left:9px;width:50px;height:30px\"><slot></slot></div>';
             document.getElementById('host2').attachShadow({ mode: 'open' }).innerHTML = '<div id=\"inner\" style=\"width:10px;height:10px\"></div>';",
        );
        // Electron: `offsetParent` of the slotted node is the body, not the shadow tree's box.
        assert_eq!(page.offset("slotted"), (parent("body"), [9., 0., 20., 10.]));
        assert_eq!(page.offset("pos").0, parent("body"));
        // An element in a shadow tree can have its host for a parent.
        assert_eq!(page.offset("inner").0, parent("host2"));
    });
}

#[test]
fn what_the_body_is_the_parent_of_is_from_the_root_element_or_from_a_positioned_body() {
    on_page(|| {
        // Electron: with the root element's margin 3, border 5 and padding 2, and the body's
        // margin 8, border 2 and padding 4 (the body not positioned), a block in the flow reads 21
        // (its place less the 3 of the root element's margin), and a box placed in the initial
        // containing block reads from the document's origin.
        let page = lay_out(
            "<style>html{margin:3px;border:5px solid;padding:2px}body{margin:8px;border:2px solid;padding:4px}</style><div id=\"flow\" style=\"width:40px;height:20px\"></div><div id=\"abs\" style=\"position:absolute;top:10px;left:10px;width:10px;height:10px\"></div>",
            "document.body.id = 'body'; document.documentElement.id = 'html';",
        );
        assert_eq!(page.offset("flow"), (parent("body"), [21., 21., 40., 20.]));
        assert_eq!(page.offset("abs"), (parent("body"), [10., 10., 10., 10.]));
        assert_eq!(page.offset("html"), (None, [3., 3., 794., 62.]));
        assert_eq!(page.client("html"), Some([5., 5., 800., 600.]));
        // Electron: a positioned body is the origin, at its border box.
        let page = lay_out(
            "<style>html{margin:3px}body{position:relative;margin:8px;border:2px solid;padding:4px}</style><div id=\"flow\" style=\"width:40px;height:20px\"></div><div id=\"abs\" style=\"position:absolute;top:10px;left:10px;width:10px;height:10px\"></div><div id=\"rel\" style=\"position:relative;top:1px;left:2px;width:10px;height:10px\"></div>",
            "document.body.id = 'body';",
        );
        assert_eq!(page.offset("flow").1, [6., 6., 40., 20.]);
        assert_eq!(page.offset("abs").1[..2], [12., 12.]);
        assert_eq!(page.offset("rel").1[..2], [8., 27.]);
    });
}

#[test]
fn rows_are_as_big_as_their_cells_and_a_table_client_box_takes_its_border_in() {
    on_page(|| {
        let page = page(
            r#"<table id="t" style="table-layout:fixed;width:107px;border-spacing:3px"><tbody id="tb"><tr id="tr"><td style="width:50px;height:30px;padding:2px;border:1px solid"></td><th style="width:40px;height:30px;padding:1px"></th></tr></tbody></table>
               <table id="b" style="table-layout:fixed;width:80px;border:3px solid;border-spacing:2px"><tr><td style="width:70px;height:20px;padding:0"></td></tr></table>
               <span id="empty"></span>"#,
            "",
        );
        // Electron: the row and its group are at (3, 3) in the table, a row is as wide as the
        // table's content less its spacing at the ends; they have no border, so `client` is all.
        assert_eq!(page.offset("tr"), (parent("t"), [3., 3., 101., 36.]));
        assert_eq!(page.offset("tb"), (parent("t"), [3., 3., 101., 36.]));
        assert_eq!(page.client("tr"), Some([0., 0., 101., 36.]));
        // A table's client box is its border box, and starts after its border.
        assert_eq!(page.client("b"), Some([3., 3., 80., 30.]));
        // An element with nothing on a line is a point, and has a parent.
        assert_eq!(page.offset("empty").0, parent("body"));
        assert_eq!(page.client("empty"), None);
    });
}

#[test]
fn a_fixed_box_in_a_transformed_ancestor_has_it_for_its_parent_whatever_is_between() {
    on_page(|| {
        let page = page(
            r#"<div id="t" style="transform:translate(5px,6px);width:100px;height:100px"><div id="r" style="position:relative;left:3px;top:4px;width:50px;height:50px"><div id="f" style="position:fixed;left:7px;top:9px;width:10px;height:10px"></div></div></div>
               <div id="h" style="width:60px;height:30px"><div id="s" style="position:fixed;left:11px;top:12px;width:10px;height:10px"></div></div>"#,
            "document.getElementById('h').attachShadow({ mode: 'open' }).innerHTML = '<div style=\"transform:translate(1px,1px);width:50px;height:20px\"><slot></slot></div>';",
        );
        // Electron: the transformed box, not the relative one under it, and the slotted box does
        // not see the transformed box in the shadow tree: it reads the body.
        assert_eq!(page.offset("f").0, parent("t"));
        assert_eq!(page.offset("s").0, parent("body"));
    });
}

#[test]
fn an_inline_host_of_a_shadow_tree_is_as_big_as_the_blocks_in_it_and_a_row_as_its_cells() {
    on_page(|| {
        let page = page(
            r#"<user-card id="uc"></user-card>
               <table style="table-layout:fixed;width:200px;border-spacing:0"><tr id="r"><td id="c" rowspan="2" style="width:50px;height:30px;padding:0"><div id="pop" style="position:absolute;top:100px;width:10px;height:10px"></div></td></tr><tr id="r2"><td style="width:50px;height:10px;padding:0"></td></tr></table>"#,
            "document.getElementById('uc').attachShadow({ mode: 'open' }).innerHTML = '<div style=\"width:30px;height:12px\"></div>';",
        );
        // The component is `display: inline` and holds a block: it reads the block's height and
        // has a parent, though it makes no box (Electron: a block in an inline spans the line).
        let (parent_of, rect) = page.offset("uc");
        assert_eq!((parent_of, rect[3]), (parent("body"), 12.));
        // A row is its own cells: not a cell that spans down, and not what is placed in a cell.
        assert!(page.offset("r").1[3] <= 30.);
    });
}

#[test]
fn a_block_of_lines_scrolls_as_far_as_it_shows_unless_its_lines_overflow() {
    on_page(|| {
        let page = page(
            r#"<div id="li" style="width:100px;height:40px;line-height:40px;border-top:1px solid;padding:0 3px">item</div>"#,
            "",
        );
        // The border is outside the scrolled area and the end padding is in it: nothing to scroll.
        assert_eq!(page.client("li").map(|c| [c[2], c[3]]), Some([106., 40.]));
        page.expect_extent("li", [106., 40.]);
    });
}

#[test]
fn a_block_without_a_border_and_a_control_scroll_by_what_they_show_too() {
    on_page(|| {
        let page = page(
            r#"<div id="plain" style="width:100px;height:40px;line-height:40px;padding:0 3px">item</div>
               <input id="inp" type="text" style="box-sizing:border-box;width:80px;height:24px">"#,
            "",
        );
        page.expect_extent("plain", [106., 40.]);
        // A control is not as big as it is made to look: 76 of 80, less its two borders.
        page.expect_extent("inp", [76., 20.]);
    });
}

#[test]
fn a_cell_grows_to_its_column_and_row() {
    on_page(|| {
        let page = page(
            r#"<table style="table-layout:fixed;width:107px;border-spacing:3px"><tr><td style="width:50px;height:30px;padding:2px;border:1px solid"></td><th id="th" style="width:40px;height:30px;padding:1px"></th></tr>
               <tr><td id="td" style="width:50px;height:30px"></td></tr></table>"#,
            "",
        );
        // Electron: the second row's 50px cell is the 56px of the first row's, and the 36px row
        // holds a cell given 30px of height.
        assert_eq!(page.offset("td").1[2], 56.);
        assert_eq!(page.offset("th").1[3], 36.);
    });
}

#[test]
fn a_cell_keeps_its_width_in_a_table_of_auto_width() {
    on_page(|| {
        let page = page(
            r#"<table id="t" style="border-spacing:3px"><tr><td id="a" style="width:50px;height:20px;padding:0"></td><td id="b" style="width:40px;height:20px;padding:0"></td></tr></table>"#,
            "",
        );
        // The table is as wide as its room here, where Chromium shrinks it to its content (so
        // there the second cell starts at 56): the cells are not stretched to its columns, each
        // is as wide as it is given. Where the second starts is the auto-width table's gap
        // (P30/P33): the free room is shared out between the columns.
        assert_eq!(page.offset("a").1, [3., 3., 50., 20.]);
        assert_eq!(page.offset("b").1[2..], [40., 20.]);
    });
}

#[test]
fn the_end_padding_is_in_the_extent_only_past_the_padding_box_and_not_after_an_offset() {
    on_page(|| {
        let page = page(
            r#"<div id="a" style="height:100px;padding-bottom:8px"><div style="position:relative;height:103px"></div></div>
               <div id="b" style="width:100px;padding:0 4px"><div style="position:relative;left:10px;width:100px;height:10px"></div></div>
               <div id="d" style="width:100px;padding:0 4px"><div style="position:relative;left:2px;width:100px;height:10px"></div></div>
               <div id="e" style="width:100px;padding:0 4px"><div style="width:120px;height:10px"></div></div>"#,
            "",
        );
        // Electron: 103 down is in the padding box of 108, so there is nothing to scroll; 4 + 100
        // + 10 is past the box, and the end padding does not follow an offset (114, not 118), nor a
        // box that does not scroll (4 + 120 = 124).
        page.expect_extent("a", [800., 108.]);
        page.expect_extent("b", [114., 10.]);
        page.expect_extent("d", [108., 10.]);
        page.expect_extent("e", [124., 10.]);
    });
}

#[test]
fn style_offset_parent_agrees_with_layout_engine_across_cases() {
    on_page(|| {
        let mut page = page(
            r#"
            <div id="rel" style="position:relative;width:120px;height:60px">
              <div id="child" style="width:10px;height:10px"></div>
              <span id="inline">hi</span>
              <div id="gone" style="display:none"><div id="under-gone"></div></div>
              <div id="contents" style="display:contents;position:relative"><div id="under-contents"></div></div>
              <div id="fix-vp" style="position:fixed;width:10px;height:10px"></div>
            </div>
            <div id="tx" style="transform:translate(5px,6px);width:100px;height:60px">
              <div id="rel-in-tx" style="position:relative"><div id="fix-tx" style="position:fixed"></div></div>
            </div>
            <div id="flt" style="filter:blur(0px)"><div id="in-flt"></div></div>
            <div id="wc" style="will-change:transform"><div id="in-wc"></div></div>
            <div id="ct" style="contain:layout"><div id="in-ct"></div></div>
            <div id="trns" style="translate:4px 2px"><div id="in-trns"></div></div>
            <div id="flex" style="display:flex"><span id="flex-rel" style="position:relative"><i id="in-flex-rel"></i></span></div>
            <table id="tbl"><tbody id="tb"><tr id="tr"><td id="td"><div id="in-td"></div><div id="rel-td" style="position:relative"></div></td></tr></tbody></table>
            <div id="host" style="width:60px;height:30px"><div id="slotted" style="width:10px;height:10px"></div><div id="unslotted" slot="missing"></div></div>
            <div id="host2" style="position:relative;width:60px;height:30px"></div>
            "#,
            r#"
            document.getElementById('host').attachShadow({ mode: 'open' }).innerHTML =
              '<div id="spos" style="position:relative;width:50px;height:20px"><slot></slot></div>';
            document.getElementById('host2').attachShadow({ mode: 'open' }).innerHTML =
              '<div id="sinner" style="width:10px;height:10px"></div>';
            "#,
        );
        page.document.set_style_offset_parent(true);
        let ids = "html body rel child inline gone under-gone contents under-contents fix-vp \
                   tx fix-tx in-flt in-wc in-ct in-trns in-flex-rel tbl tb tr td in-td rel-td \
                   slotted unslotted"
            .split_whitespace();
        for id in ids {
            let expected = page
                .engine
                .offset_box(page.node(id))
                .and_then(|place| place.parent)
                .map(|parent| page.name(parent))
                .unwrap_or_else(|| "null".to_owned());
            let actual = verve::print(
                &page
                    .runtime
                    .eval(&format!(
                        "(() => {{ const p = document.getElementById('{id}').offsetParent; return p ? p.id : 'null'; }})()"
                    ))
                    .expect("offsetParent evals"),
            );
            assert_eq!(actual, expected, "offsetParent mismatch for #{id}");
        }
        // Shadow tree inner element sees its positioned host, matching layout.
        let inner_actual = verve::print(
            &page
                .runtime
                .eval("document.getElementById('host2').shadowRoot.getElementById('sinner').offsetParent.id")
                .expect("shadow inner offsetParent"),
        );
        assert_eq!(inner_actual, "host2");
    });
}
