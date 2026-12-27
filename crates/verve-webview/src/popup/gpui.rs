//! GPUI 的选择框绘制与事件路由。颜色和容器样式也供日期及颜色选择器复用。

use std::time::Instant;

use ::gpui::{
    Div, FontWeight, IntoElement, ParentElement as _, Styled as _, deferred, div, px, rgb,
};
use verve_dom::{NodeId, Rect};

use super::{Outcome, Popup, ROW, Row};
use crate::dom_view::DomState;

fn from_view(state: &DomState, node: NodeId, previous: Option<Popup>) -> Option<Popup> {
    Popup::from_view(
        node,
        state.snapshot.as_ref()?,
        state.list.as_ref()?,
        state.viewport,
        &|n| state.predicted.get(&n).copied(),
        previous,
    )
}

pub(crate) fn open_under(state: &mut DomState, node: NodeId) -> bool {
    let Some(popup) = from_view(state, node, None) else {
        return false;
    };
    state.popup = Some(popup);
    true
}

pub(crate) fn sync(state: &mut DomState) {
    crate::picker::sync(state);
    if let Some(popup) = state.popup.take() {
        state.popup = from_view(state, popup.select, Some(popup));
    }
}

fn settle(state: &mut DomState, outcome: Outcome) {
    if let Some(input) = outcome.apply(&mut state.popup)
        && let Some(tell) = &state.tell
    {
        tell(input);
    }
}

/// A press at the page point `(x, y)` while a pop-up is open: the pop-up takes it. Answers
/// whether one was open (then the window needs drawing again).
pub(crate) fn on_press(state: &mut DomState, x: f32, y: f32) -> bool {
    if crate::picker::on_press(state, x, y) {
        return true;
    }
    let Some(popup) = &state.popup else {
        return false;
    };
    let outcome = popup.press(x, y);
    settle(state, outcome);
    true
}

/// The pointer moved while a pop-up is open: the option under it is the active one. Answers
/// whether one was open (then the window needs drawing again).
pub(crate) fn on_move(state: &mut DomState, x: f32, y: f32) -> bool {
    if crate::picker::on_move(state, x, y) {
        return true;
    }
    let Some(popup) = &mut state.popup else {
        return false;
    };
    popup.hover(x, y);
    true
}

/// A key while a pop-up is open goes to it. Answers whether the pop-up took the key (the page
/// then hears nothing of it), so that the window is drawn again.
pub(crate) fn on_key(state: &mut DomState, key: &verve_dom::Key, down: bool, now: Instant) -> bool {
    if crate::picker::on_key(state, key, down) {
        return true;
    }
    let Some(popup) = &mut state.popup else {
        return false;
    };
    if down {
        let outcome = popup.key(&key.key, key.modifiers.alt, now);
        settle(state, outcome);
    }
    true
}

/// The wheel turned over the page point `(x, y)`: an open pop-up scrolls its rows when the point
/// is on it. Answers whether it did.
pub(crate) fn on_wheel(state: &mut DomState, (x, y): (f32, f32), lines: i32) -> bool {
    if crate::picker::on_wheel(state, (x, y), lines) {
        return true;
    }
    let Some(popup) = &mut state.popup else {
        return false;
    };
    if !popup.contains(x, y) {
        return false;
    }
    popup.scroll(lines);
    true
}

pub(crate) const WHITE: u32 = 0x00ff_ffff;
pub(crate) const INK: u32 = 0x0000_0000;
pub(crate) const GREY: u32 = 0x0080_8080;
const BORDER: u32 = 0x0076_7676;
pub(crate) const HIGHLIGHT: u32 = 0x0000_78d7;

/// The box of a pop-up over the page, at `rect`: white, bordered, in the controls' text size.
/// Both the select's pop-up and the value pickers draw in one.
pub(crate) fn frame(rect: Rect) -> Div {
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.width))
        .h(px(rect.height))
        .bg(rgb(WHITE))
        .border_1()
        .border_color(rgb(BORDER))
        .text_size(px(13.3333))
        .overflow_hidden()
}

/// The layer that draws the pop-up over the page: a bordered box of rows, the active one in the
/// accent colour with white text.
pub(crate) fn layer(popup: &Popup) -> impl IntoElement + use<> {
    let rows: Vec<_> = popup
        .visible_rows()
        .iter()
        .map(|row| match row {
            Row::Group(label) => div()
                .h(px(ROW))
                .px(px(6.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(INK))
                .child(label.clone()),
            Row::Option(index) => {
                let option = &popup.options[*index];
                let on = popup.active == Some(*index) && !option.disabled;
                let indent = if option.group.is_some() { 16. } else { 6. };
                let (back, ink) = match (on, option.disabled) {
                    (true, _) => (HIGHLIGHT, WHITE),
                    (_, true) => (WHITE, GREY),
                    _ => (WHITE, INK),
                };
                div()
                    .h(px(ROW))
                    .pl(px(indent))
                    .bg(rgb(back))
                    .text_color(rgb(ink))
                    .child(option.label.clone())
            }
        })
        .collect();
    let boxed = frame(popup.rect).line_height(px(ROW)).children(rows);
    deferred(boxed).with_priority(100)
}
