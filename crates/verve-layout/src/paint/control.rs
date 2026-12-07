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
        if !controls::draws_itself(snapshot, node)
            || controls::is_text_field(snapshot, node)
            || controls::list_pitch(snapshot, node).is_some()
            || controls::is_plain(snapshot, node)
        {
            return;
        }
        let lines = self.tree.inline[index].as_deref();
        let Some(kind) = controls::kind_of(snapshot, node, lines, [0.; 2]) else {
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
        let list = controls::list_pitch(snapshot, node).is_some();
        if !list && !controls::is_text_field(snapshot, node) {
            return;
        }
        let rect = self.placed.paint_rect[index];
        let [top, right, bottom, left] = self.laid.border[index];
        let [pad_top, pad_right, pad_bottom, pad_left] = self.laid.padding[index];
        let origin = [rect.x + left + pad_left, rect.y + top + pad_top];
        let lines = self.tree.inline[index].as_deref();
        let Some(kind) = controls::kind_of(snapshot, node, lines, origin) else {
            return;
        };
        let bounds = if list {
            let (across, down) = (
                left + right + pad_left + pad_right,
                top + bottom + pad_top + pad_bottom,
            );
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
        let measurer = self.text.measurer;
        self.items
            .extend(controls::empty_glyphs(snapshot, measurer, node, origin));
    }
}
