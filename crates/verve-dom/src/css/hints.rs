//! HTML presentational hints: legacy attributes (`bgcolor`, `width`, `height`, `cellpadding`,
//! `cellspacing`, `border`, `align`, `valign`) mapped to zero-specificity author declarations
//! (CSS Cascading 4 §6.4.4) so any author rule overrides them while they beat user-agent defaults.

use super::sheet::Declaration;
use crate::dom::{Dom, Namespace, Node, NodeId};

fn decl(name: &str, value: String) -> Declaration {
    Declaration {
        name: name.to_owned(),
        value,
        important: false,
    }
}

/// Parses an HTML dimension attribute (`"85%"`, `"18"`, `"18px"`) into a CSS length or percentage.
fn parse_dimension(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(pct) = trimmed.strip_suffix('%') {
        let num: f32 = pct.trim().parse().ok()?;
        if num.is_finite() && num >= 0. {
            return Some(format!("{num}%"));
        }
        return None;
    }
    let digits = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    let num: f32 = digits.parse().ok()?;
    if num.is_finite() && num >= 0. {
        return Some(format!("{num}px"));
    }
    None
}

/// Parses a non-negative integer attribute (e.g. `cellspacing`, `cellpadding`, `border`).
fn parse_non_neg_int(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok()
}

/// Normalizes a legacy HTML color attribute (`"#ff6600"` or bare `"ff6600"` / `"red"`).
fn parse_legacy_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('#')
        && matches!(trimmed.len(), 3 | 6)
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(format!("#{trimmed}"));
    }
    Some(trimmed.to_owned())
}

/// Walks up to the nearest enclosing `<table>` of a cell (`td`/`th`) to read `cellpadding`.
fn table_cellpadding(dom: &Dom, id: NodeId) -> Option<u32> {
    let mut at = dom.parent(id);
    while let Some(cur) = at {
        let node = dom.get(cur)?;
        if node.namespace == Namespace::Html
            && let Some(tag) = node.tag()
        {
            if tag == "table" {
                return node.attr("cellpadding").and_then(parse_non_neg_int);
            }
            if !matches!(tag, "tr" | "tbody" | "thead" | "tfoot") {
                break;
            }
        }
        at = dom.parent(cur);
    }
    None
}

/// Walks up to enclosing `<tr>` / row-group to inherit legacy `valign` when a cell omits its own.
fn inherited_valign(dom: &Dom, id: NodeId) -> Option<&str> {
    let mut at = dom.parent(id);
    while let Some(cur) = at {
        let node = dom.get(cur)?;
        if node.namespace == Namespace::Html
            && let Some(tag) = node.tag()
        {
            if matches!(tag, "tr" | "tbody" | "thead" | "tfoot") {
                if let Some(val) = node.attr("valign") {
                    return Some(val);
                }
            } else {
                break;
            }
        }
        at = dom.parent(cur);
    }
    None
}

fn push_align(out: &mut Vec<Declaration>, tag: &str, raw: &str) {
    let lower = raw.trim().to_ascii_lowercase();
    if tag == "table" {
        match lower.as_str() {
            "center" => {
                out.push(decl("margin-left", "auto".to_owned()));
                out.push(decl("margin-right", "auto".to_owned()));
            }
            "left" => out.push(decl("float", "left".to_owned())),
            "right" => out.push(decl("float", "right".to_owned())),
            _ => {}
        }
        return;
    }
    if matches!(
        tag,
        "td" | "th"
            | "tr"
            | "thead"
            | "tbody"
            | "tfoot"
            | "caption"
            | "div"
            | "p"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    ) {
        let mapped = match lower.as_str() {
            "left" => Some("left"),
            "right" => Some("right"),
            "center" | "middle" => {
                if tag == "div" {
                    Some("-webkit-center")
                } else {
                    Some("center")
                }
            }
            "justify" => Some("justify"),
            _ => None,
        };
        if let Some(value) = mapped {
            out.push(decl("text-align", value.to_owned()));
        }
    }
}

fn push_valign(out: &mut Vec<Declaration>, raw: &str) {
    let value = match raw.trim().to_ascii_lowercase().as_str() {
        "top" => Some("top"),
        "middle" => Some("middle"),
        "bottom" => Some("bottom"),
        "baseline" => Some("baseline"),
        _ => None,
    };
    if let Some(value) = value {
        out.push(decl("vertical-align", value.to_owned()));
    }
}

fn parse_font_size(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let level: i32 = if let Some(rest) = trimmed.strip_prefix('+') {
        3 + rest.trim().parse::<i32>().ok()?
    } else if let Some(rest) = trimmed.strip_prefix('-') {
        3 - rest.trim().parse::<i32>().ok()?
    } else {
        trimmed.parse::<i32>().ok()?
    };
    Some(match level.clamp(1, 7) {
        1 => "x-small",
        2 => "small",
        3 => "medium",
        4 => "large",
        5 => "x-large",
        6 => "xx-large",
        _ => "xxx-large",
    })
}

/// Returns presentational-hint CSS declarations derived from `node`'s HTML attributes.
pub(super) fn presentational(dom: &Dom, id: NodeId, node: &Node) -> Vec<Declaration> {
    if node.namespace != Namespace::Html {
        return Vec::new();
    }
    let Some(tag) = node.tag() else {
        return Vec::new();
    };
    let is_cell = matches!(tag, "td" | "th");
    let is_table_part = matches!(
        tag,
        "table" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th"
    );
    if node.attrs().is_empty() && !is_cell {
        return Vec::new();
    }
    let mut out = Vec::new();
    if (is_table_part || tag == "body")
        && let Some(color) = node.attr("bgcolor").and_then(parse_legacy_color)
    {
        out.push(decl("background-color", color));
    }
    if matches!(tag, "table" | "td" | "th" | "col" | "colgroup" | "hr")
        && let Some(width) = node.attr("width").and_then(parse_dimension)
    {
        out.push(decl("width", width));
    }
    if is_table_part && let Some(height) = node.attr("height").and_then(parse_dimension) {
        out.push(decl("height", height));
    }
    if tag == "table" {
        if let Some(spacing) = node.attr("cellspacing").and_then(parse_non_neg_int) {
            out.push(decl("border-spacing", format!("{spacing}px")));
        }
        if let Some(border) = node.attr("border").and_then(parse_non_neg_int) {
            out.push(decl("border-width", format!("{border}px")));
            if border > 0 {
                out.push(decl("border-style", "outset".to_owned()));
            }
        }
    }
    if is_cell && let Some(pad) = table_cellpadding(dom, id) {
        out.push(decl("padding", format!("{pad}px")));
    }
    if let Some(align) = node.attr("align") {
        push_align(&mut out, tag, align);
    }
    if tag == "font" {
        if let Some(color) = node.attr("color").and_then(parse_legacy_color) {
            out.push(decl("color", color));
        }
        if let Some(size) = node.attr("size").and_then(parse_font_size) {
            out.push(decl("font-size", size.to_owned()));
        }
        if let Some(face) = node.attr("face").map(str::trim).filter(|f| !f.is_empty()) {
            out.push(decl("font-family", face.to_owned()));
        }
    }
    if is_table_part && tag != "table" {
        let valign = node
            .attr("valign")
            .or_else(|| is_cell.then(|| inherited_valign(dom, id)).flatten());
        if let Some(valign) = valign {
            push_valign(&mut out, valign);
        }
    }
    out
}
