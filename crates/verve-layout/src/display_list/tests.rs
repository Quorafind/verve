//! Tests for the display list: hitboxes, frame offsets, wheel scrolling, opacity groups and
//! borders.

use super::*;

fn hitbox(node: NodeId, x: f32) -> PaintItem {
    PaintItem::Hitbox {
        node,
        bounds: Rect::new(x, 0., 10., 10.),
        cursor: Cursor::Auto,
        app_region: None,
    }
}

#[test]
fn the_last_hitbox_under_the_pointer_wins() {
    let list = DisplayList {
        revision: 1,
        items: vec![hitbox(1, 0.), hitbox(2, 5.), PaintItem::PopClip].into(),
        ..DisplayList::default()
    };
    let none = |_: NodeId| None;
    assert_eq!(list.hit_test(2., 2., &none), Some(1));
    assert_eq!(list.hit_test(7., 2., &none), Some(2));
    assert_eq!(list.hit_test(40., 2., &none), None);
    assert_eq!(list.resolved_hitboxes(&none).len(), 2);
}

#[test]
fn a_frame_moves_its_hitboxes_by_the_offset_and_cuts_them_to_the_clip() {
    let port = Rect::new(0., 0., 100., 100.);
    let list = DisplayList {
        revision: 1,
        items: vec![
            PaintItem::PushClip {
                bounds: port,
                radii: [0.; 4],
            },
            PaintItem::PushScroll { node: 9 },
            hitbox(1, 150.),
            PaintItem::PopScroll,
            PaintItem::PopClip,
            PaintItem::Scroller {
                node: 9,
                viewport: port,
                content: [300., 100.],
                back: [false; 2],
                scrollbar: true,
                scrollbar_style: None,
            },
        ]
        .into(),
        scrolls: HashMap::from([(9, [120., 0.])]),
        ..DisplayList::default()
    };
    let own = |_: NodeId| None;
    // At the list's own offset the box (150..160 in the frame) is at 30..40 in the window.
    assert_eq!(list.hit_test(35., 5., &own), Some(1));
    assert_eq!(list.hit_test(155., 5., &own), None);
    // The shell has scrolled on to 145: the box is at 5..15, still in the clip.
    let shell = |node: NodeId| (node == 9).then_some([145., 0.]);
    assert_eq!(list.hit_test(10., 5., &shell), Some(1));
    assert_eq!(list.hit_test(35., 5., &shell), None);
    // Scrolled to zero it is outside the clip: nothing there to hit.
    let zero = |node: NodeId| (node == 9).then_some([0., 0.]);
    assert_eq!(list.hit_test(155., 5., &zero), None);
    assert!(list.resolved_hitboxes(&zero).is_empty());
}

#[test]
fn the_wheel_scrolls_the_nearest_container_that_can_move_and_chains_outwards() {
    let scroller = |node: NodeId, size: f32, content: [f32; 2]| PaintItem::Scroller {
        node,
        viewport: Rect::new(0., 0., size, size),
        content,
        back: [false; 2],
        scrollbar: true,
        scrollbar_style: None,
    };
    let area = |node: NodeId, size: f32| PaintItem::Hitbox {
        node,
        bounds: Rect::new(0., 0., size, size),
        cursor: Cursor::Auto,
        app_region: None,
    };
    // Container 2 (50 wide, 100 of content, scrolled to its end) is inside container 1 (100
    // wide, 400 of content). Each container's box is a hitbox, its own outside its frame: the
    // wheel starts from the topmost one under the pointer.
    let list = DisplayList {
        revision: 1,
        items: vec![
            area(1, 100.),
            PaintItem::PushScroll { node: 1 },
            area(2, 50.),
            scroller(2, 50., [50., 100.]),
            PaintItem::PopScroll,
            scroller(1, 100., [100., 400.]),
        ]
        .into(),
        scrolls: HashMap::from([(2, [0., 50.])]),
        ..DisplayList::default()
    };
    let own = |_: NodeId| None;
    // Down: the inner one is at its end, so the outer takes it.
    assert_eq!(list.wheel(10., 10., [0., 40.], &own), Some((1, [0., 40.])));
    // Up: the inner one can.
    assert_eq!(list.wheel(10., 10., [0., -20.], &own), Some((2, [0., 30.])));
    // Outside the inner one, the outer.
    assert_eq!(
        list.wheel(80., 80., [0., 500.], &own),
        Some((1, [0., 300.]))
    );
    // Nothing sideways in boxes that have no width to scroll, and nothing outside them.
    assert_eq!(list.wheel(10., 10., [30., 0.], &own), None);
    assert_eq!(list.wheel(500., 10., [0., 10.], &own), None);
    // The shell's own offset is the one the wheel moves on from.
    let shell = |node: NodeId| (node == 1).then_some([0., 300.]);
    assert_eq!(list.wheel(80., 80., [0., 500.], &shell), None);
}

