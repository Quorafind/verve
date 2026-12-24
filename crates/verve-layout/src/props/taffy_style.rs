//! The `taffy::Style` a box is laid out with: its display, position, sizes, spacing and
//! borders, its alignment, flex and grid, and the size a replaced element has of its own.

use taffy::style_helpers::{TaffyAuto, auto, length, percent, zero};
use taffy::{
    AlignContent, AlignItems, BoxSizing, Clear, Dimension, FlexDirection, FlexWrap, Float,
    LengthPercentage, LengthPercentageAuto, Overflow, Point, Rect, Size,
};
use verve_dom::NodeId;

use super::{
    Clip, Display, Follow, IntrinsicSize, MARGIN_SIDES, PADDING_SIDES, Position, ReadContext,
    Reader, VerticalPadding, floats_right, logical_side, overflow_pair, parse_fit_content_dim,
    parse_intrinsic_size,
};
use crate::grid::{self, Raw};
use crate::props_anchor::{MultiCol, apply_flow_modes, intrinsic_svg, read_multicol};
use crate::replaced::{self, Replaced};
use crate::value::{DimVal, call_arguments, number};

pub(super) fn read_layout_style(
    reader: &mut Reader,
    context: &ReadContext,
    node: NodeId,
    tag: Option<&str>,
    display: Display,
    position: Position,
    float: bool,
) -> (
    taffy::Style,
    [bool; 2],
    Option<MultiCol>,
    Option<Replaced>,
    Follow,
) {
    let mut style = taffy::Style::default();
    box_model(reader, &mut style, display, position, float);
    item_alignment(reader, &mut style, display);
    flex(reader, &mut style);
    let subgrid = if matches!(display, Display::Grid | Display::InlineGrid) {
        grid_container(reader, &mut style);
        [
            grid::is_subgrid(reader.text_or("grid-template-columns", "none")),
            grid::is_subgrid(reader.text_or("grid-template-rows", "none")),
        ]
    } else {
        [false; 2]
    };
    let multicol = read_multicol(|k| reader.text(k), &reader.units, display, reader.color);
    apply_flow_modes(|k| reader.text(k), display, multicol, &mut style);
    let picture = replaced::read_picture(context.snapshot, node, tag, &reader.units);
    let natural = picture
        .as_ref()
        .filter(|_| matches!(tag, Some("img" | "video")))
        .map(|p| p.natural);
    let follow = intrinsic(reader, tag, natural, &mut style);
    if context.snapshot.dom.is_iframe_document_root(node) && style.size.height == Dimension::AUTO {
        style.size.height = percent(1.);
    }
    if context.in_grid {
        grid_item(reader, context.parent_areas, &mut style);
    }
    (style, subgrid, multicol, picture, follow)
}

/// Display, position, sizes, spacing and borders: the box itself.
fn box_model(
    reader: &mut Reader,
    style: &mut taffy::Style,
    display: Display,
    position: Position,
    float: bool,
) {
    let contain_bfc = reader
        .text_or("contain", "none")
        .split_whitespace()
        .any(|word| matches!(word, "paint" | "layout" | "strict" | "content"));
    style.display = match display {
        Display::Flex | Display::InlineFlex => taffy::Display::Flex,
        Display::Grid | Display::InlineGrid | Display::Table => taffy::Display::Grid,
        Display::FlowRoot | Display::InlineBlock => taffy::Display::FlowRoot,
        Display::Block | Display::ListItem if contain_bfc => taffy::Display::FlowRoot,
        Display::None | Display::TableColumn => taffy::Display::None,
        _ => taffy::Display::Block,
    };
    style.item_is_table = display == Display::Table;
    style.direction = if reader
        .text("direction")
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"))
    {
        taffy::Direction::Rtl
    } else {
        taffy::Direction::Ltr
    };
    style.text_align = match reader.text("text-align").map(str::trim) {
        Some("-webkit-center" | "-moz-center") => taffy::TextAlign::LegacyCenter,
        Some("-webkit-left" | "-moz-left") => taffy::TextAlign::LegacyLeft,
        Some("-webkit-right" | "-moz-right") => taffy::TextAlign::LegacyRight,
        _ => taffy::TextAlign::Auto,
    };
    style.box_sizing = if reader.text_or("box-sizing", "content-box") == "border-box" {
        BoxSizing::BorderBox
    } else {
        BoxSizing::ContentBox
    };
    style.position = if position.is_out_of_flow() {
        taffy::Position::Absolute
    } else {
        taffy::Position::Relative
    };
    if float {
        style.float = if floats_right(reader.text_or("float", "none"), reader.container_is_rtl()) {
            Float::Right
        } else {
            Float::Left
        };
    }
    style.clear = match logical_side(reader.text_or("clear", "none"), reader.container_is_rtl()) {
        "left" => Clear::Left,
        "right" => Clear::Right,
        "both" => Clear::Both,
        _ => Clear::None,
    };
    let [overflow_x, overflow_y] = overflow_pair(reader);
    style.overflow = Point {
        x: taffy_overflow(overflow_x),
        y: taffy_overflow(overflow_y),
    };
    let inset = |reader: &mut Reader, side: &str| {
        if reader
            .text(side)
            .is_some_and(|t| call_arguments(t.trim(), "anchor").is_some())
        {
            return auto();
        }
        let dim = reader.dim(side);
        reader.margin_dim(dim)
    };
    if matches!(
        position,
        Position::Relative | Position::Absolute | Position::Fixed
    ) {
        style.inset = Rect {
            left: inset(reader, "left"),
            right: inset(reader, "right"),
            top: inset(reader, "top"),
            bottom: inset(reader, "bottom"),
        };
    }
    sizes(reader, style);
    spacing(reader, style);
    if position.is_out_of_flow() {
        normalize_out_of_flow_margins(style);
    }
}

