//! Tests for animated image frames in a display list.

use super::*;

fn picture(frame: u32) -> DisplayList {
    DisplayList {
        items: vec![PaintItem::Image {
            node: 1,
            bounds: Rect::new(0., 0., 1., 1.),
            clip: Rect::new(0., 0., 1., 1.),
            image: ImageKey(3),
            fit: ObjectFit::Fill,
            frame,
        }]
        .into(),
        ..DisplayList::default()
    }
}

#[test]
fn a_list_that_differs_only_in_frames_is_the_same_for_a_screenshot() {
    let (first, next) = (picture(0), picture(1));
    assert!(first.same_but_frames(&next));
    let moved = with_bounds(&next);
    assert!(!first.same_but_frames(&moved));
    let frames = [(ImageKey(3), 1)].into();
    assert_eq!(first.with_frames(&frames).items, next.items);
}

fn with_bounds(list: &DisplayList) -> DisplayList {
    let mut list = list.clone();
    list.items.mutate_at(0, |item| {
        if let PaintItem::Image { bounds, .. } = item {
            bounds.x = 5.;
        }
    });
    list
}

#[test]
fn paint_item_stays_compact() {
    assert!(std::mem::size_of::<PaintItem>() <= 72);
    assert!(
        std::mem::size_of::<BoxItem>() <= 64,
        "BoxItem grew to {} bytes",
        std::mem::size_of::<BoxItem>()
    );
}
