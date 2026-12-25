//! What is special about the boxes of `<fieldset>` and `<legend>` (HTML §15.3.13, "The fieldset
//! and legend elements"). How the two are laid out together is in `layout_tree/fieldset.rs`.

use verve_dom::{NodeId, Rect, Snapshot};

use crate::layout_tree::Legend;
use crate::props::{Display, Position, is_float_keyword};

fn has_tag(snapshot: &Snapshot, node: NodeId, tag: &str) -> bool {
    snapshot.dom.get(node).and_then(|found| found.tag()) == Some(tag)
}

/// `display` as a fieldset or a legend takes it: a fieldset is a formatting context of its own,
/// in the lines or out of them, and a legend is always a block. Other elements keep theirs.
pub(crate) fn used_display(snapshot: &Snapshot, node: NodeId, display: Display) -> Display {
    let tag = snapshot.dom.get(node).and_then(|found| found.tag());
    let has_no_box = matches!(display, Display::None | Display::Contents);
    match tag {
        _ if has_no_box => display,
        Some("fieldset") => match display {
            Display::Inline => Display::InlineBlock,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid => display,
            Display::Flex | Display::Grid => display,
            _ => Display::FlowRoot,
        },
        Some("legend") => match display {
            Display::Flex | Display::InlineFlex => Display::Flex,
            Display::Grid | Display::InlineGrid => Display::Grid,
            Display::ListItem | Display::FlowRoot | Display::Table => display,
            Display::InlineBlock => Display::FlowRoot,
            _ => Display::Block,
        },
        _ => display,
    }
}

/// Whether `node`, which is in the flow, is the legend that stands on its fieldset's border: the
/// first `<legend>` child of a fieldset that neither floats nor is taken out of the flow.
pub(crate) fn is_rendered_legend(snapshot: &Snapshot, node: NodeId) -> bool {
    if !has_tag(snapshot, node, "legend") {
        return false;
    }
    let Some(fieldset) = snapshot.dom.flat_parent(node) else {
        return false;
    };
    if !has_tag(snapshot, fieldset, "fieldset") {
        return false;
    }
    let style = |node, property| snapshot.style(node, property).map(str::trim);
    if style(fieldset, "display") == Some("contents") {
        return false;
    }
    let first = snapshot
        .dom
        .flat_children(fieldset)
        .into_iter()
        .find(|&child| {
            has_tag(snapshot, child, "legend")
                && !matches!(style(child, "display"), Some("none" | "contents"))
                && !is_float_keyword(style(child, "float").unwrap_or("none"))
                && !Position::parse(style(child, "position").unwrap_or("static")).is_out_of_flow()
        });
    first == Some(node)
}

/// The layout style of a rendered legend: it holds its floats, and its `justify-self` says where
/// along the border it stands, which is where its `auto` margins put it, or else its `text-align`
/// as in Chromium.
pub(crate) fn settle_legend(snapshot: &Snapshot, node: NodeId, style: &mut taffy::Style) {
    let fieldset = snapshot.dom.flat_parent(node).unwrap_or(node);
    let is_rtl = snapshot
        .style(fieldset, "direction")
        .is_some_and(|direction| direction.trim().eq_ignore_ascii_case("rtl"));
    let mode = crate::props::writing_mode_of(snapshot, fieldset);
    let margin = style.margin;
    let (first, second, runs_back) = if mode.is_vertical() {
        let sideways = mode == taffy::WritingMode::SidewaysLr;
        (margin.top, margin.bottom, is_rtl != sideways)
    } else {
        (margin.left, margin.right, is_rtl)
    };
    let (start, end) = if runs_back {
        (second.is_auto(), first.is_auto())
    } else {
        (first.is_auto(), second.is_auto())
    };
    if style.display == taffy::Display::Block {
        style.display = taffy::Display::FlowRoot;
    }
    style.justify_self = Some(match (start, end) {
        (true, true) => taffy::AlignItems::CENTER,
        (true, false) => taffy::AlignItems::END,
        (false, true) => taffy::AlignItems::START,
        (false, false) => match snapshot.style(node, "text-align").map(str::trim) {
            Some("center") => taffy::AlignItems::CENTER,
            Some("left") if is_rtl => taffy::AlignItems::END,
            Some("right") if !is_rtl => taffy::AlignItems::END,
            _ => taffy::AlignItems::START,
        },
    });
}

/// The part of a box whose border box is `rect` that its background and border are painted in,
/// and the part of that where a legend leaves the border out.
pub(crate) fn painted(rect: Rect, legend: Option<&Legend>) -> (Rect, Option<Rect>) {
    let Some(legend) = legend else {
        return (rect, None);
    };
    let taffy::Rect {
        top,
        right,
        bottom,
        left,
    } = legend.lowered;
    let shown = Rect::new(
        rect.x + left,
        rect.y + top,
        (rect.width - left - right).max(0.),
        (rect.height - top - bottom).max(0.),
    );
    // On whole pixels, so that nothing shows between the pieces the border is painted in.
    let [x, y, width, height] = legend.gap;
    let (from_x, from_y) = ((rect.x + x).round(), (rect.y + y).round());
    let gap = Rect::new(
        from_x,
        from_y,
        (rect.x + x + width).round() - from_x,
        (rect.y + y + height).round() - from_y,
    );
    let is_seen = gap.width > 0. && gap.height > 0.;
    (shown, is_seen.then_some(gap))
}

/// What is left of `rect` round the hole `gap`, in up to four pieces that do not overlap.
pub(crate) fn pieces_round(rect: Rect, gap: Rect) -> impl Iterator<Item = Rect> {
    let (right, bottom) = (rect.x + rect.width, rect.y + rect.height);
    let left_of_gap = gap.x.clamp(rect.x, right);
    let right_of_gap = (gap.x + gap.width).clamp(rect.x, right);
    let above_gap = gap.y.clamp(rect.y, bottom);
    let below_gap = (gap.y + gap.height).clamp(rect.y, bottom);
    let between = right_of_gap - left_of_gap;
    [
        Rect::new(rect.x, rect.y, left_of_gap - rect.x, rect.height),
        Rect::new(right_of_gap, rect.y, right - right_of_gap, rect.height),
        Rect::new(left_of_gap, rect.y, between, above_gap - rect.y),
        Rect::new(left_of_gap, below_gap, between, bottom - below_gap),
    ]
    .into_iter()
    .filter(|piece| piece.width > 0. && piece.height > 0.)
}