/// CSS 2.1 §10.3.7 / §10.6.4: auto margins on an out-of-flow box resolve to 0 along any axis
/// where either start or end inset is auto (taffy otherwise centres them).
fn normalize_out_of_flow_margins(style: &mut taffy::Style) {
    if style.inset.left.is_auto() || style.inset.right.is_auto() {
        if style.margin.left.is_auto() {
            style.margin.left = zero();
        }
        if style.margin.right.is_auto() {
            style.margin.right = zero();
        }
    }
    if style.inset.top.is_auto() || style.inset.bottom.is_auto() {
        if style.margin.top.is_auto() {
            style.margin.top = zero();
        }
        if style.margin.bottom.is_auto() {
            style.margin.bottom = zero();
        }
    }
}

fn taffy_overflow(clip: Clip) -> Overflow {
    match clip {
        Clip::Visible => Overflow::Visible,
        Clip::Cut => Overflow::Clip,
        Clip::Hidden => Overflow::Hidden,
        Clip::Scroll | Clip::Auto => Overflow::Scroll,
    }
}

fn sizes(reader: &mut Reader, style: &mut taffy::Style) {
    let width = if let Some(kind) = reader.text("width").and_then(parse_intrinsic_size) {
        reader.intrinsic_width = Some(kind);
        auto()
    } else if let Some(fit_arg) = reader
        .text("width")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
    {
        reader.intrinsic_width = Some(IntrinsicSize::Fit);
        reader
            .intrinsic_limits
            .get_or_insert_with(Default::default)
            .fit_arg = Some(fit_arg);
        auto()
    } else {
        let dim = reader.dim("width");
        reader.dimension_of(dim)
    };
    let height = if let Some(kind) = reader.text("height").and_then(parse_intrinsic_size) {
        if kind == IntrinsicSize::Stretch {
            reader
                .intrinsic_limits
                .get_or_insert_with(Default::default)
                .stretch_height = true;
        } else {
            reader.intrinsic_height = true;
        }
        auto()
    } else if reader
        .text("height")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
        reader.intrinsic_height = true;
        auto()
    } else {
        let dim = reader.dim("height");
        reader.dimension_of(dim)
    };
    let min_w = if let Some(kind) = reader.text("min-width").and_then(parse_intrinsic_size) {
        reader
            .intrinsic_limits
            .get_or_insert_with(Default::default)
            .min_width = Some(kind);
        auto()
    } else if reader
        .text("min-width")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
        auto()
    } else {
        let dim = reader.dim("min-width");
        reader.dimension_of(dim)
    };
    let min_h = if reader.text("min-height").is_some_and(|t| {
        parse_intrinsic_size(t).is_some() || parse_fit_content_dim(t, &reader.units).is_some()
    }) {
        auto()
    } else {
        let dim = reader.dim("min-height");
        reader.dimension_of(dim)
    };
    let max_w = if let Some(kind) = reader.text("max-width").and_then(parse_intrinsic_size) {
        reader
            .intrinsic_limits
            .get_or_insert_with(Default::default)
            .max_width = Some(kind);
        auto()
    } else if reader
        .text("max-width")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
        auto()
    } else {
        let dim = reader.dim("max-width");
        reader.dimension_of(dim)
    };
    let max_h = if reader.text("max-height").is_some_and(|t| {
        parse_intrinsic_size(t).is_some() || parse_fit_content_dim(t, &reader.units).is_some()
    }) {
        auto()
    } else {
        let dim = reader.dim("max-height");
        reader.dimension_of(dim)
    };
    style.size = Size { width, height };
    style.min_size = Size {
        width: min_w,
        height: min_h,
    };
    style.max_size = Size {
        width: max_w,
        height: max_h,
    };
    style.aspect_ratio = reader.text("aspect-ratio").and_then(aspect_ratio);
}

