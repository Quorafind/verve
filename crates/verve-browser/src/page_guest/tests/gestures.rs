use verve::isolate::Guest;

use super::{PageInput, WebPageGuest};

pub(super) fn click_node(g: &mut WebPageGuest, node: verve_dom::NodeId, x: f32, y: f32) {
    let p = verve_dom::Pointer {
        x,
        y,
        button: 0,
        buttons: 1,
        ..Default::default()
    };
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Down,
        pointer: p,
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Up,
        pointer: verve_dom::Pointer { buttons: 0, ..p },
        target: Some(node),
    });
    g.tick();
}

pub(super) fn press_key_once(g: &mut WebPageGuest, key: &str) {
    g.apply_input(PageInput::Key {
        down: true,
        key: verve_dom::Key {
            key: key.into(),
            code: key.into(),
            ..Default::default()
        },
    });
    g.tick();
}

pub(super) fn drag_node(
    g: &mut WebPageGuest,
    node: verve_dom::NodeId,
    from: (f32, f32),
    to_x: f32,
) {
    let p = verve_dom::Pointer {
        x: from.0,
        y: from.1,
        button: 0,
        buttons: 1,
        ..Default::default()
    };
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Down,
        pointer: p,
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Move,
        pointer: verve_dom::Pointer { x: to_x, ..p },
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Up,
        pointer: verve_dom::Pointer {
            x: to_x,
            buttons: 0,
            ..p
        },
        target: Some(node),
    });
    g.tick();
}
