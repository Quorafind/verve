//! What the engine does beyond where boxes land: the display list's items and their order, clips
//! and opacity groups, hit boxes, scrolling, sticky and fixed boxes, and keeping up with a
//! document that changes. The geometry itself is checked against Chromium in `chromium.rs`.

#[path = "behavior/chromium.rs"]
mod chromium;
mod common;
#[path = "behavior/replaced_intrinsic.rs"]
mod replaced_intrinsic;
#[path = "behavior/sizing.rs"]
mod sizing;

use std::sync::Arc;

use common::{Laid, lay_out, on_page};
use verve_dom::{Align, Rect, ScrollRequest};
use verve_layout::{AppRegionKind, BorderLine, Composite, Cursor, Fill, PaintItem, PaintItems};

const RESET: &str = "<style>html,body{margin:0}</style>";

/// A page with the body's margin taken away, so boxes start at the corner.
fn page(html: &str) -> Laid {
    lay_out(
        &format!("{RESET}{html}"),
        "document.documentElement.id = 'page';",
    )
}

fn boxes_of(page: &Laid, id: &str) -> Vec<PaintItem> {
    page.items_of(id)
        .into_iter()
        .filter(|item| matches!(item, PaintItem::Box(_)))
        .collect()
}

fn position_of(items: &PaintItems, wanted: impl Fn(&PaintItem) -> bool) -> usize {
    items
        .iter()
        .position(wanted)
        .expect("the item is in the list")
}

#[test]
fn display_none_and_contents_have_no_box_of_their_own() {
    on_page(|| {
        let page = page(
            r#"<div id="outer" style="display:flex">
                <div id="wrapper" style="display:contents"><div id="kept" style="width:10px;height:10px"></div></div>
                <div id="gone" style="display:none"><div id="inside" style="width:5px;height:5px"></div></div>
                <span id="inline"><div id="lifted" style="width:7px;height:7px"></div></span>
            </div>"#,
        );
        for id in ["wrapper", "gone", "inside"] {
            assert!(page.engine.rect(page.node(id)).is_none(), "{id} has a box");
        }
        assert_eq!(page.rect("kept")[2..], [10., 10.]);
        // An inline child of a flex container is blockified: a flex item, stretched to the row,
        // with the block child inside it.
        assert_eq!(page.rect("inline"), [10., 0., 7., 10.]);
        assert_eq!(page.rect("lifted"), [10., 0., 7., 7.]);
    });
}

#[test]
fn visibility_hidden_keeps_the_room_and_paints_nothing() {
    on_page(|| {
        let page = page(
            r#"<div id="hidden" style="visibility:hidden;width:20px;height:10px;background:red"></div>
               <div id="below" style="width:20px;height:10px"></div>"#,
        );
        assert_eq!(page.rect("below")[1], 10.);
        assert!(page.items_of("hidden").is_empty());
    });
}

#[test]
fn a_box_paints_its_background_border_radius_and_shadow() {
    on_page(|| {
        let page = page(
            r##"<div id="b" style="width:100px;height:50px;background:#f00;border:2px solid #00f;
                border-radius:10px;box-shadow:0 2px 4px rgba(0,0,0,.5)"></div>"##,
        );
        let items = boxes_of(&page, "b");
        let [PaintItem::Box(b)] = items.as_slice() else {
            panic!("one box item, got {items:?}");
        };
        assert_eq!(b.bounds, Rect::new(0., 0., 104., 54.));
        assert_eq!(b.radii, [10.; 4]);
        assert_eq!(b.fills_vec(), vec![Fill::Color([1., 0., 0., 1.])]);
        assert_eq!(b.border().widths, [2.; 4]);
        assert_eq!(b.border().colors, [[0., 0., 1., 1.]; 4]);
        assert_eq!(b.border().styles, [BorderLine::Solid; 4]);
        assert_eq!(b.shadows().len(), 1);
        assert_eq!(b.shadows()[0].offset, [0., 2.]);
        assert_eq!(b.shadows()[0].blur, 4.);
        assert_eq!(b.shadows()[0].color, [0., 0., 0., 0.5]);
    });
}

#[test]
fn the_canvas_takes_the_bodys_background_when_the_root_has_none() {
    on_page(|| {
        let page = lay_out(
            "<style>html,body{margin:0} body{background:#0f0}</style><div style=\"height:10px\"></div>",
            "",
        );
        let body = page.snapshot.dom.body;
        let items = page.list().items.clone();
        let Some(PaintItem::Box(b)) = items.first() else {
            panic!("the first item is the canvas, got {:?}", items.first());
        };
        assert_eq!(b.node, body);
        assert_eq!(b.bounds, Rect::new(0., 0., 800., 600.));
        assert_eq!(b.fills_vec(), vec![Fill::Color([0., 1., 0., 1.])]);
        let for_body = items
            .iter()
            .filter(|item| matches!(item, PaintItem::Box(b) if b.node == body))
            .count();
        assert_eq!(for_body, 1, "the body does not paint the background again");
    });
}

#[test]
fn overflow_hidden_clips_what_is_inside_it() {
    on_page(|| {
        let page = page(
            r##"<div id="p" style="overflow:hidden;width:100px;height:100px;border:5px solid #000">
                <div id="c" style="width:300px;height:300px;background:#123"></div></div>"##,
        );
        let items = page.list().items.clone();
        let own = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == page.node("p")),
        );
        let push = position_of(&items, |i| matches!(i, PaintItem::PushClip { .. }));
        let child = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == page.node("c")),
        );
        let pop = position_of(&items, |i| matches!(i, PaintItem::PopClip));
        assert!(own < push && push < child && child < pop, "{items:?}");
        assert_eq!(
            items[push],
            PaintItem::PushClip {
                bounds: Rect::new(5., 5., 100., 100.),
                radii: [0.; 4]
            }
        );
        let Some(PaintItem::Hitbox { bounds, .. }) = page
            .items_of("c")
            .into_iter()
            .find(|item| matches!(item, PaintItem::Hitbox { .. }))
        else {
            panic!("the child has a hitbox");
        };
        assert_eq!(bounds, Rect::new(5., 5., 100., 100.));
        assert_eq!(
            page.engine
                .hit_test(150., 150.)
                .map(|n| page.name(n))
                .as_deref(),
            Some("page")
        );
        assert_eq!(
            page.engine
                .hit_test(50., 50.)
                .map(|n| page.name(n))
                .as_deref(),
            Some("c")
        );
    });
}

#[test]
fn an_absolute_box_is_clipped_by_its_containing_block_not_by_its_parent() {
    on_page(|| {
        let hitbox_of_abs = |clipper: &str| {
            let page = page(&format!(
                r##"<div style="position:relative;width:100px;height:100px">
                    <div style="{clipper};overflow:hidden;width:50px;height:50px">
                    <div id="abs" style="position:absolute;left:0;top:0;width:80px;height:80px;background:red"></div>
                    </div></div>"##
            ));
            page.items_of("abs")
                .into_iter()
                .find_map(|item| match item {
                    PaintItem::Hitbox { bounds, .. } => Some(bounds),
                    _ => None,
                })
                .expect("a hitbox")
        };
        // The clipper is not positioned, so the box belongs to the outer block and overflows it.
        assert_eq!(hitbox_of_abs("margin:0"), Rect::new(0., 0., 80., 80.));
        assert_eq!(
            hitbox_of_abs("position:relative"),
            Rect::new(0., 0., 50., 50.)
        );
    });
}

