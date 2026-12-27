//! What a pointer over a page resolves to ([`crate::input::hit`]): the node an event targets and
//! the cursor shown. The page is laid out with the headless measurer, so these are the shell's own
//! hitboxes and runs of text, with no window.

use std::sync::Arc;

use verve_dom::{NodeId, Options, html};
use verve_layout::{Cursor, HeadlessMeasurer, LayoutEngine};

use crate::dom_view::DomState;
use crate::input::hit;

/// A state that shows `markup` in a window of 400 by 300.
// The state's other fields are private to its module and have no use here.
#[allow(clippy::field_reassign_with_default)]
fn showing(markup: &'static str) -> DomState {
    const STACK: usize = 64 << 20;
    // The state holds `Rc`s, so only what it is made of crosses the thread.
    let (snapshot, list) = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            let mut runtime = verve::Runtime::new();
            let options = Options {
                viewport: (400., 300.),
                ..Options::default()
            };
            let document = verve_dom::install(&mut runtime, options).expect("a document");
            let (root, body) = (document.document_node(), document.body());
            verve_dom::host::with_dom(runtime.context(), |dom| {
                dom.empty(body);
                html::parse_document(dom, root, markup);
            });
            let update = document.update();
            let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
            engine.update(&update.snapshot, &update.changes);
            (update.snapshot, engine.display_list())
        })
        .expect("a thread")
        .join()
        .expect("the page laid out");
    let mut state = DomState::default();
    state.snapshot = Some(snapshot);
    state.list = Some(list);
    state
}

/// A point over the words of the run of text in the element with `id`.
fn over_words(state: &mut DomState, id: &str) -> (f32, f32) {
    let plan = state.plan().expect("a plan");
    let snapshot = state.snapshot.as_ref().expect("a snapshot");
    let element = element(snapshot, id);
    let run = (plan.texts.iter())
        .find(|text| crate::cursor::element_of(snapshot, text.node) == element)
        .unwrap_or_else(|| panic!("{id} has no words: {:?}", plan.texts));
    (
        run.bounds.x + run.bounds.width / 2.,
        run.bounds.y + run.bounds.height / 2.,
    )
}

fn element(snapshot: &verve_dom::Snapshot, id: &str) -> NodeId {
    (0..10_000)
        .find(|node| snapshot.dom.get(*node).and_then(|found| found.attr("id")) == Some(id))
        .unwrap_or_else(|| panic!("no element with id {id}"))
}

const PAGE: &str = "<body style='margin:0;font:20px Arial'>\
    <p id=p style='margin:0'>Words</p>\
    <button id=b style='cursor:pointer;margin:0'>Label</button>\
    <div id=m style='cursor:move;margin:0'>Drag</div>\
    <p id=q style='margin:0'>Read <a id=a href='#x'>more</a> text</p>    <label id=l style='display:block'><input type=checkbox> Remember</label>    <div id=w style='-webkit-user-select:none;margin:0'>Chrome</div>\n    <div id=u style='position:absolute;left:200px;top:0;width:150px;height:60px;cursor:move'></div>\
    <div id=o style='position:absolute;left:200px;top:0;width:150px;height:60px;\
        pointer-events:none'>Overlay</div>\
    <button id=n style='margin:0'>Plain</button></body>";