/// `16 / 9`, `1.5`, `auto 4 / 3`, `4 / 3 auto`: the ratio, or `None` for `auto`.
fn aspect_ratio(text: &str) -> Option<f32> {
    let text = text
        .trim()
        .trim_start_matches("auto")
        .trim()
        .trim_end_matches("auto")
        .trim();
    if text.is_empty() {
        return None;
    }
    let (width, height) = text.split_once('/').unwrap_or((text, "1"));
    let (width, height) = (number(width)?, number(height)?);
    (width > 0. && height > 0.).then(|| width / height)
}

fn spacing(reader: &mut Reader, style: &mut taffy::Style) {
    let mut margin = [auto::<LengthPercentageAuto>(); 4];
    let mut padding = [zero::<LengthPercentage>(); 4];
    let mut border = [zero::<LengthPercentage>(); 4];
    for i in 0..4 {
        margin[i] = match reader.text(MARGIN_SIDES[i]) {
            None => zero(),
            Some(text) => {
                let dim = reader.parse_dim(text);
                reader.margin_dim(dim)
            }
        };
        if let Some(text) = reader.text(PADDING_SIDES[i]) {
            let dim = reader.parse_dim(text);
            padding[i] = match dim {
                DimVal::Px(px) if px >= 0. => length(px),
                DimVal::Percent(share) if share >= 0. => {
                    if i % 2 == 0 {
                        reader.padding_percent[i / 2] = Some(VerticalPadding::Percent(share));
                    }
                    percent(share)
                }
                DimVal::Calc(expr) => {
                    let (idx, ptr) = reader.alloc_calc(expr.non_negative());
                    if i % 2 == 0 {
                        reader.padding_percent[i / 2] = Some(VerticalPadding::Calc(idx));
                    }
                    LengthPercentage::calc(ptr)
                }
                _ => zero(),
            };
        }
        border[i] = length(reader.border_side(i));
    }
    style.margin = Rect {
        top: margin[0],
        right: margin[1],
        bottom: margin[2],
        left: margin[3],
    };
    style.padding = Rect {
        top: padding[0],
        right: padding[1],
        bottom: padding[2],
        left: padding[3],
    };
    style.border = Rect {
        top: border[0],
        right: border[1],
        bottom: border[2],
        left: border[3],
    };
}

/// `align-*` and `justify-*`.
fn item_alignment(reader: &Reader, style: &mut taffy::Style, display: Display) {
    style.align_items = reader.text("align-items").and_then(item_align);
    style.align_self = reader.text("align-self").and_then(item_align);
    style.justify_items = reader.text("justify-items").and_then(item_align);
    style.justify_self = reader.text("justify-self").and_then(item_align);
    style.align_content = reader.text("align-content").and_then(content_align);
    if display == Display::TableCell && style.align_content.is_none() {
        style.align_content = match reader.text("vertical-align").map(str::trim) {
            Some("top") => Some(AlignContent::START),
            Some("middle") => Some(AlignContent::CENTER),
            Some("bottom") => Some(AlignContent::END),
            _ => None,
        };
    }
    style.justify_content = reader.text("justify-content").and_then(content_align);
}

