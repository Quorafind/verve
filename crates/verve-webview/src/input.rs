//! What a person does to a window, as the page under it is told: the pointer, the keys, and the
//! modifiers.
//!
//! GPUI's events are turned into [`ToRendererInput`] by plain functions ([`press`], [`release`],
//! [`moved`], [`key_event`]) that a test can call with GPUI's structs and no window. The handlers
//! ([`mouse_down`] and the rest) add the shell's part: the node under the pointer found in the
//! display list, the cursor and link reported to the main process, and the order a key takes
//! ([`KeyRoute`]).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use gpui::{
    App, Bounds, Keystroke, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, NavigationDirection, Pixels, Point, Window,
};
use verve_dom::{Key, NodeId, Pointer};
use verve_page::{HoverNotice, PageInput as ToRendererInput, PointerKind};

use crate::dom_view::DomState;
use crate::{cursor, keymap, link, popup};

/// What the shell remembers of a person's hands between events.
#[derive(Default)]
pub(crate) struct Input {
    /// 仅记录本页面收到的按下。宿主或另一分屏开始的拖动不能在这里合成释放。
    buttons: u16,
    /// 整个页面的命中框。窗口级监听器也会收到宿主浮层上方的事件。
    pub surface: Option<gpui::HitboxId>,
    /// The modifiers held, to find which one a change is.
    modifiers: gpui::Modifiers,
    /// The cursor name last reported (`None`: the arrow, which is not reported).
    cursor: Option<&'static str>,
    /// The address under the pointer last reported.
    link: Option<String>,
    /// The node and cursor the pointer was last over, so that nothing is worked out for a move that
    /// stays on both.
    over: Option<(NodeId, verve_layout::Cursor)>,
    /// Where the page's top left corner is in the window.
    pub origin: Point<Pixels>,
    /// Files dragged in from the system are over the window, and the page has been told so.
    pub file_drag: bool,
    /// The pointer is in a drag area, where the page has been told it left.
    in_area: bool,
    /// The pointer moved outside the webview's bounds without an active button drag.
    outside_hover: bool,
    /// The characters keys typed that the system will send again as text, oldest first: they are
    /// dropped when they come. The system's thread may handle more keys before the text of the
    /// first arrives (GPUI drains input before the posted `WM_CHAR`), so this is a queue that
    /// only text takes from.
    typed: VecDeque<String>,
    /// Where a key goes.
    pub keys: Option<Rc<dyn Fn(bool, Key)>>,
    /// Where hover cursor and target URL changes go.
    pub report: Option<Rc<dyn Fn(HoverNotice)>>,
}

/// The most characters waited for; a text that never comes would otherwise fill the queue.
const TYPED_LIMIT: usize = 32;

impl Input {
    pub fn reset_buttons(&mut self) {
        self.buttons = 0;
    }

    fn contains(&self, bounds: Bounds<Pixels>, position: Point<Pixels>, window: &Window) -> bool {
        bounds.contains(&position) && self.surface.is_none_or(|id| id.is_hovered(window))
    }

    /// A key typed `text`, which the system will send again as text.
    pub fn note_typed(&mut self, text: String) {
        if self.typed.len() == TYPED_LIMIT {
            self.typed.pop_front();
        }
        self.typed.push_back(text);
    }

    /// Whether `text` is a character a key typed: it is then taken, so that the one the system
    /// sends as text does not type it twice. Characters older than it that never came are
    /// forgotten with it.
    pub fn is_typed(&mut self, text: &str) -> bool {
        let Some(at) = self.typed.iter().position(|typed| typed == text) else {
            return false;
        };
        self.typed.drain(..=at);
        true
    }
}

/// The DOM's number for a GPUI button: `MouseEvent.button`.
pub(crate) fn button_number(button: MouseButton) -> i16 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::Navigate(NavigationDirection::Back) => 3,
        MouseButton::Navigate(NavigationDirection::Forward) => 4,
    }
}