/// A box with a mask is a group: its own items and its descendants' lie between a `PushMask` and
/// its pop, and the box under it is outside. The mask's layers are fills over the border box.
#[test]
fn a_masked_box_and_its_descendants_are_in_a_mask_group() {
    on_page(|| {
        let laid = page(
            r##"<div id="b" style="position:relative;width:20px;height:20px;background:#7852ee">
                <div id="m" style="position:absolute;inset:0;background:#fff;-webkit-mask-image:linear-gradient(#000, transparent), linear-gradient(to right, #fff, #000);mask-composite:subtract, add;mask-mode:luminance">
                <div id="mc" style="width:5px;height:5px;background:#000"></div></div></div>"##,
        );
        let items = laid.list().items.clone();
        let own = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == laid.node("b")),
        );
        let push = position_of(&items, |i| matches!(i, PaintItem::PushMask(_)));
        let masked = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == laid.node("m")),
        );
        let inner = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == laid.node("mc")),
        );
        let pop = position_of(&items, |i| *i == PaintItem::PopMask);
        assert!(
            own < push && push < masked && masked < inner && inner < pop,
            "{items:?}"
        );
        let PaintItem::PushMask(mask) = &items[push] else {
            panic!("a mask");
        };
        assert_eq!(mask.bounds, Rect::new(0., 0., 20., 20.));
        assert_eq!(mask.layers.len(), 2);
        assert_eq!(mask.layers[0].composite, Composite::Subtract);
        assert_eq!(mask.layers[1].composite, Composite::Add);
        assert!(mask.layers.iter().all(|layer| layer.luminance));
        assert!(mask.layers.iter().all(|layer| layer.fills.len() == 1));
        // The box's hitbox is not cut by the mask.
        assert!(
            items
                .iter()
                .any(|i| matches!(i, PaintItem::Hitbox { node, .. } if *node == laid.node("m")))
        );
        // No mask (`none`, `unset`): no group.
        for mask in ["mask:none", "-webkit-mask-image:unset"] {
            let plain = page(&format!(
                r##"<div id="n" style="width:9px;height:9px;background:#000;{mask}"></div>"##
            ));
            assert!(
                !plain
                    .list()
                    .items
                    .iter()
                    .any(|i| matches!(i, PaintItem::PushMask(_))),
                "{mask}"
            );
        }
        // A picture that has not arrived is a mask that shows nothing.
        let waiting = page(
            r##"<div id="w" style="width:9px;height:9px;background:#000;-webkit-mask-image:url(a.svg)"></div>"##,
        );
        let items = waiting.list().items.clone();
        let Some(PaintItem::PushMask(mask)) =
            items.iter().find(|i| matches!(i, PaintItem::PushMask(_)))
        else {
            panic!("a mask group");
        };
        assert!(mask.layers.is_empty());
    });
}

#[test]
fn opacity_groups_a_context_and_siblings_are_separate_groups() {
    on_page(|| {
        let page = page(
            r##"<div id="o" style="opacity:0.5;width:50px;height:50px;background:#f00">
                <div id="oc" style="width:10px;height:10px;background:#00f"></div></div>"##,
        );
        let items = page.list().items.clone();
        let push = position_of(
            &items,
            |i| matches!(i, PaintItem::PushOpacity { opacity, .. } if *opacity == 0.5),
        );
        let own = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == page.node("o")),
        );
        let inner = position_of(
            &items,
            |i| matches!(i, PaintItem::Box(b) if b.node == page.node("oc")),
        );
        let pop = position_of(&items, |i| *i == PaintItem::PopOpacity);
        assert!(push < own && own < inner && inner < pop, "{items:?}");

        let two = page_two_groups();
        let kinds: Vec<&str> = two
            .iter()
            .filter_map(|item| match item {
                PaintItem::PushOpacity { .. } => Some("push"),
                PaintItem::PopOpacity => Some("pop"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["push", "pop", "push", "pop"]);
    });
}

fn page_two_groups() -> Vec<PaintItem> {
    let page = page(
        r##"<div style="opacity:0.5;width:10px;height:10px;background:red"></div>
            <div style="opacity:0.5;width:10px;height:10px;background:red"></div>"##,
    );
    page.list().items.to_vec()
}

#[test]
fn hitboxes_carry_the_cursor_and_the_app_region() {
    on_page(|| {
        let page = page(
            r#"<div id="d" style="-webkit-app-region:drag;cursor:pointer;width:100px;height:30px">
                <div id="n" style="-webkit-app-region:no-drag;width:20px;height:20px"></div></div>
               <div id="ignored" style="pointer-events:none;width:50px;height:10px"></div>"#,
        );
        let hitbox = |id: &str| {
            page.items_of(id).into_iter().find_map(|item| match item {
                PaintItem::Hitbox {
                    cursor,
                    app_region,
                    bounds,
                    ..
                } => Some((cursor, app_region, bounds)),
                _ => None,
            })
        };
        let (cursor, region, bounds) = hitbox("d").expect("d has a hitbox");
        assert_eq!(cursor, Cursor::Pointer);
        assert_eq!(region, Some(AppRegionKind::Drag));
        assert_eq!(bounds, Rect::new(0., 0., 100., 30.));
        let (cursor, region, _) = hitbox("n").expect("n has a hitbox");
        assert_eq!(cursor, Cursor::Pointer, "cursor is inherited");
        assert_eq!(region, Some(AppRegionKind::NoDrag));
        assert!(hitbox("ignored").is_none());
        let under = page.engine.hit_test(10., 35.).map(|n| page.name(n));
        assert_eq!(
            under.as_deref(),
            Some("body"),
            "the box under a pointer-events:none one answers"
        );
    });
}

#[test]
fn a_scroll_container_with_overflow_gets_a_scroller_that_follows_scrolling() {
    on_page(|| {
        let mut page = page(
            r#"<div id="s" style="overflow:auto;width:100px;height:100px"><div style="width:100px;height:300px"></div></div>
               <div id="fits" style="overflow:auto;width:100px;height:100px"><div style="height:50px"></div></div>
               <div id="quiet" style="overflow:auto;scrollbar-width:none;width:100px;height:100px"><div style="height:300px"></div></div>"#,
        );
        // Where a box is scrolled is in the list's table of offsets, not in its items.
        let scroller = |page: &Laid, id: &str| {
            let offset = page.list().scrolls.get(&page.node(id)).copied();
            page.items_of(id).into_iter().find_map(|item| match item {
                PaintItem::Scroller {
                    viewport,
                    content,
                    scrollbar,
                    ..
                } => Some((viewport, content, offset.unwrap_or([0.; 2]), scrollbar)),
                _ => None,
            })
        };
        assert_eq!(
            scroller(&page, "s"),
            Some((Rect::new(0., 0., 100., 100.), [100., 300.], [0., 0.], true))
        );
        assert_eq!(scroller(&page, "fits"), None);
        assert_eq!(scroller(&page, "quiet").map(|s| s.3), Some(false));

        let before = page.list();
        let framed = |list: &verve_layout::DisplayList| {
            list.items.iter().any(
                |item| matches!(item, PaintItem::PushScroll { node } if *node == page.node("s")),
            )
        };
        assert!(framed(&before), "the content of a scroller is a frame");
        let moved = page.scroll_to("s", 0., 500.);
        assert_eq!(moved, vec![(page.node("s"), [0., 200.])]);
        assert_eq!(scroller(&page, "s").map(|s| s.2), Some([0., 200.]));
        // A scroll changes the table of offsets and nothing else in the list.
        assert_eq!(before.items, page.list().items);
        assert_ne!(before.scrolls, page.list().scrolls);
        assert!(!Arc::ptr_eq(&before, &page.list()));
        assert!(page.list().revision > before.revision);
        // Nothing moves a second time, and a scroll up is clamped at the top.
        assert!(page.scroll_to("s", 0., 500.).is_empty());
        let node = page.node("s");
        let moved = page.engine.apply_scroll(&ScrollRequest::By {
            node,
            left: 0.,
            top: -1000.,
        });
        assert_eq!(moved, vec![(node, [0., 0.])]);
        // A box that does not scroll takes no scroll.
        assert!(page.scroll_to("fits", 0., 40.).is_empty());
    });
}

