//! The `taffy::Style` a box is laid out with: its display, position, sizes, spacing and
//! borders, its alignment, flex and grid, and the size a replaced element has of its own.

use taffy::style_helpers::{TaffyAuto, auto, length, percent, zero};
use taffy::{
    AlignContent, AlignContentKeyword, AlignItems, AlignItemsKeyword, AlignmentSafety, BoxSizing,
    Clear, Dimension, FlexDirection, FlexWrap, Float, LengthPercentage, LengthPercentageAuto,
    Overflow, Point, Rect, Size,
};
use verve_dom::NodeId;

use super::{
    Clip, Display, Follow, IntrinsicSize, MARGIN_SIDES, PADDING_SIDES, Position, ReadContext,
    Reader, VerticalPadding, WRITING_CIS_AUTO_H, WRITING_CIS_AUTO_W, WRITING_CIS_SKIP_H,
    WRITING_CIS_SKIP_W, WRITING_FLEX_CROSS_FLIP, WRITING_VERTICAL, WRITING_VERTICAL_RL,
    floats_right, logical_side, overflow_pair, parse_fit_content_dim, parse_intrinsic_size,
};
use crate::grid::{self, Raw};
use crate::props_anchor::{MultiCol, apply_flow_modes, intrinsic_svg, read_multicol};
use crate::replaced::{self, Replaced};
use crate::value::{DimVal, Units, call_arguments, number, pixels};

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
    let wm = parse_writing_mode(reader.text("writing-mode"));
    style.writing_mode = wm.into_taffy();
    if wm.is_vertical() {
        reader.writing_flags |= WRITING_VERTICAL;
    }
    if wm.is_block_rtl() {
        reader.writing_flags |= WRITING_VERTICAL_RL;
    }
    let (aspect_has_auto, css_aspect) = reader
        .text("aspect-ratio")
        .map_or((false, None), parse_aspect_ratio);
    box_model(reader, &mut style, display, position, float);
    let css_w_definite = style.size.width != Dimension::AUTO;
    let css_h_definite = style.size.height != Dimension::AUTO;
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
    apply_flow_modes(|k| reader.text(k), display, multicol, &mut style);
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
        &mut style,
    );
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
    if context.snapshot.dom.is_iframe_document_root(node) && style.size.height == Dimension::AUTO {
        style.size.height = percent(1.);
    }
    if context.grid.is_grid() {
        grid_item(
            reader,
            context.parent_areas,
            context.grid.is_vertical(),
            &mut style,
        );
    }
    (style, subgrid, multicol, picture, follow)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritingModeKind {
    HorizontalTb,
    VerticalRl,
    VerticalLr,
    SidewaysLr,
}

impl WritingModeKind {
    #[inline]
    fn is_vertical(self) -> bool {
        !matches!(self, Self::HorizontalTb)
    }

    #[inline]
    fn is_block_rtl(self) -> bool {
        matches!(self, Self::VerticalRl)
    }

    #[inline]
    fn into_taffy(self) -> taffy::WritingMode {
        match self {
            Self::HorizontalTb => taffy::WritingMode::HorizontalTb,
            Self::VerticalRl => taffy::WritingMode::VerticalRl,
            Self::VerticalLr => taffy::WritingMode::VerticalLr,
            Self::SidewaysLr => taffy::WritingMode::SidewaysLr,
        }
    }
}

