//! The selection of a text field as scripts see it (`selectionStart`, `setSelectionRange()`,
//! `setRangeText()`, …), as HTML defines it: offsets in UTF-16 code units of the field's value,
//! a direction kept even for a caret, and a `select` event due whenever the selection changes.

use crate::dom::{Dom, NodeId};

/// A field's selection: its start and end in UTF-16 code units, and whether it runs backward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub start: usize,
    pub end: usize,
    pub backward: bool,
}

/// Where `setRangeText()` leaves the selection after it puts the new text in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RangeMode {
    /// Around the new text.
    Select,
    /// A caret before it.
    Start,
    /// A caret after it.
    End,
    /// Where it was, moved along with the text around it.
    Preserve,
}

impl RangeMode {
    /// The `SelectionMode` enum value `text` names.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "select" => Some(Self::Select),
            "start" => Some(Self::Start),
            "end" => Some(Self::End),
            "preserve" => Some(Self::Preserve),
            _ => None,
        }
    }
}

impl Dom {
    /// Brings the draft of a field nothing has set or typed into up to its value (a textarea
    /// whose children changed), keeping its caret and selection as far as the text reaches.
    pub(crate) fn sync_draft(&mut self, id: NodeId) {
        let Some(node) = self.get(id) else {
            return;
        };
        if node.dirty_value() || node.draft().is_none() {
            return;
        }
        let value = self.value(id);
        let stale = (self.get(id))
            .and_then(|n| n.draft())
            .is_some_and(|draft| draft.text() != value);
        if stale && let Some(draft) = self.get_mut(id).and_then(|n| n.draft_mut()) {
            draft.reset_text(value);
        }
    }

    /// The selection of the field `id`, `None` for a node with no text to select.
    pub(crate) fn text_selection(&mut self, id: NodeId) -> Option<Selection> {
        self.sync_draft(id);
        let draft = self.get(id)?.draft()?;
        let range = draft.selection();
        Some(Selection {
            start: draft.offset_to_utf16(range.start),
            end: draft.offset_to_utf16(range.end),
            backward: draft.is_reversed(),
        })
    }

    /// HTML's "set the selection range" of the field `id`: offsets past the end are the end,
    /// and an end at or before the start puts both there. Answers whether the selection
    /// changed, when a `select` event is due.
    pub(crate) fn set_selection_range(
        &mut self,
        id: NodeId,
        start: usize,
        end: usize,
        backward: bool,
    ) -> bool {
        let Some(before) = self.text_selection(id) else {
            return false;
        };
        let Some(draft) = self.get_mut(id).and_then(|n| n.draft_mut()) else {
            return false;
        };
        let length = draft.offset_to_utf16(draft.text().len());
        let end = end.min(length);
        let start = start.min(end);
        let range = draft.offset_from_utf16(start)..draft.offset_from_utf16(end);
        draft.select_range(range, backward);
        self.text_selection(id) != Some(before)
    }

    /// `setRangeText()` on the field `id`: `replacement` in place of the UTF-16 `range` (the
    /// selection when `None`), clamped to the text, and the selection after it as `mode` says.
    /// The field's value is its own from then on. Answers whether the selection changed.
    pub(crate) fn set_range_text(
        &mut self,
        id: NodeId,
        replacement: &str,
        range: Option<(usize, usize)>,
        mode: RangeMode,
    ) -> bool {
        let Some(before) = self.text_selection(id) else {
            return false;
        };
        let Some(node) = self.get_mut(id) else {
            return false;
        };
        node.set_dirty_value(true);
        let Some(draft) = node.draft_mut() else {
            return false;
        };
        let mut units: Vec<u16> = draft.text().encode_utf16().collect();
        let (start, end) = range.unwrap_or((before.start, before.end));
        let start = start.min(units.len());
        let end = end.min(units.len()).max(start);
        let added: Vec<u16> = replacement.encode_utf16().collect();
        let new_end = start + added.len();
        units.splice(start..end, added);
        let (selection_start, selection_end) = match mode {
            RangeMode::Select => (start, new_end),
            RangeMode::Start => (start, start),
            RangeMode::End => (new_end, new_end),
            RangeMode::Preserve => {
                // What was after the replaced text moves with it; what was in it goes to its
                // edges.
                let moved = |at: usize, inside: usize| {
                    if at > end {
                        at - end + new_end
                    } else if at > start {
                        inside
                    } else {
                        at
                    }
                };
                (moved(before.start, start), moved(before.end, new_end))
            }
        };
        draft.reset_text(String::from_utf16_lossy(&units));
        self.set_selection_range(id, selection_start, selection_end, false);
        self.text_selection(id) != Some(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(dom: &mut Dom, value: &str) -> NodeId {
        let input = dom.create_element("input");
        dom.set_attr(input, "value", value);
        input
    }

    fn selection(dom: &mut Dom, id: NodeId) -> (usize, usize, bool) {
        let s = dom.text_selection(id).unwrap();
        (s.start, s.end, s.backward)
    }

    #[test]
    fn a_selection_range_is_clamped_and_keeps_its_direction() {
        let mut dom = Dom::new();
        let input = field(&mut dom, "foobar");
        assert_eq!(selection(&mut dom, input), (0, 0, false));
        assert!(dom.set_selection_range(input, 1, 3, true));
        assert_eq!(selection(&mut dom, input), (1, 3, true));
        assert!(!dom.set_selection_range(input, 1, 3, true));
        assert!(dom.set_selection_range(input, 5, 2, false));
        assert_eq!(selection(&mut dom, input), (2, 2, false));
        assert!(dom.set_selection_range(input, 2, 2, true));
        assert_eq!(selection(&mut dom, input), (2, 2, true));
        dom.set_selection_range(input, 4, 1000, false);
        assert_eq!(selection(&mut dom, input), (4, 6, false));
    }

    #[test]
    fn range_text_replaces_and_moves_the_selection_as_its_mode_says() {
        let mut dom = Dom::new();
        let input = field(&mut dom, "foobar");
        dom.set_selection_range(input, 0, 3, false);
        dom.set_range_text(input, "foobar2", None, RangeMode::Preserve);
        assert_eq!(dom.value(input), "foobar2bar");
        assert_eq!(selection(&mut dom, input), (0, 7, false));

        dom.set_value(input, "foobar");
        dom.set_selection_range(input, 0, 5, false);
        dom.set_range_text(input, "", Some((3, 6)), RangeMode::Preserve);
        assert_eq!(dom.value(input), "foo");
        assert_eq!(selection(&mut dom, input), (0, 3, false));

        dom.set_value(input, "foobar");
        dom.set_range_text(input, "foo", Some((3, 6)), RangeMode::Select);
        assert_eq!(selection(&mut dom, input), (3, 6, false));
        dom.set_range_text(input, "foobar", Some((3, 6)), RangeMode::End);
        assert_eq!(dom.value(input), "foofoobar");
        assert_eq!(selection(&mut dom, input), (9, 9, false));
        dom.set_range_text(input, "x", Some((10, 20)), RangeMode::Start);
        assert_eq!(dom.value(input), "foofoobarx");
        assert_eq!(selection(&mut dom, input), (9, 9, false));
    }
}
