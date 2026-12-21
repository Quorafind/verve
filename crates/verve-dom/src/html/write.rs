//! Nodes written out as markup: HTML serialization (`innerHTML`, `outerHTML`) and XML
//! (`XMLSerializer`).

use super::{VOID, escape, qualified_name, raw_text};
use crate::dom::{Dom, Namespace, NodeId, NodeKind};

/// The node's children as markup (HTML serialization).
pub fn inner(dom: &Dom, id: NodeId) -> String {
    inner_in(dom, id, false)
}

/// The node's children as XML (`XMLSerializer`).
pub fn inner_xml(dom: &Dom, id: NodeId) -> String {
    inner_in(dom, id, true)
}

fn inner_in(dom: &Dom, id: NodeId, xml: bool) -> String {
    let mut out = String::new();
    let raw = !xml
        && dom
            .get(id)
            .and_then(|n| n.tag())
            .is_some_and(|t| raw_text(t) == Some(false));
    for child in dom.children(id) {
        write(dom, *child, &mut out, raw, xml);
    }
    out
}

/// The node itself as markup (HTML serialization).
pub fn outer(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    write(dom, id, &mut out, false, false);
    out
}

/// The node itself as XML (`XMLSerializer`).
pub fn outer_xml(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    write(dom, id, &mut out, false, true);
    out
}

/// Writes `id` out. HTML serialization (`xml` false) gives every element that is not void a start
/// and an end tag, SVG and MathML ones too; XML serialization writes an empty element outside the
/// HTML namespace as `<x/>` and says a namespace where it changes with an `xmlns` attribute.
/// Electron 39.8.10 (a hidden window, probe `SCRATCH\probe-svg`): `innerHTML` is
/// `<svg><circle></circle></svg><math><mi></mi></math>`, and `new XMLSerializer()` writes
/// `<svg xmlns="http://www.w3.org/2000/svg"><circle/></svg>`.
#[allow(clippy::too_many_lines)]
fn write(dom: &Dom, id: NodeId, out: &mut String, raw: bool, xml: bool) {
    // 结束标签也放入显式栈，树的深度不再占用原生调用栈。
    let mut stack = vec![(id, raw, false)];
    while let Some((id, raw, closing)) = stack.pop() {
        let Some(node) = dom.get(id) else { continue };
        if closing {
            out.push_str("</");
            out.push_str(&qualified_name(dom, id, false));
            out.push('>');
            continue;
        }
        match &node.kind {
            NodeKind::Text(text) if raw => out.push_str(text),
            NodeKind::Text(text) if xml => out.push_str(&escape_xml(text, false)),
            NodeKind::Text(text) => out.push_str(&escape(text, false)),
            NodeKind::Comment(data) => {
                out.push_str("<!--");
                out.push_str(data);
                out.push_str("-->");
            }
            // HTML writes `<?target data>`; XML closes it with `?>`.
            NodeKind::ProcessingInstruction(pi) => {
                out.push_str("<?");
                out.push_str(&pi.target);
                out.push(' ');
                out.push_str(&pi.data);
                out.push_str(if xml { "?>" } else { ">" });
            }
            NodeKind::Doctype(name) => {
                out.push_str("<!DOCTYPE ");
                out.push_str(name);
                out.push('>');
            }
            NodeKind::Element(tag) => {
                let name = qualified_name(dom, id, false);
                out.push('<');
                out.push_str(&name);
                for (key, value) in dom.attributes(id) {
                    out.push(' ');
                    out.push_str(&key);
                    out.push_str("=\"");
                    if xml {
                        out.push_str(&escape_xml(&value, true));
                    } else {
                        out.push_str(&escape(&value, true));
                    }
                    out.push('"');
                }
                let html = node.namespace == Namespace::Html;
                // An HTML element says its namespace only in an XML document.
                if xml && (!html || !dom.in_html_document(id)) {
                    declare(dom, id, out);
                }
                let empty = node.children().is_empty();
                if xml && !html && empty {
                    out.push_str("/>");
                    continue;
                }
                // XML writes a void element as `<br />`.
                if xml && empty && VOID.contains(&tag.as_ref()) {
                    out.push_str(" />");
                    continue;
                }
                out.push('>');
                if !xml && html && VOID.contains(&tag.as_ref()) {
                    continue;
                }
                stack.push((id, false, true));
                let raw = !xml && html && raw_text(tag) == Some(false);
                stack.extend(
                    node.children()
                        .iter()
                        .rev()
                        .map(|child| (*child, raw, false)),
                );
            }
            NodeKind::Document | NodeKind::Fragment => {
                stack.extend(
                    node.children()
                        .iter()
                        .rev()
                        .map(|child| (*child, raw, false)),
                );
            }
        }
    }
}

/// Says the namespace of the element `id` where XML would not know it otherwise: with no prefix, where it is not its parent's; with one, where no attribute of
/// its own or an ancestor's declares that prefix.
fn declare(dom: &Dom, id: NodeId, out: &mut String) {
    let Some(uri) = dom.namespace_uri(id) else {
        return;
    };
    let key = match dom.prefix(id) {
        None => {
            let parent = dom
                .parent(id)
                .filter(|p| dom.get(*p).is_some_and(|n| n.is_element()));
            if parent.and_then(|p| dom.namespace_uri(p)) == Some(uri)
                || dom.get_attr(id, "xmlns").is_some()
            {
                return;
            }
            "xmlns".to_owned()
        }
        Some(prefix) => {
            let key = format!("xmlns:{prefix}");
            let mut at = Some(id);
            while let Some(node) = at {
                if dom.get_attr(node, &key).is_some() {
                    return;
                }
                at = dom.parent(node);
            }
            key
        }
    };
    out.push(' ');
    out.push_str(&key);
    out.push_str("=\"");
    out.push_str(&escape_xml(uri, true));
    out.push('"');
}

/// Text (or an attribute's value) as XML writes it: no entity HTML alone has.
fn escape_xml(text: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}