/// The bit of `MouseEvent.buttons` a button is.
pub(crate) fn button_mask(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
        MouseButton::Navigate(NavigationDirection::Back) => 8,
        MouseButton::Navigate(NavigationDirection::Forward) => 16,
    }
}

/// A point of the window in the page's CSS pixels, `origin` being the page's top left corner.
pub(crate) fn local(position: Point<Pixels>, origin: Point<Pixels>) -> (f32, f32) {
    let at = position - origin;
    (f32::from(at.x), f32::from(at.y))
}

fn pointer_of(
    position: Point<Pixels>,
    origin: Point<Pixels>,
    modifiers: &gpui::Modifiers,
) -> Pointer {
    let (x, y) = local(position, origin);
    Pointer {
        x,
        y,
        modifiers: keymap::modifiers(modifiers),
        ..Pointer::default()
    }
}

/// A button went down over `target`, with `buttons` held after it.
pub(crate) fn press(
    event: &MouseDownEvent,
    origin: Point<Pixels>,
    target: Option<NodeId>,
    buttons: u16,
) -> ToRendererInput {
    let pointer = Pointer {
        button: button_number(event.button),
        count: event.click_count as u32,
        buttons,
        ..pointer_of(event.position, origin, &event.modifiers)
    };
    ToRendererInput::Pointer {
        kind: PointerKind::Down,
        pointer,
        target,
    }
}

/// A button came up over `target`, with `buttons` still held.
pub(crate) fn release(
    event: &MouseUpEvent,
    origin: Point<Pixels>,
    target: Option<NodeId>,
    buttons: u16,
) -> ToRendererInput {
    let pointer = Pointer {
        button: button_number(event.button),
        count: event.click_count as u32,
        buttons,
        ..pointer_of(event.position, origin, &event.modifiers)
    };
    ToRendererInput::Pointer {
        kind: PointerKind::Up,
        pointer,
        target,
    }
}

/// The pointer moved over `target`, with the button GPUI says is held.
pub(crate) fn moved(
    event: &MouseMoveEvent,
    origin: Point<Pixels>,
    target: Option<NodeId>,
) -> ToRendererInput {
    let pointer = Pointer {
        buttons: event.pressed_button.map_or(0, button_mask),
        ..pointer_of(event.position, origin, &event.modifiers)
    };
    ToRendererInput::Pointer {
        kind: PointerKind::Move,
        pointer,
        target,
    }
}

/// A keystroke as the page and the text that follows it have it.
pub(crate) struct Heard {
    /// The key the page hears.
    pub key: Key,
    /// The character the key types by itself, which the system will send again as text.
    pub types: Option<String>,
}

/// What a keystroke is to the page, with the modifiers `now` held in the window and whether GPUI
/// says the character is the system's to compose (`prefer_character_input`). A dead key (an
/// accent that waits for its letter) is `Dead` and types nothing: the composed letter comes as
/// its own key, and an accent with nothing to join comes as text. `None` for a key that means
/// nothing to a page.
pub(crate) fn key_event(
    stroke: &Keystroke,
    held: bool,
    now: &gpui::Modifiers,
    prefer_character_input: bool,
) -> Option<Heard> {
    let key = keymap::key_with(stroke, held, now)?;
    let by_itself = !(key.modifiers.ctrl || key.modifiers.alt || key.modifiers.meta);
    // A dead key then Space is how a lone accent is typed (US-International `'` or `"`): GPUI
    // sends the key "space" with the accent as its key_char (ToUnicode composes it without
    // consuming the dead key). The page hears the accent, as it does for the composed letter.
    if stroke.key == "space"
        && by_itself
        && let Some(accent) = (stroke.key_char.as_deref()).filter(|c| *c != " " && !c.is_empty())
    {
        let key = Key {
            key: accent.to_owned(),
            ..key
        };
        let types = types(&key);
        return Some(Heard { key, types });
    }
    if prefer_character_input && by_itself && stroke.key_char.is_some() {
        return Some(Heard {
            key: keymap::dead(key),
            types: None,
        });
    }
    // A dead key and a letter it cannot take: GPUI's key_char holds both ("´x"). The page hears
    // the letter's key; the accent and the letter come as text.
    if key_char_is_many(stroke) && by_itself {
        let bare = Keystroke {
            key_char: None,
            ..stroke.clone()
        };
        let key = keymap::key_with(&bare, held, now)?;
        return Some(Heard { key, types: None });
    }
    let types = types(&key);
    Some(Heard { key, types })
}