#[test]
fn the_shell_can_scroll_a_frame_ahead_of_the_renderer() {
    on_page(|| {
        let page = page(
            r#"<div id="s" style="overflow:auto;width:100px;height:100px">
                <div id="a" style="height:100px"></div><div id="b" style="height:100px"></div></div>"#,
        );
        let list = page.list();
        let name = |node| page.name(node);
        assert_eq!(
            list.hit_test(50., 50., &|_| None).map(name),
            Some("a".into())
        );
        let ahead = |node| (node == page.node("s")).then_some([0., 100.]);
        assert_eq!(list.hit_test(50., 50., &ahead).map(name), Some("b".into()));
        // The resolved hitbox of `b` is where the shell has put it, cut to the container.
        let hitboxes = list.resolved_hitboxes(&ahead);
        let b = hitboxes
            .iter()
            .find(|h| h.node == page.node("b"))
            .expect("b");
        assert_eq!(b.bounds, Rect::new(0., 0., 100., 100.));
        let a = hitboxes.iter().find(|h| h.node == page.node("a"));
        assert!(a.is_none(), "a is scrolled out of the container");
    });
}

#[test]
fn an_outline_waits_for_its_own_context_not_an_inner_one() {
    on_page(|| {
        let page = page(
            r##"<div id="ol" style="outline:3px solid #f00;width:50px;height:10px"></div>
                <div id="op" style="opacity:0.5;width:20px;height:20px;background:#00f"></div>"##,
        );
        let items = page.list().items.clone();
        let pop = position_of(&items, |i| *i == PaintItem::PopOpacity);
        let outline = position_of(&items, |i| {
            matches!(i, PaintItem::Box(b)
                if b.node == page.node("ol") && b.bounds.x == -3.)
        });
        assert!(pop < outline, "the outline is outside the group: {items:?}");
    });
}

#[test]
fn scroll_into_view_scrolls_the_containers_above_the_box() {
    on_page(|| {
        let mut page = page(
            r#"<div id="sc" style="overflow:auto;scrollbar-width:none;width:100px;height:100px">
                <div style="height:50px"></div><div style="height:50px"></div><div style="height:50px"></div>
                <div style="height:50px"></div><div id="i4" style="height:50px"></div><div style="height:50px"></div>
               </div>
               <div id="tall" style="height:2000px"></div><div id="target" style="height:10px"></div>"#,
        );
        let reveal = |page: &mut Laid, id: &str, block: Align| {
            let node = page.node(id);
            page.engine.apply_scroll(&ScrollRequest::Reveal {
                node,
                block,
                inline: Align::Nearest,
                smooth: false,
            })
        };
        let moved = reveal(&mut page, "i4", Align::Nearest);
        assert_eq!(moved, vec![(page.node("sc"), [0., 150.])]);
        assert_eq!(page.rect("i4"), [0., 50., 100., 50.]);

        let html = page.node("page");
        let moved = reveal(&mut page, "target", Align::Start);
        // 100 + 2000 + 10 of content in a window of 600: the page scrolls as far as it can.
        assert_eq!(moved, vec![(html, [0., 1510.])]);
        assert_eq!(page.rect("target")[1], 590.);
    });
}

#[test]
fn a_fixed_box_stays_while_the_page_scrolls() {
    on_page(|| {
        let mut page = page(
            r#"<div id="spacer" style="height:2000px"></div>
               <div id="fx" style="position:fixed;top:10px;left:20px;width:30px;height:40px"></div>
               <div id="abs" style="position:absolute;top:100px;left:0;width:30px;height:40px"></div>"#,
        );
        page.scroll_to("page", 0., 500.);
        assert_eq!(page.rect("spacer")[1], -500.);
        assert_eq!(page.rect("fx"), [20., 10., 30., 40.]);
        // An absolute box whose containing block is the page scrolls with it.
        assert_eq!(page.rect("abs")[1], -400.);
    });
}

#[test]
fn a_sticky_box_is_held_inside_its_parent() {
    on_page(|| {
        let mut page = page(
            r#"<div id="sc" style="overflow:auto;scrollbar-width:none;width:100px;height:100px">
                <div id="par" style="height:300px"><div id="st" style="position:sticky;top:0;height:20px"></div></div>
                <div style="height:200px"></div></div>"#,
        );
        assert_eq!(page.rect("st")[1], 0.);
        page.scroll_to("sc", 0., 100.);
        assert_eq!(
            page.rect("st")[1],
            0.,
            "it sticks to the top of the scroll container"
        );
        page.scroll_to("sc", 0., 290.);
        assert_eq!(
            page.rect("st")[1],
            -10.,
            "it leaves with the bottom of its parent"
        );
    });
}

