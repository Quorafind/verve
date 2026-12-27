//! CSS Multi-column、Anchor Positioning 与内联 SVG 尺寸属性解析辅助。

use taffy::style_helpers::{TaffyAuto, length, percent, zero};
use taffy::{AlignItems, Dimension, Size};
use verve_dom::css::color_with;
use verve_dom::{NodeId, Snapshot};

use crate::display_list::{BorderLine, Rgba};
use crate::layout_tree::Natural;
use crate::props::{Display, Follow};
use crate::value::{Dim, Units, call_arguments, length_percent, pixels, split_outside, words};

/// CSS Multi-column layout specification for a block container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MultiCol {
    pub count: Option<u16>,
    pub width: Option<f32>,
    pub gap: f32,
    pub rule_width: f32,
    pub rule_style: BorderLine,
    pub rule_color: Rgba,
}

/// Target edge referenced inside CSS `anchor([--name] <side> [, <fallback>])`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AnchorSide {
    Top,
    Bottom,
    Left,
    Right,
    Center,
    Start,
    End,
    SelfStart,
    SelfEnd,
    /// The side the inset is on.
    Inside,
    /// The side across from the one the inset is on.
    Outside,
    Percent(f32),
}

/// One parsed `anchor(...)` inset expression.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AnchorInset {
    pub anchor_name: Option<String>,
    pub side: AnchorSide,
    pub fallback: Option<f32>,
}

/// CSS Anchor Positioning data attached to a box (anchor provider and/or positioned target).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AnchorSpec {
    pub anchor_name: Option<String>,
    pub position_anchor: Option<String>,
    /// `[top, right, bottom, left]` `anchor()` expressions.
    pub insets: [Option<AnchorInset>; 4],
}

pub(crate) fn read_multicol<'a>(
    text: impl Fn(&str) -> Option<&'a str>,
    units: &Units,
    display: Display,
    current_color: Rgba,
) -> Option<MultiCol> {
    if !matches!(
        display,
        Display::Block | Display::FlowRoot | Display::InlineBlock | Display::ListItem
    ) {
        return None;
    }
    let count = text("column-count")
        .and_then(|t| t.trim().parse::<u16>().ok())
        .filter(|&n| n >= 1);
    let width = text("column-width")
        .and_then(|t| pixels(t.trim(), units))
        .filter(|&w| w > 0.);
    if count.is_none() && width.is_none() {
        return None;
    }
    // CSS Multi-column 1 §4.1: `column-gap: normal` resolves to `1em`.
    let gap = match text("column-gap").map(str::trim) {
        None | Some("" | "normal") => units.font_size,
        Some(raw) => pixels(raw, units).unwrap_or(0.).max(0.),
    };
    let rule_style = match text("column-rule-style").map(|s| s.trim().to_ascii_lowercase()) {
        Some(ref s) if s == "solid" => BorderLine::Solid,
        Some(ref s) if s == "dashed" => BorderLine::Dashed,
        Some(ref s) if s == "dotted" => BorderLine::Dotted,
        Some(ref s) if s == "double" => BorderLine::Double,
        Some(ref s) if s == "groove" => BorderLine::Groove,
        Some(ref s) if s == "ridge" => BorderLine::Ridge,
        Some(ref s) if s == "inset" => BorderLine::Inset,
        Some(ref s) if s == "outset" => BorderLine::Outset,
        _ => BorderLine::None,
    };
    let rule_width = if rule_style == BorderLine::None {
        0.
    } else {
        match text("column-rule-width").map(str::trim) {
            None | Some("" | "medium") => 3.,
            Some("thin") => 1.,
            Some("thick") => 5.,
            Some(raw) => pixels(raw, units).unwrap_or(3.).max(0.),
        }
    };
    let rule_color = text("column-rule-color")
        .and_then(|raw| color_with(raw, current_color))
        .unwrap_or(current_color);
    Some(MultiCol {
        count,
        width,
        gap,
        rule_width,
        rule_style,
        rule_color,
    })
}

