//! The XML parser, for `responseXML` and `DOMParser`: an XML document of the elements,
//! attributes, namespaces, text, comments and processing instructions `roxmltree` reads. Its
//! scripts never run (HTML's "XML scripting support disabled"), and an HTML `<template>`'s
//! children are its content once the reader moves them there.

use roxmltree::NodeType;

use crate::dom::{Dom, Namespace, NodeId};

/// Where the parser of a browser that has no other puts its complaint.
const PARSER_ERROR: &str = "http://www.mozilla.org/newlayout/xml/parsererror.xml";

/// What reading a document made: it, and each HTML `<template>` in it, whose children are to
/// be moved to its content (`bind::template::template_target`).
pub(crate) struct Read {
    pub doc: NodeId,
    pub templates: Vec<NodeId>,
}

/// The XML document of `content_type` that `text` is; the parser's complaint when it is not
/// well-formed, or its namespaces are amiss.
pub(crate) fn read(dom: &mut Dom, text: &str, content_type: &str) -> Result<Read, String> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let parsed =
        roxmltree::Document::parse_with_options(text, options).map_err(|e| e.to_string())?;
    let doc = dom.create_xml_document(content_type, true);
    let mut templates = Vec::new();
    // Each element with the node it is: a loop, so a tree of any depth is read.
    let mut stack = vec![(parsed.root(), doc)];
    while let Some((from, into)) = stack.pop() {
        for child in from.children() {
            let made = match child.node_type() {
                NodeType::Element => element(dom, child),
                NodeType::Text => dom.create_text(child.text().unwrap_or_default()),
                NodeType::Comment => dom.create_comment(child.text().unwrap_or_default()),
                NodeType::PI => {
                    let Some(pi) = child.pi() else { continue };
                    dom.create_processing_instruction(pi.target, pi.value.unwrap_or_default())
                }
                NodeType::Root => continue,
            };
            dom.append(into, made);
            if !child.is_element() {
                continue;
            }
            if dom
                .get(made)
                .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some("template"))
            {
                templates.push(made);
            }
            stack.push((child, made));
        }
    }
    Ok(Read { doc, templates })
}

/// The element `node` is, with its namespace declarations among its attributes.
fn element(dom: &mut Dom, node: roxmltree::Node) -> NodeId {
    let name = node.tag_name();
    let uri = name.namespace();
    let prefix = uri.and_then(|uri| node.lookup_prefix(uri));
    let id = dom.create_element_named(name.name(), uri, prefix);
    let inherited: Vec<(Option<&str>, &str)> = node
        .parent_element()
        .map(|p| p.namespaces().map(|ns| (ns.name(), ns.uri())).collect())
        .unwrap_or_default();
    for ns in node.namespaces() {
        if ns.name() == Some("xml") || inherited.contains(&(ns.name(), ns.uri())) {
            continue;
        }
        let key = match ns.name() {
            Some(prefix) => format!("xmlns:{prefix}"),
            None => "xmlns".to_owned(),
        };
        dom.set_attr(id, &key, ns.uri());
    }
    for attribute in node.attributes() {
        let prefix = attribute
            .namespace()
            .and_then(|uri| node.lookup_prefix(uri));
        let key = match prefix {
            Some(prefix) => format!("{prefix}:{}", attribute.name()),
            None => attribute.name().to_owned(),
        };
        dom.set_attr(id, &key, attribute.value());
    }
    // A script the XML parser made never runs, here or where it is moved to.
    if dom.get(id).and_then(|n| n.tag()) == Some("script") {
        dom.mark_started(id);
    }
    id
}

/// What `DOMParser` makes of XML that is not well-formed: a document of `content_type` whose
/// root is a `<parsererror>` saying what was wrong.
pub(crate) fn error_document(dom: &mut Dom, content_type: &str, complaint: &str) -> NodeId {
    let doc = dom.create_xml_document(content_type, true);
    let root = dom.create_element_named("parsererror", Some(PARSER_ERROR), None);
    let text = dom.create_text(&format!("XML Parsing Error: {complaint}"));
    dom.append(root, text);
    dom.append(doc, root);
    doc
}
