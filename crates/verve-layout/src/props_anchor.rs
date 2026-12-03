//! CSS Multi-column、Anchor Positioning 与内联 SVG 尺寸属性解析辅助。

use taffy::style_helpers::{length, percent, zero};
use taffy::{AlignItems, Dimension, FlexDirection, Size};

use crate::props::Display;
use crate::value::{Dim, Units, call_arguments, length_percent, pixels, split_outside, words};

/// CSS Multi-column layout specification for a block container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MultiCol {
    pub count: Option<u16>,
    pub width: Option<f32>,
    pub gap: f32,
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
    Some(MultiCol { count, width, gap })
}

pub(crate) fn apply_flow_modes<'a>(
    text: impl Fn(&str) -> Option<&'a str>,
    display: Display,
    multicol: Option<MultiCol>,
    style: &mut taffy::Style,
) {
    if let Some(mc) = multicol {
        style.display = taffy::Display::Grid;
        style.grid_auto_flow = taffy::GridAutoFlow::Column;
        style.gap = Size {
            width: length(mc.gap),
            height: zero(),
        };
    } else if matches!(
        display,
        Display::Block | Display::FlowRoot | Display::InlineBlock | Display::ListItem
    ) && let Some(wm) = text("writing-mode").map(|s| s.trim().to_ascii_lowercase())
    {
        match wm.as_str() {
            "vertical-rl" | "sideways-rl" => {
                style.display = taffy::Display::Flex;
                style.flex_direction = FlexDirection::RowReverse;
                style.align_items = Some(AlignItems::FLEX_START);
            }
            "vertical-lr" | "sideways-lr" => {
                style.display = taffy::Display::Flex;
                style.flex_direction = FlexDirection::Row;
                style.align_items = Some(AlignItems::FLEX_START);
            }
            _ => {}
        }
    }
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
                "start" | "self-start" | "inside" => Some(AnchorSide::Start),
                "end" | "self-end" | "outside" => Some(AnchorSide::End),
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

pub(crate) fn svg_attr_dim(raw: &str, units: &Units) -> Option<Dimension> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<f32>() {
        return (n.is_finite() && n >= 0.).then(|| length(n));
    }
    match length_percent(trimmed, units)? {
        Dim::Px(px) if px >= 0. => Some(length(px)),
        Dim::Percent(p) if p >= 0. => Some(percent(p)),
        _ => None,
    }
}