#[gpui::test]
fn secondary_click_belongs_to_the_visible_page_that_received_the_press(
    cx: &mut gpui::TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::prelude::*;
    use gpui::{
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, div, point, px,
    };
    use verve_page::{PageInput, PointerKind};

    let page = showing(
        "<body style='margin:0'><a id='link' href='#' style='display:block;width:300px;height:100px'></a></body>",
    );
    let snapshot = page.snapshot.expect("page snapshot");
    let document = snapshot.dom.document;
    let link = element(&snapshot, "link");
    let received = Rc::new(RefCell::new(Vec::new()));
    let sink = received.clone();
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut view = crate::dom_view::DomView::new(None);
        view.set_page(snapshot, (None, 1, &[]));
        view.show(page.list.expect("display list"));
        view.on_input(Rc::new(move |input| {
            if let PageInput::Pointer {
                kind,
                pointer,
                target,
            } = input
            {
                sink.borrow_mut()
                    .push((kind, pointer.button, pointer.buttons, target));
            }
        }));
        view.set_highlight_overlay(Some(Rc::new(|_| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .size(px(60.))
                .occlude()
                .into_any_element()
        })));
        view
    });
    cx.run_until_parked();
    received.borrow_mut().clear();
    cx.update(|window, cx| {
        let covered = point(px(20.), px(20.));
        let visible = point(px(100.), px(20.));
        let button = MouseButton::Right;
        let down = |position| {
            PlatformInput::MouseDown(MouseDownEvent {
                button,
                position,
                click_count: 1,
                ..Default::default()
            })
        };
        let up = |position| {
            PlatformInput::MouseUp(MouseUpEvent {
                button,
                position,
                click_count: 1,
                ..Default::default()
            })
        };
        // 浮层只做遮挡，不主动拦截，窗口监听器仍会收到整组鼠标事件。
        for event in [
            up(visible),
            down(covered),
            PlatformInput::MouseMove(MouseMoveEvent {
                position: visible,
                pressed_button: Some(button),
                ..Default::default()
            }),
            up(visible),
            down(visible),
            up(covered),
            down(visible),
            up(visible),
            up(visible),
        ] {
            window.dispatch_event(event, cx);
        }
    });
    assert_eq!(
        received.borrow().as_slice(),
        &[
            (PointerKind::Down, 2, 2, Some(link)),
            (PointerKind::Up, 2, 0, Some(document)),
            (PointerKind::Down, 2, 2, Some(link)),
            (PointerKind::Up, 2, 0, Some(link)),
        ]
    );
}

#[test]
fn no_event_is_targeted_at_a_node_of_text() {
    let mut state = showing(PAGE);
    let plan = state.plan().expect("a plan");
    assert!(plan.texts.len() >= 4, "{:?}", plan.texts);
    for text in &plan.texts {
        let (x, y) = (
            text.bounds.x + text.bounds.width / 2.,
            text.bounds.y + text.bounds.height / 2.,
        );
        let (node, _) = hit(&mut state, x, y).expect("something is under the words");
        let snapshot = state.snapshot.as_ref().expect("a snapshot");
        assert!(
            snapshot
                .dom
                .get(node)
                .and_then(|found| found.tag())
                .is_some(),
            "the words of node {} resolve to node {node}, which is not an element",
            text.node
        );
        assert_ne!(node, text.node);
    }
}

#[test]
fn the_cursor_over_words_is_the_one_their_elements_style_gives() {
    let mut state = showing(PAGE);
    let cursor = |state: &mut DomState, id: &str| {
        let (x, y) = over_words(state, id);
        hit(state, x, y).expect("a hit").1
    };
    // Plain words are the I-beam, and a button's label is not selectable text.
    assert_eq!(cursor(&mut state, "p"), Cursor::Text);
    assert_eq!(cursor(&mut state, "n"), Cursor::Default);
    // The prefixed `-webkit-user-select: none` is the same property.
    assert_eq!(cursor(&mut state, "w"), Cursor::Default);
    // `cursor: pointer` on a button shows over its label, and `cursor: move` over a block's words.
    assert_eq!(cursor(&mut state, "b"), Cursor::Pointer);
    assert_eq!(cursor(&mut state, "m"), Cursor::Move);
    // The hitbox past the end of the words keeps what its box asks for.
    let (x, y) = over_words(&mut state, "p");
    assert_eq!(hit(&mut state, 380., y).expect("a hit").1, Cursor::Auto);
    assert!(x < 380.);
}

