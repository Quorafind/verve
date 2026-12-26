//! The XML parser, for `responseXML`, `DOMParser` and framed XML documents: an XML document of
//! the elements, attributes, namespaces, text, comments and processing instructions `roxmltree`
//! reads. When scripting is disabled (`responseXML`, `DOMParser`), its scripts never run; when
//! enabled (a frame's document), executable `<script>` elements are collected in tree order so
//! the frame loader runs them. An HTML `<template>`'s children are its content once the reader
//! moves them there.

use roxmltree::NodeType;

use crate::dom::{Dom, Namespace, NodeId};

mod xml_entities;

/// Where the parser of a browser that has no other puts its complaint.
const PARSER_ERROR: &str = "http://www.mozilla.org/newlayout/xml/parsererror.xml";

/// What reading a document made: it, and each HTML `<template>` in it, whose children are to be
/// moved to its content (`bind::template::template_target`).
pub(crate) struct Read {
    pub doc: NodeId,
    pub templates: Vec<NodeId>,
}

/// The XML document of `content_type` that `text` is (scripting disabled); the parser's complaint
/// when it is not well-formed, or its namespaces are amiss.
pub(crate) fn read(dom: &mut Dom, text: &str, content_type: &str) -> Result<Read, String> {
    let doc = dom.create_xml_document(content_type, true);
    let (templates, _) = read_into(dom, doc, text, false)?;
    Ok(Read { doc, templates })
}

/// Parses `text` as XML into the existing document `doc`, returning `(templates, scripts)` in
/// document order. When `scripting` is `true`, HTML/SVG `<script>` elements outside `<template>`
/// are marked started (so `settle` does not run them out of order) and returned for the frame
/// parser to execute; when `false`, every `<script>` is marked already started and never runs.
pub(crate) fn read_into(
    dom: &mut Dom,
    doc: NodeId,
    text: &str,
    scripting: bool,
) -> Result<(Vec<NodeId>, Vec<NodeId>), String> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let expanded = xml_entities::with_local_subset(text);
    let parsed =
        roxmltree::Document::parse_with_options(&expanded, options).map_err(|e| e.to_string())?;
    let mut templates = Vec::new();
    // Each element with the node it is: a loop, so a tree of any depth is read.
    let mut stack = vec![(parsed.root(), doc)];
    while let Some((from, into)) = stack.pop() {
        for child in from.children() {
            let made = match child.node_type() {
                NodeType::Element => element(dom, doc, child),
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
    let scripts = collect_scripts(dom, doc, scripting);
    Ok((templates, scripts))
}

/// Marks scripts in `doc` started and, when `scripting` is `true`, returns executable HTML/SVG
/// `<script>` elements outside `<template>` in strict document (pre-order) order.
fn collect_scripts(dom: &mut Dom, doc: NodeId, scripting: bool) -> Vec<NodeId> {
    let mut scripts = Vec::new();
    let mut stack: Vec<NodeId> = dom.children(doc).iter().copied().rev().collect();
    while let Some(id) = stack.pop() {
        let Some(node) = dom.get(id) else { continue };
        let is_template = node.namespace == Namespace::Html && node.tag() == Some("template");
        let is_script = node.tag() == Some("script");
        let executable = is_script && matches!(node.namespace, Namespace::Html | Namespace::Svg);
        if is_script && (!scripting || executable) {
            dom.mark_started(id);
            if scripting && executable {
                scripts.push(id);
            }
        }
        if !(scripting && is_template)
            && let Some(node) = dom.get(id)
        {
            stack.extend(node.children().iter().copied().rev());
        }
    }
    scripts
}

/// The element `node` is, with its namespace declarations among its attributes.
fn element(dom: &mut Dom, doc: NodeId, node: roxmltree::Node) -> NodeId {
    let name = node.tag_name();
    let uri = name.namespace();
    let prefix = uri.and_then(|uri| node.lookup_prefix(uri));
    let id = dom.create_element_named(name.name(), uri, prefix);
    dom.set_owner(id, doc);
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
    id
}

/// Populates `doc` with a `<parsererror>` root saying what was wrong.
pub(crate) fn error_into(dom: &mut Dom, doc: NodeId, complaint: &str) {
    let root = dom.create_element_named("parsererror", Some(PARSER_ERROR), None);
    let text = dom.create_text(&format!("XML Parsing Error: {complaint}"));
    dom.append(root, text);
    dom.append(doc, root);
}

/// What `DOMParser` makes of XML that is not well-formed: a document of `content_type` whose
/// root is a `<parsererror>` saying what was wrong.
pub(crate) fn error_document(dom: &mut Dom, content_type: &str, complaint: &str) -> NodeId {
    let doc = dom.create_xml_document(content_type, true);
    error_into(dom, doc, complaint);
    doc
}