#[test]
fn opacity_groups_multiply_and_end() {
    let list = DisplayList {
        revision: 1,
        items: vec![
            PaintItem::PushOpacity {
                node: 1,
                opacity: 0.5,
            },
            hitbox(1, 0.),
            PaintItem::PushOpacity {
                node: 2,
                opacity: 0.5,
            },
            hitbox(2, 0.),
            PaintItem::PopOpacity,
            PaintItem::PopOpacity,
            hitbox(3, 0.),
        ]
        .into(),
        ..DisplayList::default()
    };
    let seen: Vec<f32> = list
        .placed(&|_| None)
        .iter()
        .map(|placed| placed.opacity)
        .collect();
    assert_eq!(seen, [0.5, 0.25, 1.]);
}

#[test]
fn a_border_is_visible_when_a_side_draws() {
    assert!(!Border::NONE.is_visible());
    let mut border = Border::NONE;
    border.widths[1] = 2.;
    border.styles[1] = BorderLine::Solid;
    assert!(!border.is_visible());
    border.colors[1] = [0., 0., 0., 1.];
    assert!(border.is_visible());
}

#[test]
fn baked_scrolls_shifts_only_by_predicted_delta_and_chains_nested_projected_scrollers() {
    let scroller = |node: NodeId, viewport: Rect, content: [f32; 2]| PaintItem::Scroller {
        node,
        viewport,
        content,
        back: [false; 2],
        scrollbar: false,
        scrollbar_style: None,
    };
    let mut list = DisplayList {
        revision: u64::MAX,
        root: Some(1),
        items: vec![
            PaintItem::PushScroll { node: 1 },
            PaintItem::Hitbox {
                node: 10,
                bounds: Rect::new(20., 100., 60., 30.),
                cursor: Cursor::Pointer,
                app_region: None,
            },
            PaintItem::PopScroll,
            scroller(1, Rect::new(0., 0., 400., 300.), [400., 1200.]),
            scroller(2, Rect::new(0., 0., 150., 300.), [150., 600.]),
        ]
        .into(),
        scrolls: HashMap::from([(1, [0., 200.]), (2, [0., 250.])]),
        baked_scrolls: HashMap::from([(1, [0., 200.]), (2, [0., 250.])]),
        sticky_scrolls: Arc::new(vec![2]),
        ..DisplayList::default()
    };

    // Steady state: items baked at offset 200 remain at exact viewport coordinates.
    let steady = list.resolved_hitboxes(&|_| None);
    assert_eq!(steady[0].bounds.y, 100.);
    assert_eq!(list.hit_test(30., 110., &|_| None), Some(10));

    // Predicted root scroll +60 shifts both resolved hitboxes and hit_test up by 60px (not 260px).
    let predicted = |node: NodeId| (node == 1).then_some([0., 260.]);
    let shifted = list.resolved_hitboxes(&predicted);
    assert_eq!(shifted[0].bounds.y, 40.);
    assert_eq!(list.hit_test(30., 50., &predicted), Some(10));
    assert_eq!(list.hit_test(30., 110., &predicted), None);

    // Wheel inside nested scroller 2 hits 2 first (250 -> 300, max 300).
    assert_eq!(
        list.wheel(50., 50., [0., 80.], &|_| None),
        Some((2, [0., 300.]))
    );
    // Once nested scroller 2 is at its end, wheel chains to root 1.
    let nested_end = |node: NodeId| (node == 2).then_some([0., 300.]);
    assert_eq!(
        list.wheel(50., 50., [0., 80.], &nested_end),
        Some((1, [0., 280.]))
    );
    // Wheel outside nested scroller 2 goes straight to root 1.
    assert_eq!(
        list.wheel(250., 50., [0., 80.], &|_| None),
        Some((1, [0., 280.]))
    );

    // `capture_list`-style override of `scrolls` keeps `baked_scrolls` intact, so delta is still 60.
    list.scrolls.insert(1, [0., 260.]);
    assert_eq!(list.resolved_hitboxes(&|_| None)[0].bounds.y, 40.);
}