#[test]
fn the_page_follows_a_document_that_changes_and_rests_when_it_does_not() {
    on_page(|| {
        let mut page =
            page(r#"<div id="a" style="height:40px"></div><div id="b" style="height:10px"></div>"#);
        let before = page.list();
        let again = page.document.update();
        assert!(!page.engine.update(&again.snapshot, &again.changes));
        assert!(Arc::ptr_eq(&before, &page.engine.display_list()));

        page.runtime
            .eval("document.getElementById('a').style.height = '80px'")
            .expect("the script runs");
        let update = page.document.update();
        assert!(page.engine.update(&update.snapshot, &update.changes));
        page.snapshot = update.snapshot;
        assert_eq!(page.rect("a")[3], 80.);
        assert_eq!(page.rect("b")[1], 80.);
    });
}

#[test]
fn what_cannot_be_laid_out_is_counted_and_left_alone() {
    on_page(|| {
        let page = page(
            r#"<div id="m" style="width:anchor-size(width);height:10px"></div>
               <div id="r" style="transform:unknown3d(10deg);width:20px;height:10px"></div>"#,
        );
        assert_eq!(
            page.rect("m")[2],
            800.,
            "an unsupported length function falls back to auto"
        );
        assert_eq!(page.rect("r"), [0., 10., 20., 10.]);
        assert!(page.engine.unsupported() >= 2);
    });
}

#[test]
fn gradients_the_shell_can_paint_stay_linear_and_the_rest_are_rasterised() {
    on_page(|| {
        let page = page(
            r#"<div id="lin" style="width:100px;height:50px;background-image:linear-gradient(90deg, red, blue)"></div>
               <div id="rad" style="width:100px;height:50px;background-image:radial-gradient(circle, red, blue)"></div>"#,
        );
        let fills = |id: &str| match boxes_of(&page, id).as_slice() {
            [PaintItem::Box(b)] => b.fills_vec(),
            other => panic!("{id}: {other:?}"),
        };
        assert_eq!(
            fills("lin"),
            vec![Fill::Linear {
                angle: 90.,
                stops: vec![([1., 0., 0., 1.], 0.), ([0., 0., 1., 1.], 1.)]
            }]
        );
        let radial = fills("rad");
        let [Fill::Raster(key)] = radial.as_slice() else {
            panic!("a radial gradient is rasterised");
        };
        let list = page.list();
        assert_eq!(list.rasters.len(), 1);
        assert_eq!(list.rasters[0].key, *key);
        assert_eq!(list.rasters[0].size, [100., 50.]);
    });
}

#[test]
fn an_outline_is_a_box_outside_the_border_box_that_takes_no_room() {
    on_page(|| {
        let page = page(
            r##"<div id="ol" style="width:100px;height:50px;outline:3px solid #f00;outline-offset:2px"></div>
                <div id="next" style="height:10px"></div>"##,
        );
        assert_eq!(page.rect("ol"), [0., 0., 100., 50.]);
        assert_eq!(page.rect("next")[1], 50.);
        let outline = boxes_of(&page, "ol");
        let [PaintItem::Box(b)] = outline.as_slice() else {
            panic!("the outline is the only box item: {outline:?}");
        };
        assert_eq!(b.bounds, Rect::new(-5., -5., 110., 60.));
        assert_eq!(b.border().widths, [3.; 4]);
        assert_eq!(b.border().colors[0], [1., 0., 0., 1.]);
    });
}

#[test]
fn a_point_inside_the_window_that_nothing_covers_is_the_root_element() {
    on_page(|| {
        let page = page(r#"<div style="height:10px;width:10px"></div>"#);
        let hit = |x, y| page.engine.hit_test(x, y).map(|n| page.name(n));
        assert_eq!(hit(500., 500.).as_deref(), Some("page"));
        assert_eq!(hit(-1., 5.), None);
        assert_eq!(hit(5., 601.), None);
    });
}

#[test]
fn overflow_on_one_axis_clips_the_other_as_well() {
    on_page(|| {
        let page = page(
            r#"<div style="overflow-x:hidden;width:100px;height:100px"><div id="c" style="width:50px;height:300px"></div></div>"#,
        );
        let hitboxes = page.list().resolved_hitboxes(&|_| None);
        let c = hitboxes
            .iter()
            .find(|hitbox| hitbox.node == page.node("c"))
            .expect("a hitbox");
        assert_eq!(c.bounds, Rect::new(0., 0., 50., 100.));
    });
}

#[test]
fn lists_are_numbered_across_pages_so_a_new_page_never_repeats_the_number_of_an_old_one() {
    on_page(|| {
        // A navigation makes a new engine; a window that shows the old page's list tells the new
        // page's first list from it by its number.
        let first = page(r#"<div style="width:10px;height:10px"></div>"#).list();
        let second = page(r#"<div style="width:10px;height:10px"></div>"#).list();
        assert_ne!(first.revision, second.revision);
    });
}

/// Where a wheel turned down by 30 at `(x, y)` goes, by the node's id.
fn wheel_goes(page: &Laid, x: f32, y: f32) -> Option<(String, [f32; 2])> {
    page.list()
        .wheel(x, y, [0., 30.], &|_| None)
        .map(|(node, to)| (page.name(node), to))
}

#[test]
fn the_wheel_goes_to_the_inner_of_two_positioned_scrollers() {
    on_page(|| {
        // Both are positioned, so both are painted in the middle layer of their context, the
        // outer first: it is the chain of the element under the pointer that picks the inner.
        let page = page(
            r#"<div id="outer" style="position:relative;overflow:auto;width:200px;height:200px">
                <div id="inner" style="position:relative;overflow:auto;width:100px;height:100px">
                    <div style="height:400px"></div></div>
                <div style="height:600px"></div></div>"#,
        );
        assert_eq!(
            wheel_goes(&page, 50., 50.),
            Some(("inner".into(), [0., 30.]))
        );
        assert_eq!(
            wheel_goes(&page, 150., 150.),
            Some(("outer".into(), [0., 30.]))
        );
        // The inner one at its end passes the wheel on to the outer one.
        let end = |node| (node == page.node("inner")).then_some([0., 300.]);
        assert_eq!(
            page.list()
                .wheel(50., 50., [0., 30.], &end)
                .map(|(node, to)| (page.name(node), to)),
            Some(("outer".into(), [0., 30.]))
        );
    });
}

#[test]
fn an_overlay_that_does_not_scroll_passes_the_wheel_to_the_page_not_to_what_it_covers() {
    on_page(|| {
        let page = page(
            r#"<div id="list" style="position:absolute;left:0;top:0;overflow:auto;width:100px;height:100px">
                <div style="height:300px"></div></div>
            <div id="overlay" style="position:absolute;z-index:1;left:0;top:0;width:50px;height:100px"></div>
            <div style="height:5000px"></div>"#,
        );
        // Over the overlay the page scrolls; where the list shows, the list.
        assert_eq!(
            wheel_goes(&page, 25., 50.),
            Some(("page".into(), [0., 30.]))
        );
        assert_eq!(
            wheel_goes(&page, 75., 50.),
            Some(("list".into(), [0., 30.]))
        );
    });
}

#[test]
fn of_two_scrollers_on_top_of_each_other_the_one_on_top_takes_the_wheel() {
    on_page(|| {
        let page = page(
            r#"<div id="under" style="position:absolute;left:0;top:0;overflow:auto;width:100px;height:100px">
                <div style="height:300px"></div></div>
            <div id="over" style="position:absolute;left:50px;top:0;overflow:auto;width:100px;height:100px">
                <div style="height:300px"></div></div>"#,
        );
        assert_eq!(
            wheel_goes(&page, 25., 50.),
            Some(("under".into(), [0., 30.]))
        );
        assert_eq!(
            wheel_goes(&page, 75., 50.),
            Some(("over".into(), [0., 30.]))
        );
        assert_eq!(
            wheel_goes(&page, 125., 50.),
            Some(("over".into(), [0., 30.]))
        );
    });
}

/// Cached `BoxProps` and `TextStyle` must stay valid across repeated full rebuilds, invalidate
/// when viewport or root font size changes, and never alias logical `float: inline-start` across
/// LTR and RTL containers sharing the same `Arc<Style>`.
#[test]
fn cached_props_invalidate_on_viewport_root_font_and_respect_container_direction() {
    on_page(|| {
        let mut page = page(
            r#"<style>
                .vw { width: 50vw; height: 2rem; }
                .chip { float: inline-start; width: 40px; height: 20px; }
                .row { width: 200px; overflow: hidden; }
                .rtl { direction: rtl; }
                .pill { background: #112233; border: 2px solid #445566; border-radius: 4px; }
            </style>
            <div id="a" class="vw"></div>
            <div class="row"><div id="ltr" class="chip"></div></div>
            <div class="row rtl"><div id="rtl" class="chip"></div></div>
            <div style="display:none"><div class="vw">hidden</div></div>
            <p><span id="s" class="pill">hi</span><span id="plain">ok</span></p>"#,
        );
        assert_eq!(page.rect("a")[2..], [400., 32.]);
        assert_eq!(page.rect("ltr")[0], 0.);
        assert_eq!(page.rect("rtl")[0], 160.);

        // Changing viewport invalidates cached `vw` box props.
        page.document.set_viewport(&mut page.runtime, 600., 600.);
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        page.snapshot = update.snapshot;
        assert_eq!(page.rect("a")[2..], [300., 32.]);

        // Changing root `font-size` invalidates cached `rem` box props.
        page.runtime
            .eval("document.documentElement.style.fontSize = '20px';")
            .expect("set root font-size");
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        page.snapshot = update.snapshot;
        assert_eq!(page.rect("a")[2..], [300., 40.]);

        // Inline span paint reads background, border and radii without full BoxProps.
        let list = page.list();
        let pill_boxes = list
            .items
            .iter()
            .filter(|item| matches!(item, PaintItem::Box(b) if b.border().widths == [2.; 4]))
            .count();
        assert_eq!(pill_boxes, 1);
    });
}

#[test]
fn clip_path_inset_clips_a_box_and_its_shadows() {
    on_page(|| {
        let page = page(
            r#"<div id="arc" style="position:absolute;left:20px;top:20px;width:12px;height:12px;border-radius:100%;box-shadow:0 0 0 24px white;clip-path:inset(50% -6px 0 50%)"></div>"#,
        );
        let list = page.list();
        let node = page.node("arc");
        let placed = list.placed(&|_| None);
        let box_clip = placed
            .iter()
            .find_map(|item| match item.item {
                PaintItem::Box(b) if b.node == node => item.clip,
                _ => None,
            })
            .expect("clipped box");
        // Left: 20 + 50% (6) = 26; top: 20 + 50% (6) = 26; width: 12 - 6 - (-6) = 12; height: 6.
        assert_eq!(box_clip, Rect::new(26., 26., 12., 6.));
    });
}

#[test]
fn canvas_inside_blank_iframe_lays_out_and_paints_in_iframe_bounds() {
    on_page(|| {
        let mut page = lay_out(
            r#"<div style="margin:0;position:relative;width:400px;height:300px">
                 <iframe id="host" style="margin:0;padding:0;border:0;width:100%;height:100%;overflow:hidden"></iframe>
               </div>"#,
            r#"
            document.body.style.margin = '0';
            const iframe = document.getElementById('host');
            const body = iframe.contentDocument.body;
            body.style.margin = '0';
            body.style.padding = '0';
            body.style.width = '100%';
            body.style.height = '100%';
            body.innerHTML = '<canvas>';
            const c = body.firstChild;
            c.width = 400;
            c.height = 300;
            c.style.width = '400px';
            c.style.height = '300px';
            const ctx = c.getContext('2d');
            ctx.fillStyle = '#ff0000';
            ctx.fillRect(0, 0, 400, 300);
            globalThis.__ctx = ctx;
            "#,
        );
        let first = page.list().items.iter().find_map(|item| match item {
            PaintItem::Image { image, bounds, .. } => Some((*image, *bounds)),
            _ => None,
        });
        assert!(
            matches!(first, Some((_, b)) if b == Rect::new(0., 0., 400., 300.)),
            "expected canvas image inside iframe bounds, got {first:?}"
        );
        // Redrawing inside the iframe must advance the canvas surface generation incrementally.
        page.runtime
            .eval("__ctx.fillStyle = '#00ff00'; __ctx.fillRect(0, 0, 400, 300);")
            .unwrap();
        let update = page.document.update();
        assert!(page.engine.update(&update.snapshot, &update.changes));
        let second = page.list().items.iter().find_map(|item| match item {
            PaintItem::Image { image, bounds, .. } => Some((*image, *bounds)),
            _ => None,
        });
        assert!(
            matches!((first, second), (Some((a, _)), Some((b, rect))) if a != b && rect == Rect::new(0., 0., 400., 300.)),
            "expected canvas generation to advance on redraw: first={first:?}, second={second:?}"
        );
    });
}

#[test]
fn inline_svg_child_css_transform_updates_vector_and_rasterizes() {
    on_page(|| {
        // 20x20 SVG with a red 4x4 rect at (10, 0). Rotating 90deg around (10, 10) moves it to
        // x in [16..20], y in [10..14].
        let mut page = page(
            r##"<svg id="s" width="20" height="20" viewBox="0 0 20 20">
                 <rect id="r" x="10" y="0" width="4" height="4" fill="#ff0000"
                       style="transform: rotate(90deg); transform-origin: 10px 10px" />
               </svg>"##,
        );
        let list = page.engine.display_list();
        assert_eq!(list.vectors.len(), 1);
        let xml = std::str::from_utf8(&list.vectors[0].source).expect("utf8 svg");
        assert!(
            xml.contains("transform=\"matrix("),
            "expected serialized CSS matrix transform in SVG: {xml}"
        );
        let bgra = verve_layout::rasterize_svg(&list.vectors[0].source, 20, 20).expect("rasterize");
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 20 + x) * 4;
            [bgra[at], bgra[at + 1], bgra[at + 2], bgra[at + 3]]
        };
        // Original (11, 1) is now transparent; rotated (18, 12) is opaque red in BGRA.
        assert_eq!(pixel(11, 1)[3], 0, "unrotated spot should be empty");
        assert_eq!(
            pixel(18, 12),
            [0, 0, 255, 255],
            "rotated spot should be red"
        );

        // Dynamically changing child CSS `transform` incrementally invalidates and redraws the SVG.
        let key_before = list.vectors[0].key;
        page.runtime
            .eval("document.getElementById('r').style.transform = 'none'")
            .expect("script runs");
        let update = page.document.update();
        assert!(page.engine.update(&update.snapshot, &update.changes));
        let list2 = page.engine.display_list();
        assert_ne!(list2.vectors[0].key, key_before);
        let bgra2 =
            verve_layout::rasterize_svg(&list2.vectors[0].source, 20, 20).expect("rasterize 2");
        let at = (20 + 11) * 4;
        assert_eq!(
            &bgra2[at..at + 4],
            &[0, 0, 255, 255],
            "reset to transform:none restores original position"
        );
    });
}

#[test]
fn dynamic_sticky_scroll_skips_display_list_rebuild() {
    on_page(|| {
        let mut page = page(
            r#"<style>body{margin:0}</style>
               <div style="height:100px">top</div>
               <div id="bar" style="position:sticky;top:0;height:40px;background:#123456">bar</div>
               <div style="height:2000px">content</div>"#,
        );
        let list_before = page.engine.display_list();
        assert!(
            list_before.sticky_scrolls.is_empty(),
            "root-scrolled sticky bar should be dynamic, not force rebuilds"
        );
        assert!(
            list_before
                .items
                .iter()
                .any(|item| matches!(item, verve_layout::PaintItem::PushSticky(_))),
            "expected PushSticky item in display list"
        );
        let html = page.snapshot.dom.html;
        let moved = page.engine.apply_scroll(&ScrollRequest::To {
            node: html,
            left: None,
            top: Some(250.),
        });
        assert!(!moved.is_empty());
        assert!(
            !page.engine.is_placed(),
            "scrolling past a dynamic sticky header must not re-place the whole tree"
        );
        let list_after = page.engine.display_list();
        assert!(
            std::ptr::eq(list_after.chunks().as_ptr(), list_before.chunks().as_ptr()),
            "scrolling past a dynamic sticky header must share display list chunks without rebuilding"
        );
        assert_eq!(list_after.scrolls.get(&html), Some(&[0., 250.]));
        let bar = page.engine.rect(page.node("bar")).expect("bar rect");
        assert!(
            bar.y.abs() < 0.5,
            "sticky bar should stay pinned at y=0, got {bar:?}"
        );
    });
}

#[test]
fn opacity_change_updates_in_place_without_full_rebuild() {
    on_page(|| {
        let mut page = page(
            r#"<div id="a" style="width:80px;height:40px;background:red;opacity:0.2"></div>
               <div id="b" style="width:80px;height:40px;background:blue"></div>"#,
        );
        let list1 = page.engine.display_list();
        let node_a = page.node("a");
        let op1 = list1.items.iter().find_map(|item| match item {
            verve_layout::PaintItem::PushOpacity { node, opacity } if *node == node_a => {
                Some(*opacity)
            }
            _ => None,
        });
        assert_eq!(op1, Some(0.2));

        page.runtime
            .eval("document.getElementById('a').style.opacity = '0.75'")
            .expect("script runs");
        let update = page.document.update();
        assert!(page.engine.update(&update.snapshot, &update.changes));
        let list2 = page.engine.display_list();
        assert_ne!(list2.revision, list1.revision);
        let op2 = list2.items.iter().find_map(|item| match item {
            verve_layout::PaintItem::PushOpacity { node, opacity } if *node == node_a => {
                Some(*opacity)
            }
            _ => None,
        });
        assert_eq!(op2, Some(0.75));
    });
}

#[test]
fn fixed_header_descendants_stay_in_viewport_when_page_scrolls() {
    on_page(|| {
        let mut page = page(
            r#"<style>
                body { margin: 0; }
                #hdr { position: fixed; top: 0; left: 0; width: 400px; height: 64px; background: white; display: flex; align-items: center; }
                #btn { width: 80px; height: 32px; background: #00aeec; color: white; }
                #spacer { height: 2400px; }
               </style>
               <div id="hdr"><div id="btn">Login</div></div>
               <div id="spacer"></div>"#,
        );
        let html = page.snapshot.dom.html;
        page.engine.apply_scroll(&ScrollRequest::To {
            node: html,
            left: None,
            top: Some(500.),
        });
        let list = page.engine.display_list();
        let placed = list.placed(&|_| None);
        let btn = page.node("btn");
        let btn_box = placed.iter().find_map(|p| match p.item {
            verve_layout::PaintItem::Box(b) if b.node == btn => Some(p.in_window(b.bounds)),
            _ => None,
        });
        let btn_box = btn_box.expect("fixed descendant box must be placed");
        assert!(
            btn_box.y >= 0. && btn_box.y < 64.,
            "fixed header child must stay pinned inside viewport after scrollY=500, got {btn_box:?}"
        );
        let glyph_y = placed.iter().find_map(|p| match p.item {
            verve_layout::PaintItem::Glyphs { origin, .. } => Some(origin[1] - p.shift[1]),
            _ => None,
        });
        let glyph_y = glyph_y.expect("fixed header child text must be placed");
        assert!(
            (0. ..64.).contains(&glyph_y),
            "fixed header text must stay inside viewport after scrollY=500, got y={glyph_y}"
        );
        let hit = list
            .resolved_hitboxes(&|_| None)
            .into_iter()
            .rev()
            .find(|h| h.bounds.contains(btn_box.x + 10., btn_box.y + 10.))
            .map(|h| h.node);
        assert_eq!(
            hit,
            Some(btn),
            "clicking fixed header button must hit it after scrolling"
        );
    });
}

#[test]
fn absolute_inset_inline_end_with_auto_margins_pins_to_right_edge() {
    on_page(|| {
        // Obsidian search clear button shape (compat.md gap 19):
        // `inset-inline-end: 2px` with `top: 0; bottom: 0; margin: auto; display: flex`
        // inside a `position: relative` container must align 2px from the right edge.
        let page = page(
            r#"<style>
                body { margin: 0; }
                #field { position: relative; width: 200px; height: 32px; }
                #clear {
                    position: absolute;
                    top: 0;
                    bottom: 0;
                    inset-inline-end: 2px;
                    width: 28px;
                    height: 20px;
                    margin: auto;
                    display: flex;
                }
                #flex-field { position: relative; display: flex; width: 200px; height: 32px; }
                #flex-clear {
                    position: absolute;
                    top: 0;
                    bottom: 0;
                    inset-inline-end: 2px;
                    width: 28px;
                    height: 20px;
                    margin: auto;
                    display: flex;
                }
               </style>
               <div id="field"><div id="clear">x</div></div>
               <div id="flex-field"><div id="flex-clear">x</div></div>"#,
        );
        let clear = page.engine.rect(page.node("clear")).expect("clear rect");
        assert!(
            (clear.x - 170.).abs() < 0.5 && (clear.width - 28.).abs() < 0.5,
            "expected clear at x=170 (200 - 28 - 2), got {clear:?}"
        );
        assert!(
            (clear.y - 6.).abs() < 0.5,
            "expected clear vertically centered at y=6, got {clear:?}"
        );

        let flex_clear = page
            .engine
            .rect(page.node("flex-clear"))
            .expect("flex-clear rect");
        assert!(
            (flex_clear.x - 170.).abs() < 0.5 && (flex_clear.width - 28.).abs() < 0.5,
            "expected flex-clear at x=170 (200 - 28 - 2), got {flex_clear:?}"
        );
    });
}

#[test]
fn iframe_contains_fixed_and_absolute_descendants() {
    on_page(|| {
        let laid = lay_out(
            r#"<style>body { margin: 0; }</style>
               <div style="margin: 80px 0 0 100px">
                 <iframe id="host" style="display:block;border:0;width:240px;height:160px"></iframe>
               </div>"#,
            r#"
            const doc = document.getElementById('host').contentDocument;
            doc.body.style.margin = '0';
            doc.body.innerHTML =
              '<div id="fix" style="position:fixed;left:10px;top:20px;width:30px;height:25px"></div>' +
              '<div id="abs" style="position:absolute;right:10px;bottom:20px;width:40px;height:30px"></div>';
            "#,
        );
        let iframe = laid.node("host");
        let subdoc = laid
            .document
            .update()
            .snapshot
            .dom
            .iframe_document(iframe)
            .expect("iframe subdocument");
        let snap = laid.document.update().snapshot;
        let fix = snap.dom.query(subdoc, "#fix").expect("#fix in iframe");
        let abs = snap.dom.query(subdoc, "#abs").expect("#abs in iframe");
        let fix_rect = laid.engine.rect(fix).expect("fix rect");
        let abs_rect = laid.engine.rect(abs).expect("abs rect");
        assert!(
            (fix_rect.x - 110.).abs() < 0.5 && (fix_rect.y - 100.).abs() < 0.5,
            "expected fixed box at (110, 100) inside iframe (100, 80), got {fix_rect:?}"
        );
        assert!(
            (abs_rect.x - 290.).abs() < 0.5 && (abs_rect.y - 190.).abs() < 0.5,
            "expected abs box at (290, 190) inside iframe (100, 80, 240, 160), got {abs_rect:?}"
        );
    });
}

#[test]
fn three_d_transforms_project_visual_bounds_and_hit_testing() {
    on_page(|| {
        let laid = page(
            r#"<div id="ry" style="width:100px;height:40px;transform-origin:0 0;transform:rotateY(60deg)"></div>
               <div id="pz" style="width:100px;height:40px;transform-origin:0 0;transform:perspective(500px) translateZ(100px)"></div>
               <div id="m3" style="width:40px;height:20px;transform-origin:0 0;transform:matrix3d(1,0,0,0, 0,1,0,0, 0,0,1,0, 15,25,0,1)"></div>"#,
        );
        // `rotateY(60deg)` foreshortens width to 100 * cos(60deg) = 50px; hits inside [0..50] land on `#ry`, outside [60..90] miss.
        let ry = laid.rect("ry");
        assert!(
            (ry[2] - 50.).abs() < 0.5 && (ry[3] - 40.).abs() < 0.5,
            "ry={ry:?}"
        );
        assert_eq!(laid.engine.hit_test(25., 20.), Some(laid.node("ry")));
        assert_ne!(laid.engine.hit_test(75., 20.), Some(laid.node("ry")));

        // `perspective(500px) translateZ(100px)` scales width & height by 500 / (500 - 100) = 1.25.
        let pz = laid.rect("pz");
        assert!(
            (pz[2] - 125.).abs() < 0.5 && (pz[3] - 50.).abs() < 0.5,
            "pz={pz:?}"
        );

        // `matrix3d` translation offsets x by +15, y by +25.
        let m3 = laid.rect("m3");
        assert!(
            (m3[0] - 15.).abs() < 0.5 && (m3[1] - 105.).abs() < 0.5,
            "m3={m3:?}"
        );
    });
}

#[test]
fn abspos_negative_imcb_clamps_to_zero_and_relaxes_end_inset() {
    on_page(|| {
        let laid = page(
            r#"<div id="ltr" style="position:relative;width:100px;height:100px">
                 <div id="end-x" style="position:absolute;left:80px;right:80px;width:20px;height:10px;justify-self:end"></div>
                 <div id="ctr-x" style="position:absolute;left:80px;right:80px;width:20px;height:10px;justify-self:center"></div>
                 <div id="end-y" style="position:absolute;top:80px;bottom:80px;width:10px;height:20px;align-self:end"></div>
               </div>
               <div id="rtl" style="position:relative;direction:rtl;width:100px;height:100px">
                 <div id="rtl-ctr" style="position:absolute;left:100px;right:40px;width:20px;height:10px;justify-self:center"></div>
               </div>"#,
        );
        // LTR: `left:80px; right:80px` in 100px CB -> IMCB clamped at [80, 80] (`right` relaxed to 20px).
        let end_x = laid.rect("end-x");
        assert!((end_x[0] - 60.).abs() < 0.5, "end-x={end_x:?}");
        let ctr_x = laid.rect("ctr-x");
        assert!((ctr_x[0] - 70.).abs() < 0.5, "ctr-x={ctr_x:?}");
        // Vertical: `top:80px; bottom:80px` in 100px CB -> IMCB clamped at [80, 80] (`bottom` relaxed to 20px).
        let end_y = laid.rect("end-y");
        assert!((end_y[1] - 60.).abs() < 0.5, "end-y={end_y:?}");
        // RTL: `right:40px` wins -> IMCB clamped at [60, 60] (`left` relaxed to 60px); `center` puts 20px box at x=50.
        let rtl_ctr = laid.rect("rtl-ctr");
        assert!((rtl_ctr[0] - 50.).abs() < 0.5, "rtl-ctr={rtl_ctr:?}");
    });
}

#[test]
fn abspos_vertical_writing_mode_and_inline_static_position() {
    on_page(|| {
        let laid = page(
            r#"<div id="cb" style="position:relative;writing-mode:vertical-rl;width:200px;height:120px">
                 <div style="width:180px;height:120px">
                   <div id="ghost-abs" style="position:absolute;width:40px;height:30px"></div>
                 </div>
               </div>
               <div id="vlr" style="position:relative;writing-mode:vertical-lr;width:120px;height:60px">
                 <div id="v-auto" style="position:absolute;top:0;bottom:0;margin-top:auto;margin-bottom:auto;width:20px;height:100px"></div>
               </div>"#,
        );
        // In `vertical-rl`, a reparented abspos box following its block static ghost aligns its
        // right edge to the block-start edge (inside `cb`'s [0..200] bounds, not overflowing right!).
        let cb = laid.rect("cb");
        let ghost_abs = laid.rect("ghost-abs");
        assert!(
            ghost_abs[0] >= cb[0] - 0.5 && ghost_abs[0] + ghost_abs[2] <= cb[0] + cb[2] + 0.5,
            "vertical-rl ghost abspos must stay inside CB: cb={cb:?}, abs={ghost_abs:?}"
        );
        // In `vertical-lr`, vertical is the inline axis: overflowing `margin-top:auto; margin-bottom:auto`
        // clamps start margin (`margin-top`) to 0 instead of splitting negative space equally.
        let vlr = laid.rect("vlr");
        let v_auto = laid.rect("v-auto");
        assert!(
            (v_auto[1] - vlr[1]).abs() < 0.5,
            "vertical-lr overflowing auto margins must clamp top margin to 0: vlr={vlr:?}, v_auto={v_auto:?}"
        );
    });
}

#[test]
fn rtl_and_vertical_writing_mode_scrolling_and_negative_overflow() {
    on_page(|| {
        // 1. `negative-overflow-004-no-padding` cases:
        //    (a) `vertical-rl` + `rtl` + `white-space: nowrap` inline overflow along vertical axis
        //    (b) `vertical-rl` + `rtl` + `display: flex; flex-direction: column; flex-wrap: nowrap`
        //    (c) `vertical-lr` + `rtl` block & inline clamping
        //    (d) `horizontal-tb` + `rtl` negative `scrollLeft` & `scrollIntoView`
        let mut laid = page(
            r#"<style>body { margin: 0; }</style>
               <div id="vrl-inline" style="writing-mode:vertical-rl;direction:rtl;white-space:nowrap;overflow:auto;scrollbar-width:none;width:100px;height:100px">
                 <div style="display:inline-block;width:40px;height:220px"></div>
               </div>
               <div id="vrl-flex" style="display:flex;flex-direction:column;flex-wrap:nowrap;writing-mode:vertical-rl;direction:rtl;overflow:auto;scrollbar-width:none;width:100px;height:100px">
                 <div id="vrl-flex-item" style="flex:none;width:180px;height:200px"></div>
               </div>
               <div id="vlr-rtl" style="writing-mode:vertical-lr;direction:rtl;overflow:auto;scrollbar-width:none;width:100px;height:100px">
                 <div style="width:160px;height:190px"></div>
               </div>
               <div id="rtl-sc" style="direction:rtl;overflow:auto;scrollbar-width:none;width:100px;height:40px">
                 <div style="width:260px;height:40px;display:flex;flex-direction:row">
                   <div id="rtl-first" style="flex:none;width:40px;height:40px"></div>
                   <div style="flex:none;width:180px;height:40px"></div>
                   <div id="rtl-last" style="flex:none;width:40px;height:40px"></div>
                 </div>
               </div>"#,
        );
        // (a) vertical-rl + rtl + nowrap inline: inline overflow is vertical (height=220), block fits (width=100).
        let ext_inline = laid
            .engine
            .scroll_extent(laid.node("vrl-inline"))
            .expect("extent");
        assert!(
            (ext_inline[0] - 100.).abs() < 0.5 && (ext_inline[1] - 220.).abs() < 0.5,
            "vertical-rl rtl nowrap inline extent mismatch: {ext_inline:?}"
        );
        laid.scroll_to("vrl-inline", -50., -500.);
        assert_eq!(
            laid.engine.scroll_offset(laid.node("vrl-inline")),
            [0., -120.],
            "vertical-rl rtl nowrap scrollLeft must clamp to 0 and scrollTop to -120"
        );
        // Positive scrollTop must clamp back to 0.
        laid.scroll_to("vrl-inline", 50., 50.);
        assert_eq!(laid.engine.scroll_offset(laid.node("vrl-inline")), [0., 0.]);

        // (b) vertical-rl + rtl + column flex + nowrap: both X and Y scroll negative!
        let sc = laid.rect("vrl-flex");
        let item = laid.rect("vrl-flex-item");
        assert!(
            item[0] < sc[0] && item[1] < sc[1],
            "vertical-rl rtl column nowrap flex item must overflow towards left and top: sc={sc:?}, item={item:?}"
        );
        let ext_flex = laid
            .engine
            .scroll_extent(laid.node("vrl-flex"))
            .expect("extent");
        assert!(
            (ext_flex[0] - 180.).abs() < 0.5 && (ext_flex[1] - 200.).abs() < 0.5,
            "vertical-rl rtl column nowrap flex extent mismatch: {ext_flex:?}"
        );
        laid.scroll_to("vrl-flex", -500., -500.);
        assert_eq!(
            laid.engine.scroll_offset(laid.node("vrl-flex")),
            [-80., -100.]
        );
        laid.scroll_to("vrl-flex", 50., 50.);
        assert_eq!(laid.engine.scroll_offset(laid.node("vrl-flex")), [0., 0.]);

        // (c) vertical-lr + rtl: X scrolls positive (+60), Y scrolls negative (-90).
        laid.scroll_to("vlr-rtl", 500., -500.);
        assert_eq!(laid.engine.scroll_offset(laid.node("vlr-rtl")), [60., -90.]);
        laid.scroll_to("vlr-rtl", -50., 50.);
        assert_eq!(laid.engine.scroll_offset(laid.node("vlr-rtl")), [0., 0.]);

        // (d) RTL scrollIntoView with `inline: Start` aligns box's right edge to scrollport's right edge.
        laid.engine.apply_scroll(&ScrollRequest::Reveal {
            node: laid.node("rtl-last"),
            block: Align::Nearest,
            inline: Align::Start,
            smooth: false,
        });
        assert_eq!(laid.engine.scroll_offset(laid.node("rtl-sc")), [-160., 0.]);
    });
}

#[test]
fn grid_auto_repeat_rtl_vertical_percent_subgrid_and_orthogonal_baseline() {
    on_page(|| {
        let laid = page(
            r#"<style>body { margin: 0; }</style>
               <div id="af-rtl" style="display:grid;direction:rtl;width:230px;grid-template-columns:repeat(auto-fit, 50px);column-gap:10px">
                 <div id="af1" style="height:20px"></div>
                 <div id="af2" style="height:20px"></div>
               </div>
               <div id="pct-rep" style="display:grid;width:300px;grid-template-columns:repeat(auto-fill, 33.333333%)">
                 <div id="pr1" style="height:10px"></div>
                 <div id="pr2" style="height:10px"></div>
                 <div id="pr3" style="height:10px"></div>
               </div>
               <div id="vgrid" style="display:grid;writing-mode:vertical-rl;width:100px;height:200px;grid-template-columns:200px;grid-template-rows:100px">
                 <div id="vm" style="margin:10%"></div>
               </div>
               <div id="parent-g" style="display:grid;width:320px;grid-template-columns:[p1] 100px [p2] 1fr [p3] 100px [p4];column-gap:10px">
                 <div id="sub" style="display:grid;grid-column:1 / 4;grid-template-columns:subgrid [s1] [s2] [s3] [s4];padding-left:20px;padding-right:10px">
                   <div id="sub-c2" style="grid-column:s2 / s3;height:20px"></div>
                 </div>
                 <div id="sub-nogap" style="display:grid;grid-column:1 / 3;grid-template-columns:subgrid;column-gap:0px">
                   <div id="ng1" style="height:20px"></div>
                   <div id="ng2" style="height:20px"></div>
                 </div>
               </div>
               <div id="orth-bl" style="display:grid;width:200px;grid-template-columns:100px;justify-items:baseline">
                 <div id="ob1" style="writing-mode:vertical-rl;width:40px;height:20px"></div>
                 <div id="ob2" style="writing-mode:vertical-rl;width:20px;height:20px"></div>
               </div>"#,
        );
        // 1. RTL auto-fit: 4 tracks fit (4*50+3*10=230), 2 empty tracks collapse; the 2 occupied
        //    tracks sit flush at the right edge separated by exactly one 10px gap (no stray gap!).
        let af_rtl = laid.rect("af-rtl");
        let af1 = laid.rect("af1");
        let af2 = laid.rect("af2");
        assert!(
            ((af_rtl[0] + af_rtl[2]) - (af1[0] + af1[2])).abs() < 0.5,
            "RTL auto-fit first item must sit at right edge: grid={af_rtl:?}, af1={af1:?}"
        );
        assert!(
            (af1[0] - (af2[0] + af2[2]) - 10.).abs() < 0.5,
            "RTL auto-fit occupied items must be separated by exact 10px gap: af1={af1:?}, af2={af2:?}"
        );

        // 2. Float-precision `repeat(auto-fill, 33.333333%)` fits all 3 columns on one row.
        let pr1 = laid.rect("pr1");
        let pr3 = laid.rect("pr3");
        assert!(
            (pr1[1] - pr3[1]).abs() < 0.5 && (pr3[0] - 200.).abs() < 1.0,
            "33.333333% auto-fill must place 3 columns on row 1: pr1={pr1:?}, pr3={pr3:?}"
        );

        // 3. Vertical writing-mode grid item with `margin: 10%`: percentages resolve against inline
        //    size (height = 200px -> 20px on all 4 sides), leaving stretched size 60x160.
        let vm = laid.rect("vm");
        assert!(
            (vm[2] - 60.).abs() < 0.5 && (vm[3] - 160.).abs() < 0.5,
            "vertical-rl grid item 10% margin must resolve against 200px height: vm={vm:?}"
        );

        // 4. Subgrid named lines + margin/padding alignment: parent tracks are [100, 100, 100] with
        //    10px gap, so parent track 2 starts at x=110 and is 100px wide. Even with subgrid
        //    padding-left:20px, subgrid item placed via `s2 / s3` starts at x=110 and is 100px wide!
        let parent_g = laid.rect("parent-g");
        let sub_c2 = laid.rect("sub-c2");
        assert!(
            ((sub_c2[0] - parent_g[0]) - 110.).abs() < 0.5 && (sub_c2[2] - 100.).abs() < 0.5,
            "subgrid item in s2/s3 must align with parent track 2: parent={parent_g:?}, c2={sub_c2:?}"
        );
        // Explicit `column-gap: 0px` on subgrid must NOT be overwritten by parent's 10px gap.
        let ng1 = laid.rect("ng1");
        let ng2 = laid.rect("ng2");
        assert!(
            (ng2[0] - (ng1[0] + ng1[2])).abs() < 0.5,
            "explicit column-gap:0px on subgrid must be preserved: ng1={ng1:?}, ng2={ng2:?}"
        );

        // 5. Orthogonal `justify-items: baseline` with vertical-rl boxes synthesizes central
        //    baselines (width/2 = 20px and 10px), so ob2 centers horizontally inside ob1's span!
        let ob1 = laid.rect("ob1");
        let ob2 = laid.rect("ob2");
        let c1 = ob1[0] + ob1[2] * 0.5;
        let c2 = ob2[0] + ob2[2] * 0.5;
        assert!(
            (c1 - c2).abs() < 0.5,
            "vertical-rl items in justify-items:baseline must share central baseline: ob1={ob1:?}, ob2={ob2:?}"
        );
    });
}
