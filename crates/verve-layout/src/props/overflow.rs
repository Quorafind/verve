use verve_dom::Rect;

use super::{Clip, Reader};
use crate::value::{pixels, words};

pub(super) fn overflow_for(reader: &Reader, tag: Option<&str>) -> [Clip; 2] {
    let pair = overflow_pair(reader);
    if tag == Some("iframe") && reader.snapshot.dom.iframe_document(reader.node).is_some() {
        pair.map(|clip| if clip.clips() { clip } else { Clip::Hidden })
    } else if crate::controls::is_text_field(reader.snapshot, reader.node) {
        // The sheet gives a text field `overflow: clip`, yet its text scrolls to the caret, as
        // in Chromium, whose inner editor is the scroller: here the field itself scrolls.
        pair.map(|clip| {
            if clip == Clip::Cut {
                Clip::Hidden
            } else {
                clip
            }
        })
    } else {
        pair
    }
}

/// `overflow` on each axis. Per CSS Overflow 3, when one axis creates a scroll container
/// (`hidden`/`scroll`/`auto`), the other axis cannot remain `visible` (computes to `auto`) or
/// `clip` (computes to `hidden`). By contrast, `clip` paired with `visible` stays `[Clip, Visible]`
/// without creating a scroll container.
pub(super) fn overflow_pair(reader: &Reader) -> [Clip; 2] {
    let x = Clip::parse(reader.text_or("overflow-x", "visible"));
    let y = Clip::parse(reader.text_or("overflow-y", "visible"));
    let coerce = |other: Clip| match other {
        Clip::Visible => Clip::Auto,
        Clip::Cut => Clip::Hidden,
        other => other,
    };
    match (x.is_scroll_container(), y.is_scroll_container()) {
        (true, false) => [x, coerce(y)],
        (false, true) => [coerce(x), y],
        _ => [x, y],
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum VisualBox {
    Border,
    Padding,
    Content,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OverflowClipEdge {
    origin: VisualBox,
    margin: f32,
}

impl OverflowClipEdge {
    pub(super) fn read(reader: &Reader, overflow: [Clip; 2]) -> Option<Self> {
        if overflow != [Clip::Cut; 2] {
            return None;
        }
        let mut origin = VisualBox::Padding;
        let mut margin = 0.;
        for part in words(reader.text("overflow-clip-margin")?) {
            origin = match part {
                "border-box" => VisualBox::Border,
                "padding-box" => VisualBox::Padding,
                "content-box" => VisualBox::Content,
                length => {
                    margin = pixels(length, &reader.units)?.max(0.);
                    continue;
                }
            };
        }
        (origin != VisualBox::Padding || margin != 0.).then_some(Self { origin, margin })
    }

    pub(crate) fn bounds(
        self,
        rect: Rect,
        border: [f32; 4],
        padding: [f32; 4],
    ) -> (Rect, [f32; 4]) {
        let insets = std::array::from_fn(|side| {
            let inset = match self.origin {
                VisualBox::Border => 0.,
                VisualBox::Padding => border[side],
                VisualBox::Content => border[side] + padding[side],
            };
            inset - self.margin
        });
        let [top, right, bottom, left] = insets;
        (
            Rect::new(
                rect.x + left,
                rect.y + top,
                (rect.width - left - right).max(0.),
                (rect.height - top - bottom).max(0.),
            ),
            insets,
        )
    }
}