/// The columns of a multi-column container are the tracks of a grid.
pub(crate) fn lay_out_as_columns(multicol: MultiCol, style: &mut taffy::Style) {
    style.display = taffy::Display::Grid;
    style.grid_auto_flow = taffy::GridAutoFlow::Column;
    style.gap = Size {
        width: length(multicol.gap),
        height: zero(),
    };
}

pub(crate) fn read_anchor_spec<'a>(
    text: impl Fn(&str) -> Option<&'a str>,
    units: &Units,
) -> Option<Box<AnchorSpec>> {
    let anchor_name = text("anchor-name").and_then(|raw| {
        words(raw)
            .into_iter()
            .find(|w| w.starts_with("--"))
            .map(str::to_owned)
    });
    let position_anchor = text("position-anchor")
        .map(str::trim)
        .filter(|w| w.starts_with("--"))
        .map(str::to_owned);
    let insets = [
        text("top").and_then(|t| parse_anchor_inset(t, units)),
        text("right").and_then(|t| parse_anchor_inset(t, units)),
        text("bottom").and_then(|t| parse_anchor_inset(t, units)),
        text("left").and_then(|t| parse_anchor_inset(t, units)),
    ];
    if anchor_name.is_none() && position_anchor.is_none() && insets.iter().all(Option::is_none) {
        return None;
    }
    Some(Box::new(AnchorSpec {
        anchor_name,
        position_anchor,
        insets,
    }))
}

fn parse_anchor_inset(text: &str, units: &Units) -> Option<AnchorInset> {
    let args = call_arguments(text.trim(), "anchor")?;
    let parts = split_outside(args, ',');
    let main = parts.first()?.trim();
    let fallback = parts.get(1).and_then(|f| pixels(f.trim(), units));
    let mut anchor_name = None;
    let mut side = None;
    for tok in words(main) {
        if tok.starts_with("--") {
            anchor_name = Some(tok.to_owned());
        } else if let Some(pct) = tok.strip_suffix('%') {
            if let Ok(p) = pct.trim().parse::<f32>() {
                side = Some(AnchorSide::Percent(p / 100.));
            }
        } else {
            side = match tok.to_ascii_lowercase().as_str() {
                "top" => Some(AnchorSide::Top),
                "bottom" => Some(AnchorSide::Bottom),
                "left" => Some(AnchorSide::Left),
                "right" => Some(AnchorSide::Right),
                "center" => Some(AnchorSide::Center),
                "start" => Some(AnchorSide::Start),
                "end" => Some(AnchorSide::End),
                "self-start" => Some(AnchorSide::SelfStart),
                "self-end" => Some(AnchorSide::SelfEnd),
                "inside" => Some(AnchorSide::Inside),
                "outside" => Some(AnchorSide::Outside),
                _ => return None,
            };
        }
    }
    Some(AnchorInset {
        anchor_name,
        side: side?,
        fallback,
    })
}

pub(crate) fn parse_svg_viewbox(raw: &str) -> Option<f32> {
    let mut nums = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty());
    let _min_x: f32 = nums.next()?.parse().ok()?;
    let _min_y: f32 = nums.next()?.parse().ok()?;
    let w: f32 = nums.next()?.parse().ok()?;
    let h: f32 = nums.next()?.parse().ok()?;
    if nums.next().is_some() {
        return None;
    }
    (w.is_finite() && h.is_finite() && w > 0. && h > 0.).then(|| w / h)
}