fn item_align(text: &str) -> Option<AlignItems> {
    let word = text.split_whitespace().last()?;
    Some(match word {
        "start" | "left" => AlignItems::START,
        "end" | "right" => AlignItems::END,
        "flex-start" => AlignItems::FLEX_START,
        "flex-end" => AlignItems::FLEX_END,
        "self-start" => AlignItems::SELF_START,
        "self-end" => AlignItems::SELF_END,
        "center" => AlignItems::CENTER,
        "baseline" | "first" | "last" => AlignItems::BASELINE,
        "stretch" => AlignItems::STRETCH,
        _ => return None,
    })
}

fn content_align(text: &str) -> Option<AlignContent> {
    let word = text.split_whitespace().last()?;
    Some(match word {
        "start" | "left" => AlignContent::START,
        "end" | "right" => AlignContent::END,
        "flex-start" => AlignContent::FLEX_START,
        "flex-end" => AlignContent::FLEX_END,
        "center" => AlignContent::CENTER,
        "stretch" => AlignContent::STRETCH,
        "space-between" => AlignContent::SPACE_BETWEEN,
        "space-around" => AlignContent::SPACE_AROUND,
        "space-evenly" => AlignContent::SPACE_EVENLY,
        _ => return None,
    })
}

fn flex(reader: &mut Reader, style: &mut taffy::Style) {
    style.flex_direction = match reader.text_or("flex-direction", "row") {
        "column" => FlexDirection::Column,
        "row-reverse" => FlexDirection::RowReverse,
        "column-reverse" => FlexDirection::ColumnReverse,
        _ => FlexDirection::Row,
    };
    style.flex_wrap = match reader.text_or("flex-wrap", "nowrap") {
        "wrap" => FlexWrap::Wrap,
        "wrap-reverse" => FlexWrap::WrapReverse,
        _ => FlexWrap::NoWrap,
    };
    style.flex_grow = reader
        .text("flex-grow")
        .and_then(number)
        .unwrap_or(0.)
        .max(0.);
    style.flex_shrink = reader
        .text("flex-shrink")
        .and_then(number)
        .unwrap_or(1.)
        .max(0.);
    style.flex_basis = if reader.text("flex-basis").is_some_and(|t| {
        let t = t.trim();
        t.eq_ignore_ascii_case("content")
            || parse_intrinsic_size(t).is_some()
            || parse_fit_content_dim(t, &reader.units).is_some()
    }) {
        auto()
    } else {
        let flex_basis = reader.dim("flex-basis");
        reader.dimension_of(flex_basis)
    };
    style.gap = Size {
        width: reader.length_or_zero("column-gap"),
        height: reader.length_or_zero("row-gap"),
    };
}

fn grid_container(reader: &mut Reader, style: &mut taffy::Style) {
    let units = reader.units.clone();
    let cols_text = reader.text_or("grid-template-columns", "none").to_owned();
    let rows_text = reader.text_or("grid-template-rows", "none").to_owned();
    let auto_cols_text = reader.text_or("grid-auto-columns", "auto").to_owned();
    let auto_rows_text = reader.text_or("grid-auto-rows", "auto").to_owned();
    let columns =
        grid::template_with_calc(&cols_text, &units, &mut |expr| reader.alloc_calc(expr).1);
    let rows = grid::template_with_calc(&rows_text, &units, &mut |expr| reader.alloc_calc(expr).1);
    let named = !columns.names.iter().all(Vec::is_empty);
    if named {
        style.grid_template_column_names = columns.names.clone();
    }
    if !rows.names.iter().all(Vec::is_empty) {
        style.grid_template_row_names = rows.names.clone();
    }
    style.grid_template_columns = columns.tracks;
    style.grid_template_rows = rows.tracks;
    style.grid_auto_columns = grid::auto_tracks_with_calc(&auto_cols_text, &units, &mut |expr| {
        reader.alloc_calc(expr).1
    });
    style.grid_auto_rows = grid::auto_tracks_with_calc(&auto_rows_text, &units, &mut |expr| {
        reader.alloc_calc(expr).1
    });
    let flow = reader.text_or("grid-auto-flow", "row");
    let dense = flow.contains("dense");
    style.grid_auto_flow = match (flow.contains("column"), dense) {
        (true, true) => taffy::GridAutoFlow::ColumnDense,
        (true, false) => taffy::GridAutoFlow::Column,
        (false, true) => taffy::GridAutoFlow::RowDense,
        (false, false) => taffy::GridAutoFlow::Row,
    };
}