/// Whether the key's text is more than one character: a dead key's accent and the letter it
/// could not take, which Windows composes into two.
fn key_char_is_many(stroke: &Keystroke) -> bool {
    stroke
        .key_char
        .as_deref()
        .is_some_and(|text| text.chars().count() > 1)
}

/// The text a key types by itself, which the system will send again as text: one character, with
/// neither Control, Alt nor the Windows key held (those are shortcuts, or AltGr, whose character
/// only the text carries).
pub(crate) fn types(key: &Key) -> Option<String> {
    let held = key.modifiers;
    let one = key.key.chars().count() == 1;
    (one && !held.ctrl && !held.alt && !held.meta).then(|| key.key.clone())
}

/// The topmost hitbox at `(x, y)` of the page: its node and the cursor it asks for.
///
/// Over a box that is the box's node. Over the words of a run of text that takes the pointer it is
/// the element the words are in (Chromium's rule: a hit on text is a hit on its parent, so an
/// inline link, label or span gets its events, though it makes no box) and the cursor is the one
/// their element's style gives (the I-beam where it is `auto`). It is never the text node.
pub(crate) fn hit(state: &mut DomState, x: f32, y: f32) -> Option<(NodeId, verve_layout::Cursor)> {
    if state.clipped_by_viewport(x, y) {
        return None;
    }
    let plan = state.plan()?;
    let at = plan
        .hitboxes
        .iter()
        .rposition(|hitbox| hitbox.bounds.contains(x, y))?;
    let found = &plan.hitboxes[at];
    let over_text = plan
        .text_at(x, y, at)
        .and_then(|text| state.text_cursor(text.node));
    Some(over_text.unwrap_or((found.node, found.cursor)))
}

/// The pointer is over `over` now: what it shows and the link under it are reported when the node
/// or the cursor changed, so a move from the words of a paragraph to the rest of its box
/// reports the arrow, though the node is the same.
pub(crate) fn follow(state: &mut DomState, over: Option<(NodeId, verve_layout::Cursor)>) {
    if state.input.over != over {
        state.input.over = over;
        report_hover(state, over);
    }
}

/// Reports the cursor and the link under the pointer when they are not the ones last reported.
fn report_hover(state: &mut DomState, over: Option<(NodeId, verve_layout::Cursor)>) {
    let snapshot = state.snapshot.clone();
    let shown = over.map_or(verve_layout::Cursor::Default, |(node, asked)| {
        state.cursor_of(node, asked)
    });
    let name = cursor::name(shown);
    let url = over
        .and_then(|(node, _)| {
            snapshot
                .as_ref()
                .and_then(|snapshot| link::of(snapshot, node))
        })
        .unwrap_or_default();
    let mut events = Vec::new();
    if state.input.cursor.unwrap_or("pointer") != name {
        state.input.cursor = Some(name);
        events.push(HoverNotice::CursorChanged(name.to_owned()));
    }
    if state.input.link.as_deref() != Some(&url) {
        state.input.link = Some(url.clone());
        events.push(HoverNotice::UpdateTargetUrl(url));
    }
    if let Some(report) = &state.input.report {
        events.into_iter().for_each(|event| report(event));
    }
}

