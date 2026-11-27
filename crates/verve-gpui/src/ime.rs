//! The input method: what the platform asks of the field that has the keyboard, answered from the
//! page's latest snapshot, and what it composes sent to the page.
//!
//! [`ImeBridge`] owns no text. It forwards what the platform does (`replace_and_mark_text_in_range`
//! and the rest) as [`CompositionEvent`]s and reads what it is asked (the text around the caret,
//! the selection, the composed range) from the focused field's [`Draft`] in the snapshot. The
//! candidate window goes where the page says the caret is (`RendererView.ime_rect`).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Bounds, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window, point, px, size,
};
use verve_dom::{Draft, NodeId, Rect, Snapshot};
use verve_electron::msg::{CompositionEvent, ToRendererInput};

use crate::cursor;
use crate::dom_view::DomState;

/// The element of the page that takes text from an input method: the focused field or editing
/// host, if there is one.
pub(crate) fn editable_focus(snapshot: &Snapshot) -> Option<NodeId> {
    let dom = &snapshot.dom;
    let focused = dom.focused.filter(|id| dom.is_connected(*id))?;
    cursor::takes_text(snapshot, focused).then_some(focused)
}

/// The draft of the field with the keyboard, as the page last published it.
fn focused_draft(state: &DomState) -> Option<Draft> {
    let snapshot = state.snapshot.as_ref()?;
    let id = editable_focus(snapshot)?;
    snapshot.dom.get(id)?.draft.clone()
}

/// A composition the platform has started: where, and as it was last spelled.
struct Composing {
    field: Option<NodeId>,
    spelled: String,
}

/// The platform's text input into the page.
pub(crate) struct ImeBridge {
    state: Rc<RefCell<DomState>>,
    /// The composition going on: an update has arrived and no commit since.
    composing: Option<Composing>,
}

impl ImeBridge {
    pub fn new(state: Rc<RefCell<DomState>>) -> Self {
        Self {
            state,
            composing: None,
        }
    }

    /// Tells the page, and draws the window again if that changed what is typed over it.
    fn tell(&self, input: ToRendererInput, window: &mut Window) {
        if self.state.borrow().tell(input) {
            window.refresh();
        }
    }

    /// Takes the composition that is going on, if it is in the field that has the keyboard now:
    /// one left behind by a field that lost it is over, or its commit would be typed twice.
    fn take_composing(&mut self) -> Option<Composing> {
        let here = (self.state.borrow().snapshot.as_ref()).and_then(editable_focus);
        self.state.borrow_mut().composing = false;
        self.composing.take().filter(|c| c.field == here)
    }
}

