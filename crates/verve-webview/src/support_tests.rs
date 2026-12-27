//! Unit tests of [`ImeBridge`] with a window of GPUI's test platform (`gpui`'s `test-support`, a
//! dev-dependency only: no build of the `electron` binary has it, which `cargo tree -e normal -p
//! verve-gpui --features jit` shows). GPUI only supplies the `Window` and `Context` here, which
//! the bridge uses for `refresh()`: each test calls the `EntityInputHandler` methods on the
//! bridge itself, in the order the Windows input method is assumed to call them (an inference,
//! not an observation). The registration of the bridge as the window's input handler
//! (`DomElement`'s `handle_input`) and the platform calling through it are not exercised.
//!
//! What is not here, and why: `KeyRoute` needs a `Hub` with a page behind it, the pop-up, the
//! range drag and the echo have their model tested without a window (`popup.rs`, `range`'s DOM
//! tests, `echo.rs`), and the mouse path of the select pop-up needs a laid-out page, which a window
//! of the test platform cannot be given without the whole shell (`tests/electron_headless.rs`
//! runs it).

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AppContext as _, Bounds, Empty, EntityInputHandler as _, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, TestAppContext, point, px, size,
};
use verve_page::{CompositionEvent, PageInput as ToRendererInput, PointerKind};

use crate::dom_view::DomState;
use crate::ime::ImeBridge;

/// What the page was told, in order, by an input handler over `state`.
fn listening() -> (Rc<RefCell<DomState>>, Rc<RefCell<Vec<ToRendererInput>>>) {
    let told = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&told);
    let state = Rc::new(RefCell::new(DomState::default()));
    state.borrow_mut().tell = Some(Rc::new(move |input| sink.borrow_mut().push(input)));
    (state, told)
}

#[gpui::test]
fn a_composition_is_updated_then_committed_and_the_page_is_told_each_step(cx: &mut TestAppContext) {
    let (state, told) = listening();
    let window = cx.add_window(|_, _| Empty);
    window
        .update(cx, |_, window, cx| {
            let bridge = cx.new(|_| ImeBridge::new(Rc::clone(&state)));
            bridge.update(cx, |bridge, cx| {
                bridge.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                assert!(
                    state.borrow().composing,
                    "the shell knows a composition is going on"
                );
                bridge.replace_and_mark_text_in_range(None, "nih", Some(3..3), window, cx);
                bridge.replace_text_in_range(None, "\u{4f60}", window, cx);
            });
            assert!(!state.borrow().composing, "the commit ends it");
        })
        .expect("window update");
    let told = told.borrow();
    let [
        ToRendererInput::Composition(CompositionEvent::Update { text: first, .. }),
        ToRendererInput::Composition(CompositionEvent::Update { text: second, .. }),
        ToRendererInput::Composition(CompositionEvent::Commit(done)),
    ] = &told[..]
    else {
        panic!("{told:?}");
    };
    assert_eq!(
        (first.as_str(), second.as_str(), done.as_str()),
        ("ni", "nih", "\u{4f60}")
    );
}