/// Whether `(x, y)` is in a part of the window that drags it (`-webkit-app-region: drag`). The
/// system takes presses there as a title bar's (`HTCAPTION`): it moves the window and the release
/// never comes to the app. Electron's frameless-window docs make controls `no-drag` to be
/// clickable, i.e. the page gets no mouse events in a drag region. From those docs and GPUI's
/// source (`gpui_windows` events.rs, the non-client press), not from observation: injected input
/// cannot reach a real title bar.
fn in_drag_area(state: &DomState, x: f32, y: f32) -> bool {
    state.drag_area.iter().any(|rect| {
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
    })
}

/// A button went down over the window; ignored when outside `bounds` so clicks on host chrome
/// (such as a browser toolbar or address bar) do not steal keyboard focus or enter the page.
pub(crate) fn mouse_down(
    state: &Rc<RefCell<DomState>>,
    event: &MouseDownEvent,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let mut state = state.borrow_mut();
    state.input.buttons &= !button_mask(event.button);
    if state.picking {
        return;
    }
    let origin = bounds.origin;
    let (x, y) = local(event.position, origin);
    if !state.input.contains(bounds, event.position, window) || state.clipped_by_viewport(x, y) {
        // Clicking host chrome dismisses any open page pop-up without stealing focus back.
        if state.popup.take().is_some() | state.pick.take().is_some() {
            window.refresh();
        }
        return;
    }
    // An open pop-up takes the press: it chooses, or it closes and the page hears nothing. It
    // comes before the window's drag regions, so that a pop-up over one can be clicked.
    if popup::on_press(&mut state, x, y) {
        window.refresh();
        return;
    }
    if in_drag_area(&state, x, y) {
        return;
    }
    // A click on the page puts the keyboard back on it, wherever GPUI had left it.
    if let Some(focus) = state.focus.clone() {
        window.focus(&focus, cx);
    }
    let target = hit(&mut state, x, y).map(|(node, _)| node);
    state.input.buttons |= button_mask(event.button);
    let buttons = state.input.buttons;
    if state.tell(press(event, origin, target, buttons)) {
        window.refresh();
    }
}

/// A button came up over the page, or outside the window it was pressed in. A file dragged in
/// from the system is let go as a release of the left button (GPUI turns the drag into mouse
/// events), which is the drag's, not the page's: [`crate::drop`] tells the page its `drop`.
pub(crate) fn mouse_up(
    state: &Rc<RefCell<DomState>>,
    event: &MouseUpEvent,
    bounds: Bounds<Pixels>,
    window: &Window,
    cx: &App,
) {
    let mut state = state.borrow_mut();
    let mask = button_mask(event.button);
    let pressed = state.input.buttons & mask != 0;
    state.input.buttons &= !mask;
    if !pressed || state.picking || cx.has_active_drag() {
        return;
    }
    let origin = bounds.origin;
    let (x, y) = local(event.position, origin);
    let target = if !state.input.contains(bounds, event.position, window)
        || state.clipped_by_viewport(x, y)
    {
        // 已按下的页面仍需收到释放；指向文档，避免 None 触发页面线程按矩形重新命中。
        state
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.dom.document)
    } else {
        hit(&mut state, x, y).map(|(node, _)| node)
    };
    let buttons = state.input.buttons;
    state.tell(release(event, origin, target, buttons));
}