fn parse_writing_mode(raw: Option<&str>) -> WritingModeKind {
    let Some(raw) = raw else {
        return WritingModeKind::HorizontalTb;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "vertical-rl" | "sideways-rl" => WritingModeKind::VerticalRl,
        "vertical-lr" => WritingModeKind::VerticalLr,
        "sideways-lr" => WritingModeKind::SidewaysLr,
        _ => WritingModeKind::HorizontalTb,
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
    let min_w = if let Some(d) = read_calc_size_dim(reader, "min-width", |c| &mut c.min_width) {
        d
    } else if let Some(kind) = reader.text("min-width").and_then(parse_intrinsic_size) {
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
    let min_h = if let Some(d) = read_calc_size_dim(reader, "min-height", |c| &mut c.min_height) {
        d
    } else if let Some(kind) = reader.text("min-height").and_then(parse_intrinsic_size) {
        if kind == IntrinsicSize::Stretch {
            reader
                .intrinsic_limits
                .get_or_insert_with(Default::default)
                .stretch_min_height = true;
        }
        auto()
    } else if reader
        .text("min-height")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
        auto()
    } else {
        let dim = reader.dim("min-height");
        reader.dimension_of(dim)
    };
    let max_w = if let Some(d) = read_calc_size_dim(reader, "max-width", |c| &mut c.max_width) {
        d
    } else if let Some(kind) = reader.text("max-width").and_then(parse_intrinsic_size) {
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
    let max_h = if let Some(d) = read_calc_size_dim(reader, "max-height", |c| &mut c.max_height) {
        d
    } else if let Some(kind) = reader.text("max-height").and_then(parse_intrinsic_size) {
        if kind == IntrinsicSize::Stretch {
            reader
                .intrinsic_limits
                .get_or_insert_with(Default::default)
                .stretch_max_height = true;
        }
        auto()
    } else if reader
        .text("max-height")
        .and_then(|t| parse_fit_content_dim(t, &reader.units))
        .is_some()
    {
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

/// Whether the containing block of an out-of-flow box has a vertical writing mode.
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
            if matches!(
                anc_display,
                Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
            ) {
                return false;
            }
            return parse_writing_mode(st.and_then(|s| s.get("writing-mode")).map(String::as_str))
                .is_vertical();
        }
        cur = context.snapshot.dom.flat_parent(anc);
    }
    false
}

/// `align-*` and `justify-*`.
fn item_alignment(
    reader: &Reader,
    context: &ReadContext,
    node: NodeId,
    style: &mut taffy::Style,
    display: Display,
    position: Position,
    wm: WritingModeKind,
) {
    let vertical_grid = matches!(display, Display::Grid | Display::InlineGrid) && wm.is_vertical();
    let parent_vertical_grid = context.grid.is_vertical();
    let parent_vertical_abspos =
        position.is_out_of_flow() && abspos_containing_block_is_vertical(context, node, position);

    let logical_align_items = reader
        .text("align-items")
        .and_then(|t| item_align(t, false));
    let logical_justify_items = reader
        .text("justify-items")
        .and_then(|t| item_align(t, vertical_grid));
    let logical_align_content = reader
        .text("align-content")
        .and_then(|t| content_align(t, false));
    let logical_justify_content = reader
        .text("justify-content")
        .and_then(|t| content_align(t, vertical_grid));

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

    let transpose_self = parent_vertical_grid || parent_vertical_abspos;
    let logical_align_self = reader.text("align-self").and_then(|t| item_align(t, false));
    let logical_justify_self = reader
        .text("justify-self")
        .and_then(|t| item_align(t, transpose_self));
    if transpose_self {
        // In a vertical containing block / grid, block-axis `align-self` governs physical width (`X`)
        // while inline-axis `justify-self` governs physical height (`Y`).
        style.justify_self = logical_align_self;
        style.align_self = logical_justify_self;
    } else {
        style.align_self = logical_align_self;
        style.justify_self = logical_justify_self;
    }

    if display == Display::TableCell && style.align_content.is_none() {
        style.align_content = match reader.text("vertical-align").map(str::trim) {
            Some("top") => Some(AlignContent::START),
            Some("middle") => Some(AlignContent::CENTER),
            Some("bottom") => Some(AlignContent::END),
            _ => None,
        };
    }
}

fn item_align(text: &str, collapse_left_right_to_start: bool) -> Option<AlignItems> {
    let mut words = text.split_whitespace();
    let first = words.next()?;
    let second = words.next();
    if words.next().is_some() {
        return None;
    }
    let map_kw = |kw: &str| match kw {
        "start" | "left" => Some(AlignItemsKeyword::Start),
        "right" => Some(if collapse_left_right_to_start {
            AlignItemsKeyword::Start
        } else {
            AlignItemsKeyword::End
        }),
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
            "unsafe" | "legacy" => AlignmentSafety::Unsafe,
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

fn content_align(text: &str, collapse_left_right_to_start: bool) -> Option<AlignContent> {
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
        "start" | "left" => AlignContentKeyword::Start,
        "right" => {
            if collapse_left_right_to_start {
                AlignContentKeyword::Start
            } else {
                AlignContentKeyword::End
            }
        }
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

fn flip_align_items(align: AlignItems) -> AlignItems {
    match align {
        AlignItems::FLEX_START => AlignItems::FLEX_END,
        AlignItems::FLEX_END => AlignItems::FLEX_START,
        AlignItems::START => AlignItems::END,
        AlignItems::END => AlignItems::START,
        other => other,
    }
}

fn flip_align_content(align: AlignContent) -> AlignContent {
    match align {
        AlignContent::FLEX_START => AlignContent::FLEX_END,
        AlignContent::FLEX_END => AlignContent::FLEX_START,
        AlignContent::START => AlignContent::END,
        AlignContent::END => AlignContent::START,
        other => other,
    }
}

fn flex(reader: &mut Reader, style: &mut taffy::Style, display: Display, wm: WritingModeKind) {
    let raw_dir = reader.text_or("flex-direction", "row").trim();
    let raw_wrap = reader.text_or("flex-wrap", "nowrap").trim();
    if matches!(display, Display::Flex | Display::InlineFlex) && wm.is_vertical() {
        let rtl = style.direction == taffy::Direction::Rtl;
        let inline_neg = rtl ^ matches!(wm, WritingModeKind::SidewaysLr);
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
            style.direction = if block_neg {
                taffy::Direction::Rtl
            } else {
                taffy::Direction::Ltr
            };
            style.flex_wrap = match raw_wrap {
                "wrap" => FlexWrap::Wrap,
                "wrap-reverse" => FlexWrap::WrapReverse,
                _ => FlexWrap::NoWrap,
            };
        } else {
            // Main axis is horizontal (`block`), cross axis is vertical (`inline`).
            style.flex_direction = if is_logical_rev ^ block_neg {
                FlexDirection::RowReverse
            } else {
                FlexDirection::Row
            };
            style.direction = taffy::Direction::Ltr;
            style.flex_wrap = match raw_wrap {
                "wrap" => {
                    if inline_neg {
                        FlexWrap::WrapReverse
                    } else {
                        FlexWrap::Wrap
                    }
                }
                "wrap-reverse" => {
                    if inline_neg {
                        FlexWrap::Wrap
                    } else {
                        FlexWrap::WrapReverse
                    }
                }
                _ => {
                    if inline_neg {
                        reader.writing_flags |= WRITING_FLEX_CROSS_FLIP;
                        style.align_items = style.align_items.map(flip_align_items);
                        style.align_content = style.align_content.map(flip_align_content);
                    }
                    FlexWrap::NoWrap
                }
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
        } else if reader.text("flex-basis").is_some_and(|t| {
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

fn grid_container(reader: &mut Reader, style: &mut taffy::Style, is_vertical: bool) {
    let units = reader.units.clone();
    let cols_text = reader.text_or("grid-template-columns", "none").to_owned();
    let rows_text = reader.text_or("grid-template-rows", "none").to_owned();
    let auto_cols_text = reader.text_or("grid-auto-columns", "auto").to_owned();
    let auto_rows_text = reader.text_or("grid-auto-rows", "auto").to_owned();
    let columns =
        grid::template_with_calc(&cols_text, &units, &mut |expr| reader.alloc_calc(expr).1);
    let rows = grid::template_with_calc(&rows_text, &units, &mut |expr| reader.alloc_calc(expr).1);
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
    let natural = match tag {
        Some("canvas") => canvas_natural,
        Some("img" | "video") => natural.filter(|size| size[0] > 0. && size[1] > 0.),
        _ => None,
    };
    let sized_by_natural = natural.is_some();
    let (default_w, default_h) = match tag {
        Some("canvas") => (None, None),
        Some("video") if natural.is_some() => (None, None),
        Some("audio") => (Some(300.), Some(54.)),
        Some("iframe" | "video" | "embed" | "object") => (Some(300.), Some(150.)),
        Some("img") => (None, None),
        _ => return Follow::Nothing,
    };
    style.item_is_replaced = true;
    // The attributes are presentational hints: a declaration of the property, `auto` too, wins.
    // `<audio>` has no HTML `width`/`height` dimension attributes (HTML §4.8.16); `<canvas>`
    // uses its `width`/`height` attributes as natural bitmap dimensions, not presentational hints.
    let said = |name: &str| reader.text(name).is_some();
    let accepts_size_attrs = !matches!(tag, Some("audio" | "canvas"));
    let wide = accepts_size_attrs
        .then(|| attribute("width").filter(|_| !said("width")))
        .flatten();
    let high = accepts_size_attrs
        .then(|| attribute("height").filter(|_| !said("height")))
        .flatten();
    if let Some([nw, nh]) = natural
        && sized_by_natural
    {
        let nat_ratio = (nw > 0. && nh > 0.).then(|| nw / nh);
        let eff_ratio = if !aspect_has_auto {
            css_aspect.or(nat_ratio)
        } else {
            nat_ratio.or(css_aspect)
        };
        let override_ratio = !aspect_has_auto && css_aspect.is_some();
        let border_box_ratio = override_ratio && style.box_sizing == BoxSizing::BorderBox;
        let has_w = css_wide || wide.is_some();
        let has_h = css_high || high.is_some();
        if !css_wide && let Some(w) = wide {
            style.size.width = length(w);
        }
        if !css_high && let Some(h) = high {
            style.size.height = length(h);
        }
        return match (has_w, has_h, eff_ratio) {
            (true, true, ratio) => {
                let is_relative = |dim: Dimension| {
                    let raw = dim.into_raw();
                    raw.tag() == taffy::CompactLength::PERCENT_TAG || raw.is_calc()
                };
                if is_relative(style.size.width) || is_relative(style.size.height) {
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
        };
    }
    let has_ratio_override = css_aspect.is_some();
    let border_box_ratio =
        !aspect_has_auto && css_aspect.is_some() && style.box_sizing == BoxSizing::BorderBox;
    if !css_wide {
        if let Some(w) = wide {
            style.size.width = length(w);
        } else if !(css_high && has_ratio_override) {
            style.size.width = default_w.map_or(Dimension::AUTO, length);
        }
    }
    if !css_high {
        if let Some(h) = high {
            style.size.height = length(h);
        } else if !(css_wide && has_ratio_override) {
            style.size.height = default_h.map_or(Dimension::AUTO, length);
        }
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
            _ => {}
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
        return;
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
    if style.item_is_replaced {
        if matches!(*follow, Follow::SvgAuto(_)) {
            if !css_w_definite {
                style.size.width = length(300.);
            }
            if !css_h_definite {
                style.size.height = length(150.);
            }
        }
        if contain_w
            && !css_w_definite
            && reader.intrinsic_width != Some(IntrinsicSize::Stretch)
            && let Some(w) = cis_w_opt
        {
            style.size.width = length(w);
            reader.intrinsic_width = None;
        }
        if contain_h
            && !css_h_definite
            && !reader
                .intrinsic_limits
                .as_ref()
                .is_some_and(|l| l.stretch_height)
            && let Some(h) = cis_h_opt
        {
            style.size.height = length(h);
            reader.intrinsic_height = None;
        }
        *follow = Follow::Nothing;
        return;
    }
    let intrinsic_non_stretch_w = reader
        .intrinsic_width
        .is_some_and(|k| k != IntrinsicSize::Stretch);
    let shrink_w = vertical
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
    let inset_stretched_h =
        position.is_out_of_flow() && !style.inset.top.is_auto() && !style.inset.bottom.is_auto();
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
