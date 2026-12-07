//! The form-state pseudo-classes `:default` and `:indeterminate`: the boxes, options and
//! buttons they hold for.

use crate::dom::{Dom, Node, NodeId};

/// Whether `:default` holds: a box or option its markup checks, or the first submit button
/// of its form.
pub(super) fn is_default(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> bool {
    match tag {
        "option" => node.attr("selected").is_some(),
        "input" | "button" => {
            let kind = crate::bind::element::input_type(dom, id);
            if tag == "input" && matches!(kind.as_str(), "checkbox" | "radio") {
                return node.attr("checked").is_some();
            }
            if !is_submit(dom, id) {
                return false;
            }
            let mut form = dom.parent(id);
            while let Some(at) = form
                && dom.get(at).and_then(Node::tag) != Some("form")
            {
                form = dom.parent(at);
            }
            let Some(form) = form else {
                return false;
            };
            dom.descendants(form)
                .into_iter()
                .find(|n| is_submit(dom, *n))
                == Some(id)
        }
        _ => false,
    }
}

/// Whether `id` is a submit button: a `<button>` of no other type, an `<input>` of type
/// `submit` or `image`.
fn is_submit(dom: &Dom, id: NodeId) -> bool {
    match dom.get(id).and_then(Node::tag) {
        Some("button") => !dom
            .get_attr(id, "type")
            .is_some_and(|t| t.eq_ignore_ascii_case("button") || t.eq_ignore_ascii_case("reset")),
        Some("input") => matches!(
            crate::bind::element::input_type(dom, id).as_str(),
            "submit" | "image"
        ),
        _ => false,
    }
}

/// Whether `:indeterminate` holds.
pub(super) fn indeterminate(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> bool {
    match tag {
        "input" => match crate::bind::element::input_type(dom, id).as_str() {
            "checkbox" => node.indeterminate(),
            "radio" => !dom
                .radio_group(id)
                .into_iter()
                .any(|radio| dom.get(radio).is_some_and(|r| r.checked())),
            _ => false,
        },
        "progress" => node.attr("value").is_none(),
        _ => false,
    }
}