/// Creates ghost nodes for reparented out-of-flow boxes and adjusts `align_self` on out-of-flow
/// flex items (and their ghosts) inside flipped vertical `column* + rtl + nowrap` flex containers.
pub(crate) fn init_ghosts_and_flipped_flex(
    boxes: &mut [crate::tree::BoxNode],
    taffy: &mut crate::layout_tree::LayoutTree<crate::inline::Ifc>,
    style_pool: &mut crate::layout_tree::StylePool,
) {
    for i in 0..boxes.len() {
        let flat = boxes[i].flat_parent();
        let flip_align = flat
            .filter(|&fp| boxes[fp].props.flex_cross_flip())
            .and_then(|fp| taffy.style(boxes[fp].taffy).ok().map(|s| s.align_items));
        if boxes[i].follows_ghost != [false; 2] {
            let mut style = taffy.materialize_style_rc_pooled(
                boxes[i].props.style_rc(),
                boxes[i].props.calcs(),
                style_pool,
            );
            if let Some(parent_ai) = flip_align {
                let mut cloned = (*style).clone();
                if adjust_flipped_flex_abspos(&mut cloned, parent_ai) {
                    style = style_pool.intern_owned(cloned);
                }
            }
            if let Some(id) = boxes[i].ghost() {
                taffy.update_style(id, style);
            } else {
                boxes[i].set_ghost(taffy.new_leaf(style).ok());
            }
        } else if let Some(parent_ai) = flip_align
            && boxes[i].props.position.is_out_of_flow()
            && boxes[i].parent() == flat
            && let Ok(mut cloned) = taffy.style(boxes[i].taffy).cloned()
            && adjust_flipped_flex_abspos(&mut cloned, parent_ai)
        {
            let _ = taffy.set_style(boxes[i].taffy, cloned);
        }
    }
}

/// Adjusts `align_self` on an out-of-flow flex child (or its ghost) inside a vertical
/// `flex-direction: column*` + `rtl` + `flex-wrap: nowrap` container whose vertical cross axis
/// runs bottom-to-top.
pub(crate) fn adjust_flipped_flex_abspos(
    style: &mut taffy::Style,
    parent_align_items: Option<AlignItems>,
) -> bool {
    let next = match style.align_self {
        None => match parent_align_items {
            None | Some(AlignItems::STRETCH) => Some(AlignItems::FLEX_END),
            _ => return false,
        },
        Some(AlignItems::STRETCH | AlignItems::FLEX_START) => Some(AlignItems::FLEX_END),
        Some(AlignItems::FLEX_END) => Some(AlignItems::FLEX_START),
        Some(AlignItems::START) => Some(AlignItems::END),
        Some(AlignItems::END) => Some(AlignItems::START),
        _ => return false,
    };
    if style.align_self == next {
        return false;
    }
    style.align_self = next;
    true
}

/// Parses an SVG `width`/`height` natural size attribute per CSS Sizing 3 / csswg-drafts#14117:
/// only non-negative literal `<number-token>` or absolute-length `<dimension-token>` values
/// (`px`, `cm`, `mm`, `q`, `in`, `pc`, `pt`) establish a natural size.
pub(crate) fn svg_natural_px(raw: &str) -> Option<f32> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0;
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let digits_start = i;
    while matches!(bytes.get(i), Some(b'0'..=b'9')) {
        i += 1;
    }
    let has_int = i > digits_start;
    let mut has_frac = false;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        has_frac = i > frac_start;
        if !has_frac {
            return None;
        }
    }
    if !has_int && !has_frac {
        return None;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let exp_pos = i;
        let mut j = i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_digits = j;
        while matches!(bytes.get(j), Some(b'0'..=b'9')) {
            j += 1;
        }
        if j > exp_digits {
            i = j;
        } else {
            i = exp_pos;
        }
    }
    let val: f32 = s[..i].parse().ok()?;
    if !val.is_finite() || val < 0. {
        return None;
    }
    let val = if val == 0. { 0. } else { val };
    let unit = &s[i..];
    if unit.is_empty() {
        return Some(val);
    }
    let scale = match unit.to_ascii_lowercase().as_str() {
        "px" => 1.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        _ => return None,
    };
    Some(val * scale)
}