impl EntityInputHandler for ImeBridge {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let draft = focused_draft(&self.state.borrow())?;
        let total = draft.offset_to_utf16(draft.text().len());
        let range = range.start.min(total)..range.end.min(total);
        *adjusted_range = Some(range.clone());
        Some(draft.text()[draft.range_from_utf16(range)].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let draft = focused_draft(&self.state.borrow());
        Some(match draft {
            Some(draft) => UTF16Selection {
                range: draft.range_to_utf16(draft.selection()),
                reversed: draft.is_reversed(),
            },
            None => UTF16Selection {
                range: 0..0,
                reversed: false,
            },
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let draft = focused_draft(&self.state.borrow())?;
        draft.marked().map(|range| draft.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, _: &mut Context<Self>) {
        let Some(composing) = self.take_composing() else {
            return;
        };
        // What is composed stays as it was last spelled.
        let commit = CompositionEvent::Commit(composing.spelled);
        self.tell(ToRendererInput::Composition(commit), window);
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        let composing = self.take_composing();
        // On Windows a typed character arrives here after its key went to the page.
        if composing.is_none() && self.state.borrow_mut().input.is_typed(text) {
            return;
        }
        if text.is_empty() && composing.is_none() {
            return;
        }
        let input = if composing.is_some() {
            ToRendererInput::Composition(CompositionEvent::Commit(text.to_owned()))
        } else {
            ToRendererInput::Text(text.to_owned())
        };
        self.tell(input, window);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        if new_text.is_empty() {
            // The composition was cleared: abandoned if one was going, nothing otherwise (the
            // platform also clears after a commit).
            if self.take_composing().is_some() {
                self.tell(
                    ToRendererInput::Composition(CompositionEvent::Cancel),
                    window,
                );
            }
            return;
        }
        let field = (self.state.borrow().snapshot.as_ref()).and_then(editable_focus);
        self.state.borrow_mut().composing = true;
        self.composing = Some(Composing {
            field,
            spelled: new_text.to_owned(),
        });
        let update = CompositionEvent::Update {
            text: new_text.to_owned(),
            selection: new_selected_range,
        };
        self.tell(ToRendererInput::Composition(update), window);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let state = self.state.borrow();
        let rect = state.ime_rect?;
        let single_line = (state.snapshot.as_ref())
            .and_then(|snapshot| Some((snapshot, editable_focus(snapshot)?)))
            .is_some_and(|(snapshot, id)| {
                snapshot.dom.get(id).and_then(|n| n.tag()) == Some("input")
            });
        // GPUI puts the candidate window at the middle of the height it is given. A caret has no
        // width, and the window goes just under it: its bottom edge, as a zero-height rect. For
        // the whole box of a one-line field (no caret to give) that is half way down the box, so
        // the field's bottom edge is given the same way.
        let (y, height) = if single_line || rect.width <= 0. {
            (rect.y + rect.height, 0.)
        } else {
            (rect.y, rect.height)
        };
        let origin: Point<Pixels> = element_bounds.origin + point(px(rect.x), px(y));
        Some(Bounds::new(origin, size(px(rect.width), px(height))))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        // The platform asks on the shell's thread and waits, and the renderer may be busy for as
        // long as a script runs, so the answer is worked out here from what the renderer last
        // published: the glyphs of the field with the keyboard, placed in the window.
        index_at(&self.state.borrow(), point)
    }
}

/// The UTF-16 offset in the focused `<input>` of the character boundary nearest `point` (the
/// window's), from the glyphs the field was drawn with: `0` for a field with no text, whatever
/// its placeholder shows. `None` when no field has the keyboard, or it is a password's or a
/// `<textarea>` (its lines would need the point's y as well).
fn index_at(state: &DomState, point: Point<Pixels>) -> Option<usize> {
    let snapshot = state.snapshot.as_ref()?;
    let node = editable_focus(snapshot)?;
    let found = snapshot.dom.get(node)?;
    let draft = found.draft.as_ref()?;
    let kind = found.attr("type").unwrap_or_default();
    if found.tag() != Some("input") || kind.eq_ignore_ascii_case("password") {
        return None;
    }
    if draft.text().is_empty() {
        return Some(0);
    }
    let (x, _) = crate::input::local(point, state.input.origin);
    let list = state.list.as_ref()?;
    let placed = list.placed(&|moved| state.predicted.get(&moved).copied());
    let (at, glyphs) = placed.iter().find_map(|placed| match placed.item {
        verve_layout::PaintItem::Glyphs {
            node: n,
            origin,
            glyphs,
            ..
        } if *n == node => Some((
            placed.in_window(Rect::new(origin[0], origin[1], 0., 0.)).x,
            glyphs,
        )),
        _ => None,
    })?;
    let byte = boundary_near(glyphs, draft.text().len(), x - at);
    Some(draft.offset_to_utf16(byte))
}

/// The byte of the text whose boundary is nearest `across` from the start of the glyphs: each
/// glyph starts a character, and the end of the text is as far past the last glyph as the one
/// before it was from that.
fn boundary_near(glyphs: &[verve_layout::PlacedGlyph], end: usize, across: f32) -> usize {
    let Some(last) = glyphs.last() else {
        return 0;
    };
    let before = glyphs.len().checked_sub(2).map_or(0., |at| glyphs[at].x);
    let stops = glyphs.iter().map(|glyph| (glyph.x, glyph.byte as usize));
    let ends = std::iter::once((last.x + (last.x - before).max(0.), end));
    let nearest = stops
        .chain(ends)
        .min_by(|a, b| (a.0 - across).abs().total_cmp(&(b.0 - across).abs()));
    nearest.map_or(0, |(_, byte)| byte)
}

/// Whether the field with the keyboard takes an input method: Chromium turns it off for a
/// password field (from its source; hidden windows cannot show it).
pub(crate) fn accepts_ime(snapshot: &Snapshot) -> bool {
    let Some(id) = editable_focus(snapshot) else {
        return false;
    };
    let kind = snapshot.dom.get_attr(id, "type").unwrap_or_default();
    !(snapshot.dom.get(id).and_then(|n| n.tag()) == Some("input")
        && kind.eq_ignore_ascii_case("password"))
}

#[cfg(test)]
mod tests {
    use verve_layout::{FontKey, PlacedGlyph};

    use super::boundary_near;

    fn glyph(x: f32, byte: u32) -> PlacedGlyph {
        PlacedGlyph {
            id: 0,
            x,
            byte,
            is_emoji: false,
            font: FontKey(0),
        }
    }

    #[test]
    fn a_point_goes_to_the_nearest_boundary_and_past_the_last_glyph_to_the_end() {
        let glyphs = [glyph(0., 0), glyph(6., 1), glyph(12., 2)];
        assert_eq!(boundary_near(&glyphs, 3, -4.), 0);
        assert_eq!(boundary_near(&glyphs, 3, 2.), 0);
        assert_eq!(boundary_near(&glyphs, 3, 4.), 1);
        assert_eq!(boundary_near(&glyphs, 3, 13.), 2);
        assert_eq!(boundary_near(&glyphs, 3, 16.), 3);
        assert_eq!(boundary_near(&glyphs, 3, 99.), 3);
        assert_eq!(boundary_near(&[], 0, 5.), 0);
    }
}