#[gpui::test]
fn clearing_a_composition_cancels_it_and_clearing_nothing_says_nothing(cx: &mut TestAppContext) {
    let (state, told) = listening();
    let window = cx.add_window(|_, _| Empty);
    window
        .update(cx, |_, window, cx| {
            let bridge = cx.new(|_| ImeBridge::new(Rc::clone(&state)));
            bridge.update(cx, |bridge, cx| {
                // The platform is assumed to clear after a commit as well: with nothing going on
                // that is nothing.
                bridge.replace_and_mark_text_in_range(None, "", None, window, cx);
                bridge.replace_and_mark_text_in_range(None, "a", Some(1..1), window, cx);
                bridge.replace_and_mark_text_in_range(None, "", None, window, cx);
                // A composition the platform ends with `unmark` stays as it was last spelled.
                bridge.replace_and_mark_text_in_range(None, "b", Some(1..1), window, cx);
                bridge.unmark_text(window, cx);
            });
        })
        .expect("window update");
    let told = told.borrow();
    let kinds: Vec<_> = told
        .iter()
        .map(|input| match input {
            ToRendererInput::Composition(CompositionEvent::Update { .. }) => "update",
            ToRendererInput::Composition(CompositionEvent::Cancel) => "cancel",
            ToRendererInput::Composition(CompositionEvent::Commit(_)) => "commit",
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["update", "cancel", "update", "commit"]);
}

#[gpui::test]
fn text_a_key_just_typed_is_not_typed_again_when_the_platform_sends_it(cx: &mut TestAppContext) {
    let (state, told) = listening();
    state.borrow_mut().input.note_typed("x".into());
    let window = cx.add_window(|_, _| Empty);
    window
        .update(cx, |_, window, cx| {
            let bridge = cx.new(|_| ImeBridge::new(Rc::clone(&state)));
            bridge.update(cx, |bridge, cx| {
                // The key already sent it: its text comes again as text and is dropped.
                bridge.replace_text_in_range(None, "x", window, cx);
                // Another character (a paste, an emoji panel) is the page's.
                bridge.replace_text_in_range(None, "y", window, cx);
            });
        })
        .expect("window update");
    let told = told.borrow();
    assert!(
        matches!(&told[..], [ToRendererInput::Text(text)] if text == "y"),
        "{told:?}"
    );
}

fn left_down(x: f32, y: f32) -> MouseDownEvent {
    MouseDownEvent {
        button: MouseButton::Left,
        position: point(px(x), px(y)),
        modifiers: gpui::Modifiers::default(),
        click_count: 1,
        first_mouse: false,
    }
}

fn left_up(x: f32, y: f32) -> MouseUpEvent {
    MouseUpEvent {
        button: MouseButton::Left,
        position: point(px(x), px(y)),
        modifiers: gpui::Modifiers::default(),
        click_count: 1,
    }
}

#[gpui::test]
fn embedded_bounds_clip_toolbar_clicks_and_preserve_page_drag_release(cx: &mut TestAppContext) {
    let (state, told) = listening();
    let window = cx.add_window(|_, _| Empty);
    let page_bounds = Bounds::new(point(px(0.), px(72.)), size(px(800.), px(528.)));
    window
        .update(cx, |_, window, cx| {
            let page_focus = cx.focus_handle();
            let toolbar_focus = cx.focus_handle();
            state.borrow_mut().focus = Some(page_focus.clone());
            window.focus(&toolbar_focus, cx);

            // Click in the browser toolbar above the webview: ignored, and toolbar keeps focus.
            crate::input::mouse_down(&state, &left_down(120., 30.), page_bounds, window, cx);
            assert!(toolbar_focus.is_focused(window));
            assert!(told.borrow().is_empty());

            // Release of that toolbar press is also ignored by the page.
            crate::input::mouse_up(&state, &left_up(120., 30.), page_bounds, window, cx);
            assert!(told.borrow().is_empty());

            // Click inside the embedded webview focuses the page with local coordinates (100, 28).
            crate::input::mouse_down(&state, &left_down(100., 100.), page_bounds, window, cx);
            assert!(page_focus.is_focused(window));

            // Releasing outside the bounds after a page-originated press still reaches the page.
            crate::input::mouse_up(&state, &left_up(100., 20.), page_bounds, window, cx);

            // Moving out into the toolbar without a pressed button sends one Leave.
            let leave_move = MouseMoveEvent {
                position: point(px(100.), px(20.)),
                pressed_button: None,
                modifiers: gpui::Modifiers::default(),
            };
            crate::input::mouse_move(&state, &leave_move, page_bounds, (window, cx));
            crate::input::mouse_move(&state, &leave_move, page_bounds, (window, cx));
        })
        .expect("window update");

    let told = told.borrow();
    assert_eq!(told.len(), 3, "{told:?}");
    assert!(matches!(
        &told[0],
        ToRendererInput::Pointer {
            kind: PointerKind::Down,
            pointer,
            ..
        } if (pointer.x - 100.).abs() < 0.01 && (pointer.y - 28.).abs() < 0.01
    ));
    assert!(matches!(
        &told[1],
        ToRendererInput::Pointer {
            kind: PointerKind::Up,
            ..
        }
    ));
    assert!(matches!(
        &told[2],
        ToRendererInput::Pointer {
            kind: PointerKind::Leave,
            ..
        }
    ));
}
