//! The `taffy::Style` a box is laid out with: its display, position, sizes, spacing and
//! borders, its alignment, flex and grid, and the size a replaced element has of its own.

use taffy::style_helpers::{TaffyAuto, auto, length, percent, zero};
use taffy::{
    AlignContent, AlignContentKeyword, AlignItems, AlignItemsKeyword, AlignmentSafety, BoxSizing,
    Clear, Dimension, FlexDirection, FlexWrap, Float, LengthPercentage, LengthPercentageAuto,
    Overflow, Point, Rect, Size,
};
use verve_dom::{NodeId, Snapshot};

use super::{
    CalcSizeBox, Clip, Display, Follow, IntrinsicLimits, IntrinsicSize, MARGIN_SIDES,
    PADDING_SIDES, Position, ReadContext, Reader, VerticalPadding, WRITING_CIS_AUTO_H,
    WRITING_CIS_AUTO_W, WRITING_CIS_SKIP_H, WRITING_CIS_SKIP_W, WRITING_CONTENT_HIDDEN,
    WRITING_SUBGRID_OWN_COL_GAP, WRITING_SUBGRID_OWN_ROW_GAP, floats_right, logical_side,
    overflow::overflow_pair, parse_fit_content_dim, parse_intrinsic_size,
};
use crate::grid::{self, Raw};
use crate::layout_tree::Natural;
use crate::props_anchor::{MultiCol, intrinsic_svg, lay_out_as_columns, read_multicol};
use crate::replaced::{self, Replaced};
use crate::value::{Dim, DimVal, Units, call_arguments, number, pixels};

pub(super) fn read_layout_style(
    reader: &mut Reader,
    context: &ReadContext,
    border: [f32; 4],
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
    let node = reader.node;
    let mut style = taffy::Style::default();
    let wm = writing_mode_of(reader.snapshot, node);
    style.border = Rect {
        top: length(border[0]),
        right: length(border[1]),
        bottom: length(border[2]),
        left: length(border[3]),
    };
    style.writing_mode = wm;
    reader.writing_mode = wm;
    let (aspect_has_auto, css_aspect) = reader
        .text("aspect-ratio")
        .map_or((false, None), parse_aspect_ratio);
    box_model(reader, &mut style, display, position, float);
    let css_w_definite = style.size.width != Dimension::AUTO;
    let css_h_definite = style.size.height != Dimension::AUTO;
    let [css_w_any, css_h_any] = specified_axes(reader, css_w_definite, css_h_definite);
    item_alignment(reader, context, node, &mut style, display, position, wm);
    flex(reader, &mut style, display, wm);
    let subgrid = if matches!(display, Display::Grid | Display::InlineGrid) {
        grid_container(reader, &mut style, wm.is_vertical());
        let cols_sub = grid::is_subgrid(reader.text_or("grid-template-columns", "none"));
        let rows_sub = grid::is_subgrid(reader.text_or("grid-template-rows", "none"));
        if wm.is_vertical() {
            [rows_sub, cols_sub]
        } else {
            [cols_sub, rows_sub]
        }
    } else {
        [false; 2]
    };
    let multicol = read_multicol(|k| reader.text(k), &reader.units, display, reader.color);
    if let Some(multicol) = multicol {
        lay_out_as_columns(multicol, &mut style);
    }
    let picture = replaced::read_picture(context.snapshot, node, tag, &reader.units);
    let natural = picture
        .as_ref()
        .filter(|_| matches!(tag, Some("img" | "video")))
        .map(|p| p.natural);
    let mut follow = intrinsic(
        reader,
        tag,
        natural,
        wm.is_vertical(),
        aspect_has_auto,
        css_aspect,
        css_w_any,
        css_h_any,
        context.blockify && !position.is_out_of_flow(),
        &mut style,
    );
    // Of a picture with a ratio, the keywords for the width of its content say what `auto` does.
    if matches!(follow, Follow::Measured(_))
        && reader.intrinsic_width != Some(IntrinsicSize::Stretch)
    {
        reader.intrinsic_width = None;
    }
    apply_contain_intrinsic_size(
        reader,
        context,
        tag,
        display,
        position,
        float,
        wm.is_vertical(),
        multicol,
        css_w_definite,
        css_h_definite,
        &mut style,
        &mut follow,
    );
    finish_layout_style(reader, context, &mut style);
    (style, subgrid, multicol, picture, follow)
}

fn specified_axes(reader: &Reader, css_w_definite: bool, css_h_definite: bool) -> [bool; 2] {
    let css_w_stretch = reader.intrinsic_width == Some(IntrinsicSize::Stretch);
    let css_h_stretch = reader
        .intrinsic_limits
        .as_ref()
        .is_some_and(|l| l.stretch_height);
    let css_w_any = css_w_definite
        || css_w_stretch
        || reader.calc_size.as_ref().is_some_and(|c| c.width.is_some());
    let css_h_any = css_h_definite
        || css_h_stretch
        || reader
            .calc_size
            .as_ref()
            .is_some_and(|c| c.height.is_some());
    [css_w_any, css_h_any]
}
fn finish_layout_style(reader: &mut Reader, context: &ReadContext, style: &mut taffy::Style) {
    let node = reader.node;
    let wm = style.writing_mode;
    // 横排 XML 和怪异模式下的根盒按内容确定高度，标准 HTML 子文档沿用视口高度。
    let dom = &context.snapshot.dom;
    if style.size.height == Dimension::AUTO
        && dom.is_iframe_document_root(node)
        && (wm.is_vertical()
            || dom
                .parent(node)
                .is_some_and(|doc| dom.is_html_document(doc) && !dom.is_in_quirks_mode(doc)))
    {
        style.size.height = percent(1.);
    }
    if context.grid.is_grid() {
        grid_item(
            reader,
            context.parent_areas,
            context.grid.is_vertical(),
            style,
        );
    }
}