/// A grid item's placement.
fn grid_item(reader: &Reader, areas: Option<&grid::Areas>, style: &mut taffy::Style) {
    let raw = Raw {
        area: reader.text("grid-area"),
        row: reader.text("grid-row"),
        column: reader.text("grid-column"),
        row_start: reader.text("grid-row-start"),
        row_end: reader.text("grid-row-end"),
        column_start: reader.text("grid-column-start"),
        column_end: reader.text("grid-column-end"),
    };
    let none = grid::Areas::default();
    let lines = grid::lines(&raw, areas.unwrap_or(&none));
    style.grid_row = lines.row;
    style.grid_column = lines.column;
}

/// The size of a replaced element that its attributes and the web platform give it: `<canvas>`,
/// `<iframe>`, `<video>`, `<embed>`, `<object>` and `<svg>` are 300 by 150, and a picture is
/// what its `width` and `height` say. A size a style sets wins.
///
/// An `<img>` whose picture has arrived is as big as the picture, or follows its ratio from the one
/// side its attributes or its style give; before that, `width` and `height` together give the
/// size. Answers how the size follows the ratio, if it does.
fn intrinsic(
    reader: &Reader,
    tag: Option<&str>,
    natural: Option<[f32; 2]>,
    style: &mut taffy::Style,
) -> Follow {
    // A `<video>` with a poster is as big as its poster; without one, 300x150.
    // `<audio controls>` defaults to 300x54 (Electron 39.8.10); without `controls` UA sets `display: none`.
    if tag == Some("svg") {
        return intrinsic_svg(
            reader.snapshot,
            reader.node,
            &reader.units,
            |k| reader.text(k),
            style,
        );
    }
    let sized_by_picture = tag == Some("img") || (tag == Some("video") && natural.is_some());
    let (default_w, default_h) = match tag {
        Some("video") if natural.is_some() => (None, None),
        Some("audio") => (Some(300.), Some(54.)),
        Some("canvas" | "iframe" | "video" | "embed" | "object") => (Some(300.), Some(150.)),
        Some("img") => (None, None),
        _ => return Follow::Nothing,
    };
    style.item_is_replaced = true;
    let attribute = |name: &str| {
        reader
            .snapshot
            .dom
            .get(reader.node)
            .and_then(|node| node.attr(name))
            .and_then(|value| value.trim().trim_end_matches("px").parse::<f32>().ok())
            .filter(|size| *size >= 0.)
    };
    // The attributes are presentational hints: a declaration of the property, `auto` too, wins.
    // `<audio>` has no HTML `width`/`height` dimension attributes (HTML §4.8.16).
    let said = |name: &str| reader.text(name).is_some();
    let accepts_size_attrs = tag != Some("audio");
    let wide = accepts_size_attrs
        .then(|| attribute("width").filter(|_| !said("width")))
        .flatten();
    let high = accepts_size_attrs
        .then(|| attribute("height").filter(|_| !said("height")))
        .flatten();
    let natural = natural.filter(|size| size[0] > 0. && size[1] > 0.);
    let (css_wide, css_high) = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    if !css_wide {
        style.size.width = wide.or(default_w).map_or(Dimension::AUTO, length);
    }
    if !css_high {
        style.size.height = high.or(default_h).map_or(Dimension::AUTO, length);
    }
    let known = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    let (Some(size), true, None) = (natural, sized_by_picture, style.aspect_ratio) else {
        return Follow::Nothing;
    };
    let ratio = size[0] / size[1];
    match known {
        (true, false) => Follow::Height(ratio),
        (false, true) => Follow::Width(ratio),
        (false, false) => {
            style.size.width = length(size[0]);
            style.size.height = length(size[1]);
            Follow::Natural(size)
        }
        (true, true) => {
            // When either axis is relative (`%`/`calc()`), it becomes indefinite against an
            // `auto`-sized containing block (CSS Sizing 3 §5.2); preserving the intrinsic aspect
            // ratio lets taffy derive the indefinite axis while leaving two definite axes alone.
            let is_relative = |dim: Dimension| {
                let raw = dim.into_raw();
                raw.tag() == taffy::CompactLength::PERCENT_TAG || raw.is_calc()
            };
            if is_relative(style.size.width) || is_relative(style.size.height) {
                style.aspect_ratio = Some(ratio);
            }
            Follow::Nothing
        }
    }
}
