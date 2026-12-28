use super::*;

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn native_drag_tracks_a_moving_page_popups_and_the_editor() {
    let last = std::rc::Rc::new(RefCell::new(Vec::new()));
    let seen = last.clone();
    let area = DragAreas::new(move |rects| *seen.borrow_mut() = rects);
    let strip = rect(-10., -8., 800., 32.);
    area.replace(vec![AppRegion {
        drag: true,
        rect: strip,
    }]);
    assert_eq!(last.borrow().as_slice(), &[strip]);
    area.place(Some(rect(230., 80., 500., 300.)));
    assert_eq!(last.borrow().as_slice(), &[rect(230., 80., 500., 24.)]);
    area.popup(Some(rect(0., 0., 20., 24.)));
    assert_eq!(last.borrow().as_slice(), &[rect(250., 80., 480., 24.)]);
    area.block(true);
    assert!(last.borrow().is_empty());
    area.place(Some(rect(0., 40., 400., 300.)));
    area.popup(None);
    assert!(last.borrow().is_empty());
    area.block(false);
    assert_eq!(last.borrow().as_slice(), &[rect(0., 40., 400., 24.)]);
    area.place(None);
    assert_eq!(last.borrow().as_slice(), &[strip]);
}