/// How the lines and blocks of `node` run. Letters that all lie on their side stand on the
/// alphabetic baseline; upright ones share the middle of the line (CSS Writing Modes 4 §4.2).
pub(crate) fn writing_mode_of(snapshot: &Snapshot, node: NodeId) -> taffy::WritingMode {
    use taffy::WritingMode;

    let Some(mode) = snapshot.style(node, "writing-mode") else {
        return WritingMode::HorizontalTb;
    };
    let is_sideways = || {
        snapshot
            .style(node, "text-orientation")
            .is_some_and(|text| text.trim().eq_ignore_ascii_case("sideways"))
    };
    match mode.trim().to_ascii_lowercase().as_str() {
        "vertical-rl" if is_sideways() => WritingMode::SidewaysRl,
        "vertical-rl" => WritingMode::VerticalRl,
        "vertical-lr" if is_sideways() => WritingMode::TurnedLr,
        "vertical-lr" => WritingMode::VerticalLr,
        "sideways-rl" => WritingMode::SidewaysRl,
        "sideways-lr" => WritingMode::SidewaysLr,
        _ => WritingMode::HorizontalTb,
    }
}

/// Display, position, sizes, spacing and borders: the box itself.
fn box_model(
    reader: &mut Reader,
    style: &mut taffy::Style,
    display: Display,
    position: Position,
    float: bool,
) {
    let cv_contained = reader
        .text("content-visibility")
        .map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("hidden") || v.eq_ignore_ascii_case("auto"));
    let contain_bfc = cv_contained
        || reader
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
        style.float = if floats_right(reader.text_or("float", "none"), || {
            reader.container_is_rtl()
        }) {
            Float::Right
        } else {
            Float::Left
        };
    }
    style.clear = match logical_side(reader.text_or("clear", "none"), || {
        reader.container_is_rtl()
    }) {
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
    apply_insets(reader, style, position);
    sizes(reader, style);
    spacing(reader, style);
    if position.is_out_of_flow() {
        normalize_out_of_flow_margins(style);
    }
}

