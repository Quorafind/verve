//! The part of a form control that is neither its box nor its text (P32): what the shell draws
//! of a check, a slider, a caret, a composition.

use verve_dom::Rect;

use super::{Effect, Painter};
use crate::controls;
use crate::display_list::{ControlItem, PaintItem};

impl Painter<'_> {
    /// The control item of the box `index`, whose border box is `rect`, if it has one. A control
    /// whose style says `appearance: none` is a plain box and has none, except for a text field:
    /// its text, caret and selection stay.
    pub(super) fn control(&mut self, index: usize, rect: Rect) {
        let snapshot = self.text.snapshot;
        let node = self.tree.boxes[index].node;
        if let Some(kind) = controls::media_bar_kind(snapshot, node) {
            let content = crate::svg::content_box(rect, self.laid, index);
            if content.width > 0. && content.height > 0. {
                self.items.push(PaintItem::Control(Box::new(ControlItem {
                    node,
                    bounds: content,
                    kind,
                    look: controls::look(snapshot, node),
                })));
            }
            return;
        }
        let measurer = self.text.measurer;
        if !controls::draws_itself(snapshot, node)
            || controls::is_text_field(snapshot, node)
            || controls::list_pitch(snapshot, measurer, node).is_some()
            || controls::is_plain(snapshot, node)
        {
            return;
        }
        let lines = self.tree.inline[index].as_deref();
        let Some(kind) = controls::kind_of(snapshot, measurer, node, lines, [0.; 2]) else {
            return;
        };
        self.items.push(PaintItem::Control(Box::new(ControlItem {
            node,
            bounds: rect,
            kind,
            look: controls::look(snapshot, node),
        })));
    }

    /// The caret and the composition of the text field `index` (or the shaded rows of a list
    /// box, whose item is its content box), inside the clip and the scroll frame its text is in
    /// (`wanted`), so that they move and are cut as the glyphs are.
    pub(super) fn text_field(&mut self, index: usize, wanted: &[Effect]) {
        let snapshot = self.text.snapshot;
        let node = self.tree.boxes[index].node;
        let measurer = self.text.measurer;
        let list = controls::list_pitch(snapshot, measurer, node).is_some();
        if !list && !controls::is_text_field(snapshot, node) {
            return;
        }
        let rect = self.placed.paint_rect[index];
        let [top, right, bottom, left] = self.laid.around_lines(index);
        let origin = [rect.x + left, rect.y + top];
        let lines = self.tree.inline[index].as_deref();
        let Some(kind) = controls::kind_of(snapshot, measurer, node, lines, origin) else {
            return;
        };
        let bounds = if list {
            let (across, down) = (left + right, top + bottom);
            Rect::new(
                origin[0],
                origin[1],
                (rect.width - across).max(0.),
                (rect.height - down).max(0.),
            )
        } else {
            rect
        };
        self.enter(wanted);
        self.items.push(PaintItem::Control(Box::new(ControlItem {
            node,
            bounds,
            kind,
            look: controls::look(snapshot, node),
        })));
        self.items
            .extend(controls::empty_glyphs(snapshot, measurer, node, origin));
    }
}