pub(crate) fn svg_attr_dim(raw: &str, units: &Units) -> Option<Dimension> {
    if let Some(px) = svg_natural_px(raw) {
        return Some(length(px));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match length_percent(trimmed, units)? {
        Dim::Px(px) if px >= 0. => Some(length(px)),
        Dim::Percent(p) if p >= 0. => Some(percent(p)),
        _ => None,
    }
}

pub(crate) fn intrinsic_svg<'a>(
    snapshot: &Snapshot,
    node: NodeId,
    units: &Units,
    text: impl Fn(&str) -> Option<&'a str>,
    style: &mut taffy::Style,
) -> Follow {
    style.item_is_replaced = true;
    let dom_node = snapshot.dom.get(node);
    let said = |name: &str| text(name).is_some();
    let css_w = style.size.width != Dimension::AUTO;
    let css_h = style.size.height != Dimension::AUTO;
    let nat_w = dom_node
        .and_then(|n| n.attr("width"))
        .and_then(svg_natural_px);
    let nat_h = dom_node
        .and_then(|n| n.attr("height"))
        .and_then(svg_natural_px);
    // Unstyled `<svg>` uses presentation attributes (including `%` / font-relative units);
    // explicit CSS `width/height: auto` overrides presentation hints while retaining literal
    // absolute natural SVG dimensions (CSS Sizing 3 / csswg-drafts#14117).
    let pres_w = (!css_w)
        .then(|| {
            if said("width") {
                nat_w.map(length)
            } else {
                dom_node
                    .and_then(|n| n.attr("width"))
                    .and_then(|v| svg_attr_dim(v, units))
            }
        })
        .flatten();
    let pres_h = (!css_h)
        .then(|| {
            if said("height") {
                nat_h.map(length)
            } else {
                dom_node
                    .and_then(|n| n.attr("height"))
                    .and_then(|v| svg_attr_dim(v, units))
            }
        })
        .flatten();
    let ratio = dom_node
        .and_then(|n| n.attr("viewBox").or_else(|| n.attr("viewbox")))
        .and_then(parse_svg_viewbox)
        .or_else(|| {
            let (w, h) = (nat_w?, nat_h?);
            (w > 0. && h > 0.).then(|| w / h)
        });
    if !css_w
        && let Some(dim) = pres_w
        && !(css_h && said("width") && ratio.is_some())
    {
        style.size.width = dim;
    }
    if !css_h
        && let Some(dim) = pres_h
        && !(css_w && said("height") && ratio.is_some())
    {
        style.size.height = dim;
    }
    let known = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    let high = style.size.height.into_raw();
    if high.tag() == taffy::CompactLength::PERCENT_TAG || high.is_calc() {
        let ratio = ratio.or(style.aspect_ratio.take());
        let size = match (nat_w, nat_h, ratio) {
            (Some(width), Some(height), _) => Some([width, height]),
            (Some(width), None, Some(ratio)) => Some([width, width / ratio]),
            (None, Some(height), Some(ratio)) => Some([height * ratio, height]),
            (None, None, Some(_)) => None,
            _ => Some([nat_w.unwrap_or(300.), nat_h.unwrap_or(150.)]),
        };
        return Follow::Measured(Natural {
            size,
            ratio,
            is_border_box: false,
        });
    }
    match (known, ratio, style.aspect_ratio) {
        ((true, true), _, _) => Follow::Nothing,
        ((true, false), Some(r), None) => Follow::Height(r, false),
        ((false, true), Some(r), None) => Follow::Width(r, false),
        ((false, false), Some(r), None) => {
            style.size.width = percent(1.);
            style.size.height = percent(1.);
            Follow::SvgAuto(r)
        }
        ((has_w, has_h), _, _) => {
            if !has_w {
                style.size.width = length(300.);
            }
            if !has_h {
                style.size.height = length(150.);
            }
            Follow::Nothing
        }
    }
}