fn apply_insets(reader: &mut Reader, style: &mut taffy::Style, position: Position) {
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

pub(crate) fn taffy_overflow(clip: Clip) -> Overflow {
    match clip {
        Clip::Visible => Overflow::Visible,
        Clip::Cut => Overflow::Clip,
        Clip::Hidden => Overflow::Hidden,
        Clip::Scroll | Clip::Auto => Overflow::Scroll,
    }
}

fn read_calc_size_dim(
    reader: &mut Reader,
    prop: &str,
    slot: impl FnOnce(&mut super::CalcSizeBox) -> &mut Option<verve_dom::css::CalcSize>,
) -> Option<Dimension> {
    let text = reader.text(prop)?;
    if !verve_dom::css::has_calc_size(text) {
        return None;
    }
    let cs = verve_dom::css::parse_calc_size(prop, text)?;
    if let Some(px) = cs.static_px() {
        return Some(length(px as f32));
    }
    *slot(reader.calc_size.get_or_insert_with(Default::default)) = Some(cs);
    Some(auto())
}

/// Where a limit's keyword goes, and the argument of its `fit-content()` if that is kept.
type LimitSlots<'a> = (&'a mut Option<IntrinsicSize>, Option<&'a mut Option<Dim>>);

/// A `min-*` or `max-*` `property`. One that is of the content is `auto` until the content has
/// been measured (`crate::sizing`): its keyword goes into the `keyword` slot, with the argument of
/// a `fit-content()`, which on the block axis comes to the content's size whatever it is.
fn limit(
    reader: &mut Reader,
    property: &str,
    calc_size: fn(&mut CalcSizeBox) -> &mut Option<verve_dom::css::CalcSize>,
    keyword: fn(&mut IntrinsicLimits) -> LimitSlots<'_>,
) -> Dimension {
    if let Some(dimension) = read_calc_size_dim(reader, property, calc_size) {
        return dimension;
    }
    let kind = reader.text(property).and_then(parse_intrinsic_size);
    let fit_arg = reader
        .text(property)
        .and_then(|text| parse_fit_content_dim(text, &reader.units));
    let Some(kind) = kind.or_else(|| fit_arg.map(|_| IntrinsicSize::Fit)) else {
        let dim = reader.dim(property);
        return reader.dimension_of(dim);
    };
    let limits = reader.intrinsic_limits.get_or_insert_with(Default::default);
    let (slot, argument) = keyword(limits);
    *slot = Some(kind);
    if let Some(argument) = argument {
        *argument = fit_arg;
    }
    auto()
}

fn sizes(reader: &mut Reader, style: &mut taffy::Style) {
    let width = if let Some(d) = read_calc_size_dim(reader, "width", |c| &mut c.width) {
        d
    } else if let Some(kind) = reader.text("width").and_then(parse_intrinsic_size) {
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
    let height = if let Some(d) = read_calc_size_dim(reader, "height", |c| &mut c.height) {
        d
    } else if let Some(kind) = reader.text("height").and_then(parse_intrinsic_size) {
        if kind == IntrinsicSize::Stretch {
            reader
                .intrinsic_limits
                .get_or_insert_with(Default::default)
                .stretch_height = true;
        } else {
            reader.intrinsic_height = Some(kind);
        }
        auto()
    } else if reader
        .text("height")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
        reader.intrinsic_height = Some(IntrinsicSize::Fit);
        auto()
    } else {
        let dim = reader.dim("height");
        reader.dimension_of(dim)
    };
    let min_w = limit(
        reader,
        "min-width",
        |c| &mut c.min_width,
        |limits| (&mut limits.min_width, Some(&mut limits.min_fit_arg)),
    );
    let min_h = limit(
        reader,
        "min-height",
        |c| &mut c.min_height,
        |limits| (&mut limits.min_height, None),
    );
    let max_w = limit(
        reader,
        "max-width",
        |c| &mut c.max_width,
        |limits| (&mut limits.max_width, Some(&mut limits.max_fit_arg)),
    );
    let max_h = limit(
        reader,
        "max-height",
        |c| &mut c.max_height,
        |limits| (&mut limits.max_height, None),
    );
    style.size = Size { width, height };
    style.min_size = Size {
        width: min_w,
        height: min_h,
    };
    style.max_size = Size {
        width: max_w,
        height: max_h,
    };
    style.aspect_ratio = reader
        .text("aspect-ratio")
        .and_then(|t| parse_aspect_ratio(t).1);
}

/// Parses `aspect-ratio`: returns `(has_auto, ratio)` for `auto`, `16 / 9`, `1.5`,
/// `auto 4 / 3`, or `4 / 3 auto`.
fn parse_aspect_ratio(text: &str) -> (bool, Option<f32>) {
    let trimmed = text.trim();
    let mut has_auto = false;
    let rest = if let Some(after) = trimmed
        .strip_prefix("auto")
        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
    {
        has_auto = true;
        after.trim()
    } else if let Some(before) = trimmed
        .strip_suffix("auto")
        .filter(|r| r.is_empty() || r.ends_with(char::is_whitespace))
    {
        has_auto = true;
        before.trim()
    } else {
        trimmed
    };
    if rest.is_empty() {
        return (has_auto, None);
    }
    let (width, height) = rest.split_once('/').unwrap_or((rest, "1"));
    let ratio = number(width)
        .zip(number(height))
        .and_then(|(w, h)| (w > 0. && h > 0.).then(|| w / h));
    (has_auto, ratio)
}

fn spacing(reader: &mut Reader, style: &mut taffy::Style) {
    let mut margin = [auto::<LengthPercentageAuto>(); 4];
    let mut padding = [zero::<LengthPercentage>(); 4];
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
}

/// Whether the lines of the block container that is the containing block of an out-of-flow box go
/// down the page.
fn abspos_containing_block_is_vertical(
    context: &ReadContext,
    node: NodeId,
    position: Position,
) -> bool {
    if position != Position::Absolute {
        return false;
    }
    let mut cur = context.snapshot.dom.flat_parent(node);
    while let Some(anc) = cur {
        let st = context.snapshot.node_style(anc);
        let pos = st
            .and_then(|s| s.get("position"))
            .map_or(Position::Static, |p| Position::parse(p));
        let has_transform = st
            .and_then(|s| s.get("transform"))
            .is_some_and(|t| !t.trim().eq_ignore_ascii_case("none"));
        if pos != Position::Static || has_transform {
            let anc_display = st
                .and_then(|s| s.get("display"))
                .map_or(Display::Block, |d| Display::parse(d));
            if anc_display.is_flex_or_grid() {
                return false;
            }
            return writing_mode_of(context.snapshot, anc).is_vertical();
        }
        cur = context.snapshot.dom.flat_parent(anc);
    }
    false
}

/// What `left` and `right` are along lines that read from the right, or from the left.
fn line_sides<T>(is_rtl: bool, start: T, end: T) -> [T; 2] {
    if is_rtl { [end, start] } else { [start, end] }
}

fn item_alignment(
    reader: &Reader,
    context: &ReadContext,
    node: NodeId,
    style: &mut taffy::Style,
    display: Display,
    position: Position,
    wm: taffy::WritingMode,
) {
    let vertical_grid = matches!(display, Display::Grid | Display::InlineGrid) && wm.is_vertical();
    let is_rtl = style.direction == taffy::Direction::Rtl;
    let item_sides = |is_rtl| line_sides(is_rtl, AlignItemsKeyword::Start, AlignItemsKeyword::End);
    let is_column = matches!(display, Display::Flex | Display::InlineFlex)
        && reader
            .text_or("flex-direction", "row")
            .trim()
            .starts_with("column");
    let content_sides = if is_column && !wm.is_vertical() {
        // Neither is a side of an axis that goes down the page.
        [AlignContentKeyword::Start; 2]
    } else {
        line_sides(
            is_rtl && !is_column,
            AlignContentKeyword::Start,
            AlignContentKeyword::End,
        )
    };

    let own_items = item_sides(is_rtl);
    let logical_align_items = reader
        .text("align-items")
        .and_then(|t| item_align(t, own_items));
    let logical_justify_items = reader
        .text("justify-items")
        .and_then(|t| item_align(t, own_items));
    let logical_align_content = reader
        .text("align-content")
        .and_then(|t| content_align(t, content_sides));
    let logical_justify_content = reader
        .text("justify-content")
        .and_then(|t| content_align(t, content_sides));

    if vertical_grid {
        // Vertical grid: CSS inline axis (`justify-*`) maps to physical Y (`align_*`),
        // CSS block axis (`align-*`) maps to physical X (`justify_*`).
        style.align_items = logical_justify_items;
        style.justify_items = logical_align_items;
        style.align_content = logical_justify_content;
        style.justify_content = logical_align_content;
    } else {
        style.align_items = logical_align_items;
        style.justify_items = logical_justify_items;
        style.align_content = logical_align_content;
        style.justify_content = logical_justify_content;
    }

    // In a box whose lines go down the page `align-self` is for the axis across it, and
    // `justify-self` for the one down it.
    let transpose_self = if position.is_out_of_flow() && !context.grid.is_grid() {
        abspos_containing_block_is_vertical(context, node, position)
    } else {
        context.grid.is_vertical()
    };
    let logical_align_self = reader.text("align-self").and_then(|text| {
        // Flex 的 auto 取父容器的对齐，显式 normal 则使用 stretch 的静态位置。
        if context.blockify && !context.grid.is_grid() && text.trim() == "normal" {
            return Some(AlignItems::STRETCH);
        }
        if matches!(text.split_whitespace().last(), Some("left" | "right")) {
            return None;
        }
        item_align(text, own_items)
    });
    let logical_justify_self = reader.text("justify-self").and_then(|t| {
        let names_side = t.contains("left") || t.contains("right");
        item_align(t, item_sides(names_side && reader.container_is_rtl()))
    });
    if transpose_self {
        style.justify_self = logical_align_self;
        style.align_self = logical_justify_self;
    } else {
        style.align_self = logical_align_self;
        style.justify_self = logical_justify_self;
    }

    special_content_alignment(reader, node, style, display);
}
fn special_content_alignment(
    reader: &Reader,
    node: NodeId,
    style: &mut taffy::Style,
    display: Display,
) {
    // A button has what it holds in the middle, whatever its `align-content`: Chromium's sheet
    // says so in a property of its own.
    let element = reader.snapshot.dom.get(node);
    // 默认的 inline-block 按钮作为 flex 或 grid 子项时会块化为 flow-root。
    if matches!(
        display,
        Display::Block | Display::InlineBlock | Display::FlowRoot
    ) && element.is_some_and(|element| element.tag() == Some("button"))
    {
        style.align_content = Some(AlignContent::CENTER);
    }

    // `align-content: baseline` is what `vertical-align: baseline` is to a cell.
    let is_normal = reader
        .text("align-content")
        .is_none_or(|text| matches!(text.trim(), "normal" | "stretch"));
    if display == Display::TableCell && style.align_content.is_none() && is_normal {
        style.align_content = match reader.text("vertical-align").map(str::trim) {
            Some("top") => Some(AlignContent::START),
            Some("middle") => Some(AlignContent::CENTER),
            Some("bottom") => Some(AlignContent::END),
            _ => None,
        };
    }
}

/// Reads the value of an `align-*` or `justify-*` property for items. `left` and `right` are the
/// `sides`.
fn item_align(text: &str, sides: [AlignItemsKeyword; 2]) -> Option<AlignItems> {
    let mut words = text.split_whitespace();
    let first = words.next()?;
    let second = words.next();
    if words.next().is_some() {
        return None;
    }
    let map_kw = |kw: &str| match kw {
        "start" => Some(AlignItemsKeyword::Start),
        "left" => Some(sides[0]),
        "right" => Some(sides[1]),
        "end" => Some(AlignItemsKeyword::End),
        "flex-start" => Some(AlignItemsKeyword::FlexStart),
        "flex-end" => Some(AlignItemsKeyword::FlexEnd),
        "self-start" => Some(AlignItemsKeyword::SelfStart),
        "self-end" => Some(AlignItemsKeyword::SelfEnd),
        "center" => Some(AlignItemsKeyword::Center),
        _ => None,
    };
    if let Some(second) = second {
        // `<baseline-position> = [ first | last ]? && baseline` (no safe/unsafe allowed).
        if (first == "first" && second == "baseline") || (first == "baseline" && second == "first")
        {
            return Some(AlignItems::BASELINE);
        }
        if (first == "last" && second == "baseline") || (first == "baseline" && second == "last") {
            return Some(AlignItems::LAST_BASELINE);
        }
        let safety = match first {
            "safe" => AlignmentSafety::Safe,
            "unsafe" => AlignmentSafety::Forced,
            "legacy" => AlignmentSafety::Unsafe,
            _ => return None,
        };
        let keyword = match second {
            "stretch" if first == "unsafe" => AlignItemsKeyword::Stretch,
            other => map_kw(other)?,
        };
        return Some(AlignItems { keyword, safety });
    }
    let keyword = match first {
        "baseline" => AlignItemsKeyword::Baseline,
        "stretch" => AlignItemsKeyword::Stretch,
        other => map_kw(other)?,
    };
    Some(AlignItems {
        keyword,
        safety: AlignmentSafety::Unsafe,
    })
}

/// The same for the content of a container.
fn content_align(text: &str, sides: [AlignContentKeyword; 2]) -> Option<AlignContent> {
    let mut words = text.split_whitespace();
    let mut word = words.next()?;
    let safety = match word {
        "safe" => {
            word = words.next()?;
            AlignmentSafety::Safe
        }
        "unsafe" => {
            word = words.next()?;
            AlignmentSafety::Unsafe
        }
        _ => AlignmentSafety::Unsafe,
    };
    if words.next().is_some() {
        return None;
    }
    let keyword = match word {
        "start" => AlignContentKeyword::Start,
        "left" => sides[0],
        "right" => sides[1],
        "end" => AlignContentKeyword::End,
        "flex-start" => AlignContentKeyword::FlexStart,
        "flex-end" => AlignContentKeyword::FlexEnd,
        "center" => AlignContentKeyword::Center,
        "stretch" => {
            if safety == AlignmentSafety::Safe {
                return None;
            }
            AlignContentKeyword::Stretch
        }
        "space-between" => {
            if safety == AlignmentSafety::Safe {
                return None;
            }
            AlignContentKeyword::SpaceBetween
        }
        "space-around" => {
            if safety == AlignmentSafety::Safe {
                return None;
            }
            AlignContentKeyword::SpaceAround
        }
        "space-evenly" => {
            if safety == AlignmentSafety::Safe {
                return None;
            }
            AlignContentKeyword::SpaceEvenly
        }
        _ => return None,
    };
    Some(AlignContent { keyword, safety })
}

fn flex(reader: &mut Reader, style: &mut taffy::Style, display: Display, wm: taffy::WritingMode) {
    let raw_dir = reader.text_or("flex-direction", "row").trim();
    let raw_wrap = reader.text_or("flex-wrap", "nowrap").trim();
    if matches!(display, Display::Flex | Display::InlineFlex) && wm.is_vertical() {
        let rtl = style.direction == taffy::Direction::Rtl;
        let inline_neg = rtl ^ matches!(wm, taffy::WritingMode::SidewaysLr);
        let block_neg = wm.is_block_rtl();
        let is_logical_row = matches!(raw_dir, "row" | "row-reverse");
        let is_logical_rev = matches!(raw_dir, "row-reverse" | "column-reverse");
        if is_logical_row {
            // Main axis is vertical (`inline`), cross axis is horizontal (`block`).
            style.flex_direction = if is_logical_rev ^ inline_neg {
                FlexDirection::ColumnReverse
            } else {
                FlexDirection::Column
            };
            style.flex_wrap = match raw_wrap {
                "wrap" => FlexWrap::Wrap,
                "wrap-reverse" => FlexWrap::WrapReverse,
                _ => FlexWrap::NoWrap,
            };
        } else {
            // Main axis is horizontal (`block`), cross axis is vertical (`inline`).
            // Taffy's `flexbox` natively reverses the vertical cross axis (`is_rtl_cross`)
            // according to `writing_mode.physical_y_direction(direction)` for `nowrap`, `wrap`,
            // and `wrap-reverse`, so pass CSS `flex-wrap` straight through without flipping.
            style.flex_direction = if is_logical_rev ^ block_neg {
                FlexDirection::RowReverse
            } else {
                FlexDirection::Row
            };
            style.flex_wrap = match raw_wrap {
                "wrap" => FlexWrap::Wrap,
                "wrap-reverse" => FlexWrap::WrapReverse,
                _ => FlexWrap::NoWrap,
            };
        }
    } else {
        style.flex_direction = match raw_dir {
            "column" => FlexDirection::Column,
            "row-reverse" => FlexDirection::RowReverse,
            "column-reverse" => FlexDirection::ColumnReverse,
            _ => FlexDirection::Row,
        };
        style.flex_wrap = match raw_wrap {
            "wrap" => FlexWrap::Wrap,
            "wrap-reverse" => FlexWrap::WrapReverse,
            _ => FlexWrap::NoWrap,
        };
    }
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
    style.flex_basis =
        if let Some(d) = read_calc_size_dim(reader, "flex-basis", |c| &mut c.flex_basis) {
            d
        } else if reader
            .text("flex-basis")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("content"))
        {
            Dimension::content()
        } else if reader.text("flex-basis").is_some_and(|t| {
            let t = t.trim();
            parse_intrinsic_size(t).is_some() || parse_fit_content_dim(t, &reader.units).is_some()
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

fn grid_container(reader: &mut Reader, style: &mut taffy::Style, is_vertical: bool) {
    let units = reader.units.clone();
    let cols_text = reader.text_or("grid-template-columns", "none").to_owned();
    let rows_text = reader.text_or("grid-template-rows", "none").to_owned();
    let auto_cols_text = reader.text_or("grid-auto-columns", "auto").to_owned();
    let auto_rows_text = reader.text_or("grid-auto-rows", "auto").to_owned();
    let mut columns =
        grid::template_with_calc(&cols_text, &units, &mut |expr| reader.alloc_calc(expr).1);
    let mut rows =
        grid::template_with_calc(&rows_text, &units, &mut |expr| reader.alloc_calc(expr).1);
    if grid::is_subgrid(&cols_text) {
        columns.names = grid::subgrid_line_names(&cols_text);
    }
    if grid::is_subgrid(&rows_text) {
        rows.names = grid::subgrid_line_names(&rows_text);
    }
    let has_explicit_gap = |prop: &str| {
        reader
            .text(prop)
            .is_some_and(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("normal"))
    };
    let own_col_gap = has_explicit_gap("column-gap");
    let own_row_gap = has_explicit_gap("row-gap");
    let (own_phys_x_gap, own_phys_y_gap) = if is_vertical {
        (own_row_gap, own_col_gap)
    } else {
        (own_col_gap, own_row_gap)
    };
    if own_phys_x_gap {
        reader.writing_flags |= WRITING_SUBGRID_OWN_COL_GAP;
    }
    if own_phys_y_gap {
        reader.writing_flags |= WRITING_SUBGRID_OWN_ROW_GAP;
    }
    let auto_cols = grid::auto_tracks_with_calc(&auto_cols_text, &units, &mut |expr| {
        reader.alloc_calc(expr).1
    });
    let auto_rows = grid::auto_tracks_with_calc(&auto_rows_text, &units, &mut |expr| {
        reader.alloc_calc(expr).1
    });
    let parsed_areas = grid::areas(reader.text_or("grid-template-areas", "none"));
    style.grid_template_areas = parsed_areas.to_taffy(is_vertical);
    let flow = reader.text_or("grid-auto-flow", "row");
    let dense = flow.contains("dense");
    let logical_col_flow = flow.contains("column");

    if is_vertical {
        // Transpose CSS inline (columns) <-> physical Y (rows) and CSS block (rows) <-> physical X (columns).
        if !rows.names.iter().all(Vec::is_empty) {
            style.grid_template_column_names = rows.names;
        }
        if !columns.names.iter().all(Vec::is_empty) {
            style.grid_template_row_names = columns.names;
        }
        style.grid_template_columns = rows.tracks;
        style.grid_template_rows = columns.tracks;
        style.grid_auto_columns = auto_rows;
        style.grid_auto_rows = auto_cols;
        std::mem::swap(&mut style.gap.width, &mut style.gap.height);
        style.grid_auto_flow = match (!logical_col_flow, dense) {
            (true, true) => taffy::GridAutoFlow::ColumnDense,
            (true, false) => taffy::GridAutoFlow::Column,
            (false, true) => taffy::GridAutoFlow::RowDense,
            (false, false) => taffy::GridAutoFlow::Row,
        };
    } else {
        if !columns.names.iter().all(Vec::is_empty) {
            style.grid_template_column_names = columns.names;
        }
        if !rows.names.iter().all(Vec::is_empty) {
            style.grid_template_row_names = rows.names;
        }
        style.grid_template_columns = columns.tracks;
        style.grid_template_rows = rows.tracks;
        style.grid_auto_columns = auto_cols;
        style.grid_auto_rows = auto_rows;
        style.grid_auto_flow = match (logical_col_flow, dense) {
            (true, true) => taffy::GridAutoFlow::ColumnDense,
            (true, false) => taffy::GridAutoFlow::Column,
            (false, true) => taffy::GridAutoFlow::RowDense,
            (false, false) => taffy::GridAutoFlow::Row,
        };
    }
}

/// A grid item's placement.
fn grid_item(
    reader: &Reader,
    areas: Option<&grid::Areas>,
    parent_is_vertical: bool,
    style: &mut taffy::Style,
) {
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
    if parent_is_vertical {
        style.grid_column = lines.row;
        style.grid_row = lines.column;
    } else {
        style.grid_row = lines.row;
        style.grid_column = lines.column;
    }
}

/// The size of a replaced element that its attributes and the web platform give it: `<canvas>`,
/// `<iframe>`, `<video>`, `<embed>`, `<object>` and `<svg>` are 300 by 150, and a picture is
/// what its `width` and `height` say. A size a style sets wins.
///
/// An `<img>` whose picture has arrived is as big as the picture, or follows its ratio from the one
/// side its attributes or its style give; before that, `width` and `height` together give the
/// size. Answers how the size follows the ratio, if it does.
#[allow(clippy::too_many_arguments)]
fn intrinsic(
    reader: &Reader,
    tag: Option<&str>,
    natural: Option<[f32; 2]>,
    vertical: bool,
    aspect_has_auto: bool,
    css_aspect: Option<f32>,
    css_wide: bool,
    css_high: bool,
    flex_or_grid_item: bool,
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
    let natural = natural_size(reader, tag, natural);
    let (default_w, default_h) = match tag {
        Some("canvas") => (None, None),
        Some("video") if natural.is_some() => (None, None),
        Some("audio") => (Some(300.), Some(54.)),
        Some("iframe" | "video" | "embed" | "object") => (Some(300.), Some(150.)),
        Some("img") => (None, None),
        _ => return Follow::Nothing,
    };
    style.item_is_replaced = true;
    if let Some([nw, nh]) = natural {
        let svg = (tag == Some("img"))
            .then(|| reader.snapshot.image_sources.get(&reader.node))
            .flatten()
            .and_then(|(url, _)| reader.snapshot.images.get(url))
            .and_then(|image| image.svg_size_and_ratio());
        let nat_ratio =
            svg.map_or_else(|| (nw > 0. && nh > 0.).then(|| nw / nh), |(_, ratio)| ratio);
        let eff_ratio = if !aspect_has_auto {
            css_aspect.or(nat_ratio)
        } else {
            nat_ratio.or(css_aspect)
        };
        let override_ratio = !aspect_has_auto && css_aspect.is_some();
        let border_box_ratio = override_ratio && style.box_sizing == BoxSizing::BorderBox;
        if !css_wide && !css_high && matches!(svg, Some((false, Some(_)))) {
            style.aspect_ratio = None;
            return Follow::Measured(Natural {
                size: None,
                ratio: eff_ratio,
                is_border_box: border_box_ratio,
            });
        }
        // 固有尺寸是测量输入，并非指定宽高；弹性分配或网格拉伸后才知道另一轴。
        if flex_or_grid_item && !(css_wide && css_high) {
            style.aspect_ratio = None;
            return Follow::Measured(Natural {
                size: Some(match (override_ratio, eff_ratio) {
                    (true, Some(ratio)) if vertical => [nh * ratio, nh],
                    (true, Some(ratio)) => [nw, nw / ratio],
                    _ => [nw, nh],
                }),
                ratio: eff_ratio,
                is_border_box: border_box_ratio,
            });
        }
        return follow_natural(
            style,
            [nw, nh],
            [css_wide, css_high],
            vertical,
            eff_ratio,
            override_ratio,
            border_box_ratio,
        );
    }
    follow_default(
        style,
        [css_wide, css_high],
        css_aspect,
        aspect_has_auto,
        default_w,
        default_h,
    )
}
fn natural_size(reader: &Reader, tag: Option<&str>, natural: Option<[f32; 2]>) -> Option<[f32; 2]> {
    let attribute = |name: &str| {
        reader
            .snapshot
            .dom
            .get(reader.node)
            .and_then(|node| node.attr(name))
            .and_then(|value| value.trim().trim_end_matches("px").parse::<f32>().ok())
            .filter(|size| size.is_finite() && *size >= 0.)
    };
    let canvas_natural = (tag == Some("canvas")).then(|| {
        [
            attribute("width").unwrap_or(300.),
            attribute("height").unwrap_or(150.),
        ]
    });
    match tag {
        Some("canvas") => canvas_natural,
        Some("img" | "video") => natural.filter(|size| size[0] > 0. && size[1] > 0.),
        _ => None,
    }
}
fn is_share(given: Dimension) -> bool {
    let raw = given.into_raw();
    raw.tag() == taffy::CompactLength::PERCENT_TAG || raw.is_calc()
}
fn follow_natural(
    style: &mut taffy::Style,
    [nw, nh]: [f32; 2],
    [css_wide, css_high]: [bool; 2],
    vertical: bool,
    eff_ratio: Option<f32>,
    override_ratio: bool,
    border_box_ratio: bool,
) -> Follow {
    let is_high_share = css_high && is_share(style.size.height);
    match (css_wide, css_high, eff_ratio) {
        (true, true, ratio) => {
            if is_share(style.size.width) || is_high_share {
                style.aspect_ratio = ratio;
            } else {
                style.aspect_ratio = None;
            }
            Follow::Nothing
        }
        (true, false, Some(r)) => {
            style.aspect_ratio = None;
            Follow::Height(r, border_box_ratio)
        }
        (false, true, Some(r)) if is_high_share => {
            style.aspect_ratio = None;
            Follow::Measured(Natural {
                size: Some(if override_ratio {
                    [nw, nw / r]
                } else {
                    [nw, nh]
                }),
                ratio: Some(r),
                is_border_box: border_box_ratio,
            })
        }
        (false, true, Some(r)) => {
            style.aspect_ratio = None;
            Follow::Width(r, border_box_ratio)
        }
        (true, false, None) => {
            style.size.height = length(nh);
            style.aspect_ratio = None;
            Follow::Nothing
        }
        (false, true, None) => {
            style.size.width = length(nw);
            style.aspect_ratio = None;
            Follow::Nothing
        }
        (false, false, Some(r)) => {
            let base = if override_ratio {
                if vertical { [nh * r, nh] } else { [nw, nw / r] }
            } else {
                [nw, nh]
            };
            style.size.width = length(base[0]);
            style.size.height = length(base[1]);
            style.aspect_ratio = None;
            if base[0] > 0. && base[1] > 0. {
                Follow::Natural(base, border_box_ratio)
            } else {
                Follow::Nothing
            }
        }
        (false, false, None) => {
            style.size.width = length(nw);
            style.size.height = length(nh);
            style.aspect_ratio = None;
            Follow::Nothing
        }
    }
}
fn follow_default(
    style: &mut taffy::Style,
    [css_wide, css_high]: [bool; 2],
    css_aspect: Option<f32>,
    aspect_has_auto: bool,
    default_w: Option<f32>,
    default_h: Option<f32>,
) -> Follow {
    let is_high_share = css_high && is_share(style.size.height);
    let has_ratio_override = css_aspect.is_some();
    let border_box_ratio =
        !aspect_has_auto && css_aspect.is_some() && style.box_sizing == BoxSizing::BorderBox;
    if is_high_share {
        style.aspect_ratio = None;
        let wide = default_w.unwrap_or(0.);
        let high = css_aspect.map_or(default_h.unwrap_or(0.), |ratio| wide / ratio);
        return Follow::Measured(Natural {
            size: Some([wide, high]),
            ratio: css_aspect,
            is_border_box: border_box_ratio,
        });
    }
    if !css_wide && !(css_high && has_ratio_override) {
        style.size.width = default_w.map_or(Dimension::AUTO, length);
    }
    if !css_high && !(css_wide && has_ratio_override) {
        style.size.height = default_h.map_or(Dimension::AUTO, length);
    }
    if let Some(r) = css_aspect {
        match (
            style.size.width != Dimension::AUTO,
            style.size.height != Dimension::AUTO,
        ) {
            (true, false) => {
                style.aspect_ratio = None;
                return Follow::Height(r, border_box_ratio);
            }
            (false, true) => {
                style.aspect_ratio = None;
                return Follow::Width(r, border_box_ratio);
            }
            // Nothing is left for the ratio to say.
            (true, true) => style.aspect_ratio = None,
            (false, false) => {}
        }
    }
    Follow::Nothing
}

/// Parses `contain-intrinsic-width` / `contain-intrinsic-height` into `(has_auto, explicit_px)`.
fn parse_contain_intrinsic(raw: Option<&str>, units: &Units) -> (bool, Option<f32>) {
    let Some(raw) = raw else {
        return (false, None);
    };
    let trimmed = raw.trim();
    let (has_auto, len_part) = if let Some(rest) = trimmed
        .strip_prefix("auto")
        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
    {
        (true, rest.trim())
    } else {
        (false, trimmed)
    };
    if len_part.is_empty() || len_part.eq_ignore_ascii_case("none") {
        return (has_auto, None);
    }
    (has_auto, pixels(len_part, units).map(|px| px.max(0.)))
}

/// Applies CSS Sizing 4 `contain-intrinsic-size` when `contain: size | strict | inline-size`
/// or `content-visibility: hidden` establishes size containment on either physical axis.
#[allow(clippy::too_many_arguments)]
fn apply_contain_intrinsic_size(
    reader: &mut Reader,
    context: &ReadContext,
    tag: Option<&str>,
    display: Display,
    position: Position,
    float: bool,
    vertical: bool,
    multicol: Option<MultiCol>,
    css_w_definite: bool,
    css_h_definite: bool,
    style: &mut taffy::Style,
    follow: &mut Follow,
) {
    let Some(([contain_w, contain_h], effective)) = containment(reader, context, vertical) else {
        return;
    };
    let (cis_w_opt, cis_h_opt) = contained_sizes(style, multicol, tag, effective);
    if style.item_is_replaced {
        if matches!(*follow, Follow::SvgAuto(_)) {
            if !css_w_definite {
                style.size.width = length(300.);
            }
            if !css_h_definite {
                style.size.height = length(150.);
            }
        }
        *follow = Follow::Nothing;
    }
    let intrinsic_non_stretch_w = reader
        .intrinsic_width
        .is_some_and(|k| k != IntrinsicSize::Stretch);
    let shrink_w = style.item_is_replaced
        || vertical
        || float
        || context.blockify
        || intrinsic_non_stretch_w
        || matches!(
            display,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::Table
        )
        || (position.is_out_of_flow()
            && (style.inset.left.is_auto() || style.inset.right.is_auto()));
    if contain_w
        && !css_w_definite
        && reader.intrinsic_width != Some(IntrinsicSize::Stretch)
        && shrink_w
        && let Some(w) = cis_w_opt
    {
        style.size.width = length(w);
        reader.intrinsic_width = None;
    }
    let stretch_h = reader
        .intrinsic_limits
        .as_ref()
        .is_some_and(|l| l.stretch_height);
    let inset_stretched_h = !style.item_is_replaced
        && position.is_out_of_flow()
        && !style.inset.top.is_auto()
        && !style.inset.bottom.is_auto();
    if contain_h
        && !css_h_definite
        && !stretch_h
        && !inset_stretched_h
        && let Some(h) = cis_h_opt
    {
        style.size.height = length(h);
        reader.intrinsic_height = None;
    }
}

fn containment(
    reader: &mut Reader,
    context: &ReadContext,
    vertical: bool,
) -> Option<([bool; 2], [Option<f32>; 2])> {
    let (auto_w, explicit_w) =
        parse_contain_intrinsic(reader.text("contain-intrinsic-width"), &reader.units);
    let (auto_h, explicit_h) =
        parse_contain_intrinsic(reader.text("contain-intrinsic-height"), &reader.units);
    if auto_w {
        reader.writing_flags |= WRITING_CIS_AUTO_W;
    }
    if auto_h {
        reader.writing_flags |= WRITING_CIS_AUTO_H;
    }
    let cv_hidden = reader
        .text("content-visibility")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("hidden"));
    if cv_hidden {
        reader.writing_flags |= WRITING_CONTENT_HIDDEN;
    }
    let mut has_size = cv_hidden;
    let mut has_inline_size = false;
    if let Some(contain) = reader.text("contain") {
        for tok in contain.split_whitespace() {
            if tok.eq_ignore_ascii_case("size") || tok.eq_ignore_ascii_case("strict") {
                has_size = true;
            } else if tok.eq_ignore_ascii_case("inline-size") {
                has_inline_size = true;
            }
        }
    }
    let contain_w = has_size || (has_inline_size && !vertical);
    let contain_h = has_size || (has_inline_size && vertical);
    if contain_w {
        reader.writing_flags |= WRITING_CIS_SKIP_W;
    }
    if contain_h {
        reader.writing_flags |= WRITING_CIS_SKIP_H;
    }
    if !contain_w && !contain_h {
        return None;
    }
    let remembered = context
        .remembered
        .and_then(|map| map.get(&reader.node).copied());
    let (rem_w, rem_h) = match remembered {
        Some([inline_s, block_s]) => {
            if vertical {
                (Some(block_s), Some(inline_s))
            } else {
                (Some(inline_s), Some(block_s))
            }
        }
        None => (None, None),
    };
    let eff_w = if auto_w {
        rem_w.or(explicit_w)
    } else {
        explicit_w
    };
    let eff_h = if auto_h {
        rem_h.or(explicit_h)
    } else {
        explicit_h
    };

    Some(([contain_w, contain_h], [eff_w, eff_h]))
}
fn contained_sizes(
    style: &taffy::Style,
    multicol: Option<MultiCol>,
    tag: Option<&str>,
    [eff_w, eff_h]: [Option<f32>; 2],
) -> (Option<f32>, Option<f32>) {
    let border_box = style.box_sizing == BoxSizing::BorderBox;
    let extra =
        |a: LengthPercentage, b: LengthPercentage, c: LengthPercentage, d: LengthPercentage| {
            if !border_box {
                return 0.;
            }
            let px = |lp: LengthPercentage| {
                let raw = lp.into_raw();
                if raw.tag() == taffy::CompactLength::LENGTH_TAG {
                    raw.value()
                } else {
                    0.
                }
            };
            px(a) + px(b) + px(c) + px(d)
        };
    let extra_w = extra(
        style.border.left,
        style.border.right,
        style.padding.left,
        style.padding.right,
    );
    let extra_h = extra(
        style.border.top,
        style.border.bottom,
        style.padding.top,
        style.padding.bottom,
    );
    // Multi-column containers with explicit `column-count` and `column-width` retain their
    // column-derived intrinsic inline size when `contain-intrinsic-width` is `none`.
    let multicol_w = multicol.and_then(|mc| {
        let (n, w) = (mc.count?, mc.width?);
        let n = f32::from(n);
        Some(n * w + (n - 1.).max(0.) * mc.gap)
    });
    let is_form_control = matches!(tag, Some("select" | "input" | "textarea" | "button"));
    let cis_w_opt = match eff_w {
        Some(px) => Some(px + extra_w),
        None if is_form_control => None,
        None => Some(multicol_w.unwrap_or(0.) + extra_w),
    };
    let cis_h_opt = match eff_h {
        Some(px) => Some(px + extra_h),
        None if is_form_control => None,
        None => Some(extra_h),
    };
    (cis_w_opt, cis_h_opt)
}