#[test]
fn a_page_whose_body_says_default_shows_the_arrow_over_its_words() {
    let mut state = showing(
        "<body style='margin:0;font:20px Arial;cursor:default'><p id=p style='margin:0'>Words</p></body>",
    );
    let (x, y) = over_words(&mut state, "p");
    assert_eq!(hit(&mut state, x, y).expect("a hit").1, Cursor::Default);
}

#[test]
fn words_of_an_element_with_pointer_events_none_are_clicked_through() {
    let mut state = showing(PAGE);
    // The overlay's words are over the box that has a `move` cursor and its own node.
    let under = element(state.snapshot.as_ref().expect("a snapshot"), "u");
    let plan = state.plan().expect("a plan");
    let overlay = element(state.snapshot.as_ref().expect("a snapshot"), "o");
    let snapshot = state.snapshot.as_ref().expect("a snapshot");
    let run = (plan.texts.iter())
        .find(|text| crate::cursor::element_of(snapshot, text.node) == overlay)
        .expect("the overlay has words");
    let (x, y) = (
        run.bounds.x + run.bounds.width / 2.,
        run.bounds.y + run.bounds.height / 2.,
    );
    let (node, cursor) = hit(&mut state, x, y).expect("a hit");
    assert_eq!(node, under, "the click goes to what is below");
    assert_eq!(cursor, Cursor::Move, "and so does the cursor");
}

#[test]
fn the_words_of_an_inline_element_target_it_though_it_makes_no_box() {
    let mut state = showing(PAGE);
    let element_of = |state: &DomState, id: &str| element(state.snapshot.as_ref().unwrap(), id);
    // A link in running text: its words are the `<a>`'s (which is what a click follows and
    // `a:hover` matches), the words around it and the rest of the line are the paragraph's.
    let (x, y) = over_words(&mut state, "a");
    let (node, cursor) = hit(&mut state, x, y).expect("a hit");
    assert_eq!(node, element_of(&state, "a"));
    assert_eq!(
        cursor,
        Cursor::Pointer,
        "the hand, as the link's style has it"
    );
    let paragraph = element_of(&state, "q");
    assert_eq!(hit(&mut state, 380., y).expect("a hit").0, paragraph);
    // A label's words are the label's (a click on them toggles its checkbox).
    let (x, y) = over_words(&mut state, "l");
    assert_eq!(
        hit(&mut state, x, y).expect("a hit").0,
        element_of(&state, "l")
    );
}

#[test]
fn an_inner_user_select_text_keeps_the_i_beam_under_an_outer_none() {
    let mut state = showing(
        "<body style='margin:0;font:20px Arial;user-select:none'>         <div id=c style='user-select:text;margin:0'>Content</div>         <div id=n style='margin:0'>Chrome</div></body>",
    );
    let (x, y) = over_words(&mut state, "c");
    assert_eq!(hit(&mut state, x, y).expect("a hit").1, Cursor::Text);
    let (x, y) = over_words(&mut state, "n");
    assert_eq!(hit(&mut state, x, y).expect("a hit").1, Cursor::Default);
}

#[test]
fn the_cursor_is_reported_again_when_it_changes_within_one_element() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use verve_page::HoverNotice;
    let mut state = showing(PAGE);
    let heard = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&heard);
    state.input.report = Some(Rc::new(move |event| sink.borrow_mut().push(event)));
    let (x, y) = over_words(&mut state, "p");
    let on_words = hit(&mut state, x, y);
    let past_them = hit(&mut state, 380., y);
    assert_eq!(
        on_words.map(|h| h.0),
        past_them.map(|h| h.0),
        "one paragraph"
    );
    crate::input::follow(&mut state, on_words);
    crate::input::follow(&mut state, past_them);
    crate::input::follow(&mut state, past_them);
    let cursors: Vec<_> = (heard.borrow().iter())
        .filter_map(|event| match event {
            HoverNotice::CursorChanged(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        cursors,
        ["text", "pointer"],
        "the arrow is reported as Electron names it"
    );
}
