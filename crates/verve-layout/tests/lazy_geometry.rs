//! 滚动后读取布局坐标和尺寸，只有需要视口位置的查询才应生成全页位置表。

mod common;

use common::{lay_out, on_page};

#[test]
fn svg_materialization_refreshes_rects_without_losing_wrapped_inline_geometry() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body{margin:0} #wrap{display:contents} #lines{width:70px}</style>
            <div id="lines"><span id="words">one two three four five six</span></div>
            <div id="wrap"><svg id="svg" width="80" height="40" viewBox="0 0 80 40">
              <rect id="shape" x="5" y="6" width="30" height="20" fill="red"/>
            </svg></div><div style="height:1600px"></div>"#,
            "",
        );
        let shape = page.node("shape");
        let words = page.node("words");
        let wrap = page.node("wrap");
        let mut engine =
            verve_layout::LayoutEngine::new(std::sync::Arc::new(verve_layout::HeadlessMeasurer));
        engine.update_geometry(&page.snapshot, &verve_dom::Changes::default());
        let lines = engine.client_rects(words);
        assert!(lines.len() > 1);
        assert!(!engine.rects().any(|(id, _)| id == shape));
        assert!(!engine.has_drawings());
        let initial = engine.svg_box(shape).client.expect("SVG child");
        assert_eq!(engine.rect(shape), Some(initial));
        assert_eq!(engine.client_rects(words), lines);
        assert_eq!(engine.bounding_rect(wrap), page.engine.bounding_rect(wrap));
        assert!(!engine.has_display_list());
        let _ = engine.ensure_display_list();
        for y in [55., 0.] {
            let request = verve_dom::ScrollRequest::To {
                node: page.node("html"),
                left: None,
                top: Some(y),
            };
            let moved = engine.apply_scroll_deferred(&request);
            assert!(!moved.is_empty());
            assert_eq!(moved, page.engine.apply_scroll(&request));
            let client = engine.svg_box(shape).client.expect("SVG child");
            assert_eq!(client.y, initial.y - y);
            assert_eq!(engine.rect(shape), Some(client));
            assert_eq!(engine.client_rects(words), page.engine.client_rects(words));
            assert_eq!(engine.bounding_rect(wrap), page.engine.bounding_rect(wrap));
        }
    });
}

#[test]
fn sizes_and_offsets_after_scrolling_keep_viewport_tables_lazy() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body{margin:0} #scroll{width:180px;height:80px;overflow:auto}
            #item{width:96px;height:42px;border:2px solid;transform:scale(1.5)}
            #tail{height:1100px} #wrap{display:contents}</style>
            <div id="scroll"><div id="wrap"><div id="item"></div></div>
            <div style="width:65px"><span id="inline">one two three four five</span></div>
            <table id="table"><tr id="row"><td>cell</td></tr></table>
            <div id="gone" hidden></div><div style="height:300px"></div></div>
            <div id="tail"></div>"#,
            "",
        );
        let nodes = [
            "html", "scroll", "wrap", "item", "inline", "table", "row", "gone",
        ]
        .map(|id| page.node(id));
        let before = nodes.map(|node| {
            (
                page.engine.client_box(node),
                page.engine.offset_box(node),
                page.engine.scroll_extent(node),
            )
        });
        let item = before[3].1.expect("item").rect;
        assert_eq!([item.width, item.height], [100., 46.]);
        assert!(before[4].1.is_some() && before[6].1.is_some());
        assert!(before[2].1.is_none() && before[7].1.is_none());
        assert_eq!(
            page.scroll_to("scroll", 0., 50.),
            vec![(nodes[1], [0., 50.])]
        );
        assert!(!page.engine.is_placed());
        for _ in 0..2 {
            for (node, expected) in nodes.into_iter().zip(before) {
                assert_eq!(page.engine.client_box(node), expected.0);
                assert!(!page.engine.is_placed(), "client {node:?}");
                assert_eq!(page.engine.offset_box(node), expected.1);
                assert!(!page.engine.is_placed(), "offset {node:?}");
                assert_eq!(page.engine.scroll_extent(node), expected.2);
                assert!(!page.engine.is_placed(), "extent {node:?}");
            }
        }
        assert_eq!(page.engine.scroll_offset(nodes[1]), [0., 50.]);
        assert!(page.engine.rect(nodes[3]).expect("scrolled item").y < -49.);
    });
}

#[test]
fn only_the_sticky_box_needs_the_new_push_after_scrolling() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>body{margin:0} #pin{position:sticky;top:0;height:50px}
            #child{width:75px;height:20px}</style>
            <div id="pin"><div id="child"></div></div><div style="height:1800px"></div>"#,
            "",
        );
        let pin = page.node("pin");
        let child = page.node("child");
        let initial = page.engine.offset_box(child).expect("child");
        assert_eq!(initial.parent, Some(pin));
        for y in [120., 210., 0.] {
            assert!(!page.scroll_to("html", 0., y).is_empty());
            assert!(!page.engine.is_placed());
            assert_eq!(page.engine.client_box(pin).expect("pin").height, 50.);
            assert_eq!(page.engine.offset_box(child), Some(initial));
            assert!(
                !page.engine.is_placed(),
                "child must not inherit sticky push"
            );
            let pinned = page.engine.offset_box(pin).expect("pin");
            assert_eq!(pinned.rect.y, y);
            assert_eq!(page.engine.rect(pin).expect("pin").y, 0.);
            assert_eq!(page.engine.offset_box(pin), Some(pinned));
        }
    });
}
