//! HTML 表单约束验证伪类辅助（`:valid` / `:invalid` / `:in-range` / `:out-of-range`）。

use crate::dom::{Dom, Node, NodeId};

use super::selector::disabled;

/// Whether `id` is a candidate for HTML constraint validation (`:valid` / `:invalid`).
pub(super) fn is_validatable_subject(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> bool {
    if matches!(tag, "form" | "fieldset") {
        return true;
    }
    if disabled(dom, id) || node.attr("readonly").is_some() {
        return false;
    }
    match tag {
        "input" => {
            let kind = node.attr("type").unwrap_or("text").trim();
            !kind.eq_ignore_ascii_case("hidden")
                && !kind.eq_ignore_ascii_case("button")
                && !kind.eq_ignore_ascii_case("submit")
                && !kind.eq_ignore_ascii_case("reset")
                && !kind.eq_ignore_ascii_case("image")
        }
        "textarea" | "select" => true,
        _ => false,
    }
}

/// Evaluates HTML constraint validity for a form control or container (`<form>` / `<fieldset>`).
pub(super) fn is_subject_valid(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> bool {
    if matches!(tag, "form" | "fieldset") {
        return is_container_valid(dom, id);
    }
    let required = node.attr("required").is_some();
    match tag {
        "select" => !required || select_has_nonempty_value(dom, id),
        "textarea" => {
            let val = dom.value(id);
            (!required || !val.is_empty()) && check_text_lengths(node, &val)
        }
        "input" => is_input_valid(dom, id, node, required),
        _ => true,
    }
}

fn is_container_valid(dom: &Dom, id: NodeId) -> bool {
    let mut stack = dom.children(id).to_vec();
    while let Some(child) = stack.pop() {
        if let Some(cn) = dom.get(child)
            && let Some(ctag) = cn.tag()
        {
            if !matches!(ctag, "form" | "fieldset")
                && is_validatable_subject(dom, child, cn, ctag)
                && !is_subject_valid(dom, child, cn, ctag)
            {
                return false;
            }
            stack.extend(dom.children(child).iter().copied());
        }
    }
    true
}

fn select_has_nonempty_value(dom: &Dom, id: NodeId) -> bool {
    dom.selected_option(id).is_some_and(|opt| {
        let val = dom
            .get(opt)
            .and_then(|n| n.attr("value"))
            .map(str::to_owned)
            .unwrap_or_else(|| dom.text_content(opt));
        !val.is_empty()
    })
}

fn is_input_valid(dom: &Dom, id: NodeId, node: &Node, required: bool) -> bool {
    let kind = node
        .attr("type")
        .unwrap_or("text")
        .trim()
        .to_ascii_lowercase();
    match kind.as_str() {
        "checkbox" | "radio" => !required || node.checked(),
        "number" | "range" => is_numeric_input_valid(dom, id, node, required),
        "email" => {
            let val = dom.value(id);
            if val.is_empty() {
                return !required;
            }
            let Some((user, host)) = val.split_once('@') else {
                return false;
            };
            !user.is_empty()
                && !host.is_empty()
                && !host.contains('@')
                && check_text_lengths(node, &val)
        }
        "url" => {
            let val = dom.value(id);
            if val.is_empty() {
                return !required;
            }
            url::Url::parse(&val).is_ok() && check_text_lengths(node, &val)
        }
        _ => {
            let val = dom.value(id);
            (!required || !val.is_empty()) && check_text_lengths(node, &val)
        }
    }
}

fn is_numeric_input_valid(dom: &Dom, id: NodeId, node: &Node, required: bool) -> bool {
    let val = dom.value(id);
    if val.trim().is_empty() {
        return !required;
    }
    let Ok(num) = val.trim().parse::<f64>() else {
        return false;
    };
    if !num.is_finite() {
        return false;
    }
    if let Some(min) = node.attr("min").and_then(|s| s.trim().parse::<f64>().ok())
        && num < min
    {
        return false;
    }
    if let Some(max) = node.attr("max").and_then(|s| s.trim().parse::<f64>().ok())
        && num > max
    {
        return false;
    }
    true
}

fn check_text_lengths(node: &Node, val: &str) -> bool {
    let chars = val.chars().count();
    if chars > 0
        && let Some(min) = node
            .attr("minlength")
            .and_then(|s| s.trim().parse::<usize>().ok())
        && chars < min
    {
        return false;
    }
    if let Some(max) = node
        .attr("maxlength")
        .and_then(|s| s.trim().parse::<usize>().ok())
        && chars > max
    {
        return false;
    }
    true
}

/// Returns `Some(true)` for `:in-range`, `Some(false)` for `:out-of-range`, `None` if range
/// constraints do not apply to this element.
pub(super) fn range_status(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> Option<bool> {
    if tag != "input" || disabled(dom, id) || node.attr("readonly").is_some() {
        return None;
    }
    let kind = node.attr("type")?.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "number" | "range") {
        return None;
    }
    let min = node.attr("min").and_then(|s| s.trim().parse::<f64>().ok());
    let max = node.attr("max").and_then(|s| s.trim().parse::<f64>().ok());
    if min.is_none() && max.is_none() {
        return None;
    }
    let val = dom.value(id);
    let num = val.trim().parse::<f64>().ok()?;
    Some(min.is_none_or(|m| num >= m) && max.is_none_or(|m| num <= m))
}