/// The pointer moved over the window; leaving `bounds` without an active page drag sends a single
/// `Leave` and clears hovered cursor/URL state.
pub(crate) fn mouse_move(
    state: &Rc<RefCell<DomState>>,
    event: &MouseMoveEvent,
    bounds: Bounds<Pixels>,
    (window, cx): (&mut Window, &App),
) {
    let mut state = state.borrow_mut();
    // The moves of a file dragged in from the system are the drag's: the page hears `dragover`.
    if state.picking || cx.has_active_drag() {
        return;
    }
    if let Some(button) = event.pressed_button {
        if state.input.buttons & button_mask(button) == 0 {
            return;
        }
    } else {
        // 平台可能在窗口外或弹层消耗了释放事件。
        state.input.reset_buttons();
    }
    let origin = bounds.origin;
    let (x, y) = local(event.position, origin);
    let clipped =
        !state.input.contains(bounds, event.position, window) || state.clipped_by_viewport(x, y);
    if event.pressed_button.is_none() && clipped {
        if !std::mem::replace(&mut state.input.outside_hover, true) {
            state.input.over = None;
            state.tell(leave());
            report_hover(&mut state, None);
        }
        return;
    }
    state.input.outside_hover = false;
    if clipped {
        let target = state
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.dom.document);
        state.tell(moved(event, origin, target));
        follow(&mut state, None);
        return;
    }
    if popup::on_move(&mut state, x, y) {
        window.refresh();
        return;
    }
    if in_drag_area(&state, x, y) {
        // One `Leave`, not a stream of moves: the page's hover ends where the window is dragged.
        if !std::mem::replace(&mut state.input.in_area, true) {
            state.input.over = None;
            state.tell(leave());
            report_hover(&mut state, None);
        }
        return;
    }
    state.input.in_area = false;
    let over = hit(&mut state, x, y);
    state.tell(moved(event, origin, over.map(|(node, _)| node)));
    follow(&mut state, over);
}

/// The pointer has left the page.
fn leave() -> ToRendererInput {
    ToRendererInput::Pointer {
        kind: PointerKind::Leave,
        pointer: Pointer::default(),
        target: None,
    }
}

/// The pointer left the window.
pub(crate) fn mouse_exit(state: &Rc<RefCell<DomState>>, _: &MouseExitEvent) {
    let mut state = state.borrow_mut();
    if state.picking {
        return;
    }
    state.tell(leave());
    state.input.over = None;
    report_hover(&mut state, None);
}

/// A key went down or came up. Answers whether the window is to be drawn again: an open pop-up
/// took the key, or the key changed what is typed over a page that has not caught up.
pub(crate) fn key(
    state: &Rc<RefCell<DomState>>,
    stroke: &Keystroke,
    (down, held, prefer_character_input): (bool, bool, bool),
    now: &gpui::Modifiers,
) -> bool {
    let Some(heard) = key_event(stroke, held, now, prefer_character_input) else {
        return false;
    };
    let route = {
        let mut state = state.borrow_mut();
        if popup::on_key(&mut state, &heard.key, down, std::time::Instant::now()) {
            return true;
        }
        // The system sends a typed character as text only when a field takes text.
        let takes_text = (state.snapshot.as_ref()).is_some_and(crate::ime::accepts_ime);
        if let (true, true, Some(text)) = (down, takes_text, heard.types) {
            state.input.note_typed(text);
        }
        state.input.keys.clone()
    };
    if let Some(route) = route {
        let sent = ToRendererInput::Key {
            down,
            key: heard.key.clone(),
        };
        route(down, heard.key);
        return state.borrow().sent(&sent);
    }
    false
}

/// A modifier went down or came up: the page hears its key.
pub(crate) fn modifiers_changed(state: &Rc<RefCell<DomState>>, event: &ModifiersChangedEvent) {
    let (changes, route) = {
        let mut state = state.borrow_mut();
        let changes = keymap::modifier_changes(&state.input.modifiers, &event.modifiers);
        state.input.modifiers = event.modifiers;
        (changes, state.input.keys.clone())
    };
    if let Some(route) = route {
        changes.into_iter().for_each(|(down, key)| route(down, key));
    }
}

#[cfg(test)]
mod tests {
    use gpui::{point, px};

    use super::*;

