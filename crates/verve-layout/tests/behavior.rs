//! What the engine does beyond where boxes land: the display list's items and their order, clips
//! and opacity groups, hit boxes, scrolling, sticky and fixed boxes, and keeping up with a
//! document that changes. The geometry itself is checked against Chromium in `chromium.rs`.

mod common;

use std::sync::Arc;

use common::{Laid, lay_out, on_page};
use verve_dom::{Align, Rect, ScrollRequest};
use verve_layout::{AppRegionKind, BorderLine, Composite, Cursor, Fill, PaintItem};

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
        .filter(|item| matches!(item, PaintItem::Box { .. }))
        .collect()
}

fn position_of(items: &[PaintItem], wanted: impl Fn(&PaintItem) -> bool) -> usize {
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
        let [
            PaintItem::Box {
                bounds,
                radii,
                background,
                border,
                shadows,
                ..
            },
        ] = items.as_slice()
        else {
            panic!("one box item, got {items:?}");
        };
        assert_eq!(*bounds, Rect::new(0., 0., 104., 54.));
        assert_eq!(*radii, [10.; 4]);
        assert_eq!(*background, vec![Fill::Color([1., 0., 0., 1.])]);
        assert_eq!(border.widths, [2.; 4]);
        assert_eq!(border.colors, [[0., 0., 1., 1.]; 4]);
        assert_eq!(border.styles, [BorderLine::Solid; 4]);
        assert_eq!(shadows.len(), 1);
        assert_eq!(shadows[0].offset, [0., 2.]);
        assert_eq!(shadows[0].blur, 4.);
        assert_eq!(shadows[0].color, [0., 0., 0., 0.5]);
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
        let Some(PaintItem::Box {
            node,
            bounds,
            background,
            ..
        }) = items.first()
        else {
            panic!("the first item is the canvas, got {:?}", items.first());
        };
        assert_eq!(*node, body);
        assert_eq!(*bounds, Rect::new(0., 0., 800., 600.));
        assert_eq!(*background, vec![Fill::Color([0., 1., 0., 1.])]);
        let for_body = items
            .iter()
            .filter(|item| matches!(item, PaintItem::Box { node, .. } if *node == body))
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
            |i| matches!(i, PaintItem::Box { node, .. } if *node == page.node("p")),
        );
        let push = position_of(&items, |i| matches!(i, PaintItem::PushClip { .. }));
        let child = position_of(
            &items,
            |i| matches!(i, PaintItem::Box { node, .. } if *node == page.node("c")),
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
            |i| matches!(i, PaintItem::Box { node, .. } if *node == laid.node("b")),
        );
        let push = position_of(&items, |i| matches!(i, PaintItem::PushMask(_)));
        let masked = position_of(
            &items,
            |i| matches!(i, PaintItem::Box { node, .. } if *node == laid.node("m")),
        );
        let inner = position_of(
            &items,
            |i| matches!(i, PaintItem::Box { node, .. } if *node == laid.node("mc")),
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
        let push = position_of(&items, |i| *i == PaintItem::PushOpacity(0.5));
        let own = position_of(
            &items,
            |i| matches!(i, PaintItem::Box { node, .. } if *node == page.node("o")),
        );
        let inner = position_of(
            &items,
            |i| matches!(i, PaintItem::Box { node, .. } if *node == page.node("oc")),
        );
        let pop = position_of(&items, |i| *i == PaintItem::PopOpacity);
        assert!(push < own && own < inner && inner < pop, "{items:?}");

        let two = page_two_groups();
        let kinds: Vec<&str> = two
            .iter()
            .filter_map(|item| match item {
                PaintItem::PushOpacity(_) => Some("push"),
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
            matches!(i, PaintItem::Box { node, bounds, .. }
                if *node == page.node("ol") && bounds.x == -3.)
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
            r#"<div id="m" style="width:10cqw;height:10px"></div>
               <div id="r" style="transform:rotateX(10deg);width:20px;height:10px"></div>"#,
        );
        assert_eq!(
            page.rect("m")[2],
            800.,
            "an unsupported container unit falls back to auto"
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
            [PaintItem::Box { background, .. }] => background.clone(),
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
        let [PaintItem::Box { bounds, border, .. }] = outline.as_slice() else {
            panic!("the outline is the only box item: {outline:?}");
        };
        assert_eq!(*bounds, Rect::new(-5., -5., 110., 60.));
        assert_eq!(border.widths, [3.; 4]);
        assert_eq!(border.colors[0], [1., 0., 0., 1.]);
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
            .filter(
                |item| matches!(item, PaintItem::Box { border, .. } if border.widths == [2.; 4]),
            )
            .count();
        assert_eq!(pill_boxes, 1);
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
                PaintItem::Box { node: n, .. } if *n == node => item.clip,
                _ => None,
            })
            .expect("clipped box");
        // Left: 20 + 50% (6) = 26; top: 20 + 50% (6) = 26; width: 12 - 6 - (-6) = 12; height: 6.
        assert_eq!(box_clip, Rect::new(26., 26., 12., 6.));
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
        let page = page(
            r##"<style>body { margin: 0; font-size: 16px; line-height: 20px; }</style>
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