    fn at(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    fn down(button: MouseButton, count: usize, modifiers: gpui::Modifiers) -> MouseDownEvent {
        MouseDownEvent {
            button,
            position: at(110., 70.),
            modifiers,
            click_count: count,
            first_mouse: false,
        }
    }

    fn pointer_of_input(input: ToRendererInput) -> (PointerKind, Pointer, Option<NodeId>) {
        match input {
            ToRendererInput::Pointer {
                kind,
                pointer,
                target,
            } => (kind, pointer, target),
            other => panic!("not a pointer: {other:?}"),
        }
    }

    #[test]
    fn the_buttons_are_the_doms_numbers_and_masks() {
        let back = MouseButton::Navigate(NavigationDirection::Back);
        let forward = MouseButton::Navigate(NavigationDirection::Forward);
        let numbers = [
            MouseButton::Left,
            MouseButton::Middle,
            MouseButton::Right,
            back,
            forward,
        ]
        .map(button_number);
        assert_eq!(numbers, [0, 1, 2, 3, 4]);
        let masks = [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            back,
            forward,
        ]
        .map(button_mask);
        assert_eq!(masks, [1, 2, 4, 8, 16]);
    }

    #[test]
    fn a_press_is_where_it_is_in_the_page_with_its_click_count_and_modifiers() {
        let held = gpui::Modifiers {
            shift: true,
            platform: true,
            ..gpui::Modifiers::default()
        };
        let event = down(MouseButton::Left, 2, held);
        let (kind, pointer, target) = pointer_of_input(press(&event, at(100., 50.), Some(9), 1));
        assert_eq!(kind, PointerKind::Down);
        assert_eq!((pointer.x, pointer.y), (10., 20.));
        assert_eq!((pointer.button, pointer.count, pointer.buttons), (0, 2, 1));
        assert!(pointer.modifiers.shift && pointer.modifiers.meta);
        assert!(!pointer.modifiers.ctrl && !pointer.modifiers.alt);
        assert_eq!(target, Some(9));
    }

    #[test]
    fn a_release_keeps_the_buttons_that_are_still_down() {
        let event = MouseUpEvent {
            button: MouseButton::Right,
            position: at(0., 0.),
            modifiers: gpui::Modifiers::default(),
            click_count: 1,
        };
        let (kind, pointer, target) = pointer_of_input(release(&event, at(0., 0.), None, 1));
        assert_eq!(kind, PointerKind::Up);
        assert_eq!((pointer.button, pointer.buttons), (2, 1));
        assert_eq!(target, None);
    }

    #[test]
    fn a_move_carries_the_button_held_as_a_mask() {
        let mut event = MouseMoveEvent {
            position: at(5., 6.),
            pressed_button: Some(MouseButton::Middle),
            modifiers: gpui::Modifiers::default(),
        };
        let (kind, pointer, _) = pointer_of_input(moved(&event, at(0., 0.), Some(3)));
        assert_eq!((kind, pointer.buttons), (PointerKind::Move, 4));
        event.pressed_button = None;
        let (_, pointer, _) = pointer_of_input(moved(&event, at(0., 0.), None));
        assert_eq!(pointer.buttons, 0);
    }

    fn stroke(key: &str, key_char: Option<&str>) -> Keystroke {
        Keystroke {
            modifiers: gpui::Modifiers::default(),
            key: key.to_owned(),
            key_char: key_char.map(str::to_owned),
        }
    }

    fn heard(stroke: &Keystroke, now: &gpui::Modifiers, prefer: bool) -> Heard {
        key_event(stroke, false, now, prefer).expect("a key a page hears")
    }

    #[test]
    fn a_key_that_types_a_character_says_so_unless_a_shortcut_or_the_system_composes_it() {
        let none = gpui::Modifiers::default();
        let ctrl = gpui::Modifiers {
            control: true,
            ..none
        };
        assert_eq!(
            heard(&stroke("a", Some("a")), &none, false)
                .types
                .as_deref(),
            Some("a")
        );
        assert_eq!(heard(&stroke("a", None), &ctrl, false).types, None);
        assert_eq!(heard(&stroke("enter", None), &none, false).types, None);
        // Shift is held in the window though GPUI cleared it from the keystroke.
        let shift = gpui::Modifiers {
            shift: true,
            ..none
        };
        let bang = heard(&stroke("!", Some("!")), &shift, false);
        assert!(bang.key.modifiers.shift);
        assert_eq!(bang.types.as_deref(), Some("!"));
    }

    #[test]
    fn a_dead_key_and_a_letter_it_cannot_take_is_the_letters_key_and_both_come_as_text() {
        let none = gpui::Modifiers::default();
        let pair = heard(&stroke("x", Some("´x")), &none, false);
        assert_eq!(
            (pair.key.key.as_str(), pair.key.code.as_str()),
            ("x", "KeyX")
        );
        assert_eq!(pair.types, None);
    }

    #[test]
    fn a_drag_area_is_where_the_page_hears_nothing() {
        let mut state = DomState::default();
        state.drag_area = vec![verve_dom::Rect {
            x: 0.,
            y: 0.,
            width: 100.,
            height: 30.,
        }];
        assert!(in_drag_area(&state, 50., 10.));
        assert!(!in_drag_area(&state, 50., 30.));
        assert!(!in_drag_area(&state, 100., 10.));
    }

    #[test]
    fn a_dead_key_then_space_types_the_accent_once() {
        let none = gpui::Modifiers::default();
        // The shape gpui_windows sends for the second key: "space" carrying the accent.
        let accent = heard(&stroke("space", Some("´")), &none, true);
        assert_eq!(accent.key.key, "´");
        assert_eq!(accent.key.code, "Space");
        assert_eq!(accent.types.as_deref(), Some("´"));
        // A plain Space is still a space.
        let plain = heard(&stroke("space", Some(" ")), &none, false);
        assert_eq!(plain.key.key, " ");
        assert_eq!(plain.types.as_deref(), Some(" "));
    }

    #[test]
    fn a_dead_key_is_dead_for_the_page_and_types_nothing_but_the_letter_after_it_does() {
        let none = gpui::Modifiers::default();
        // GPUI on Windows: the accent is the key_char and the character is the system's to compose.
        let accent = heard(&stroke("'", Some("'")), &none, true);
        assert_eq!(
            (accent.key.key.as_str(), accent.key.code.as_str()),
            ("Dead", "Quote")
        );
        assert_eq!(accent.types, None);
        // The next key arrives composed: "é" on the code of E, typed by the page, and its text
        // is dropped like any other typed character.
        let composed = heard(&stroke("e", Some("é")), &none, false);
        assert_eq!(composed.key.key, "é");
        assert_eq!(composed.types.as_deref(), Some("é"));
        // AltGr (Control and Alt) is a shortcut to the page: the text carries the character.
        let altgr = gpui::Modifiers {
            control: true,
            alt: true,
            ..none
        };
        let at = heard(&stroke("q", Some("@")), &altgr, true);
        assert_eq!(at.key.key, "@");
        assert_eq!(at.types, None);
    }

    #[test]
    fn text_that_comes_late_is_still_dropped_once_per_typed_character() {
        // GPUI drains the keys before the posted WM_CHAR: down a, down b, up a, text a, text b.
        let mut input = Input::default();
        input.note_typed("a".to_owned());
        input.note_typed("b".to_owned());
        // (the key ups change nothing)
        assert!(input.is_typed("a"));
        assert!(input.is_typed("b"));
        // An input method's commit of the same letter is not a typed one.
        assert!(!input.is_typed("a"));
    }

    #[test]
    fn text_that_never_came_is_forgotten_when_a_later_one_arrives() {
        let mut input = Input::default();
        input.note_typed("a".to_owned());
        input.note_typed("b".to_owned());
        // The text of "a" was lost: "b" arrives, and "a" goes with it.
        assert!(input.is_typed("b"));
        assert!(!input.is_typed("a"));
    }

    #[test]
    fn a_stroke_with_no_key_a_page_knows_is_not_sent() {
        let none = gpui::Modifiers::default();
        assert!(key_event(&stroke("shift", None), false, &none, false).is_none());
        let held = key_event(&stroke("enter", None), true, &none, false).expect("a key");
        assert!(held.key.repeat);
        assert_eq!(held.key.key, "Enter");
    }
}
