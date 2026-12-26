use url::Url;

use super::{Document, Flow, frames, script};

pub(super) fn handles_mime(mime: Option<&str>) -> bool {
    mime.is_some_and(|mime| {
        matches!(
            frames::mime_essence(mime).as_str(),
            "image/svg+xml" | "application/xhtml+xml"
        )
    })
}

pub(super) fn document_arrived(
    document: &Document,
    runtime: &mut verve::Runtime,
    url: Url,
    headers: &[(String, String)],
    mime: Option<&str>,
    bytes: Vec<u8>,
) {
    let (text, encoding) = frames::markup_of(frames::Kind::Xml, &bytes, mime, &url, None);
    document.commit(url, headers, encoding);
    let doc = document.state.borrow().dom.document;
    let (templates, scripts) = {
        let mut state = document.state.borrow_mut();
        state
            .dom
            .reset_document_as_xml(doc, mime.unwrap_or("image/svg+xml"));
        let read = match crate::xml::read_into(&mut state.dom, doc, &text, true) {
            Ok(read) => read,
            Err(complaint) => {
                crate::xml::error_into(&mut state.dom, doc, &complaint);
                (Vec::new(), Vec::new())
            }
        };
        if let Some(root) = state.dom.document_element(doc) {
            state.dom.html = root;
            if state.dom.get(root).is_some_and(|node| {
                node.namespace == crate::dom::Namespace::Html && node.tag() == Some("html")
            }) {
                let children = state.dom.children(root);
                let find = |tags: &[&str]| {
                    children.iter().copied().find(|&child| {
                        state.dom.get(child).is_some_and(|node| {
                            node.namespace == crate::dom::Namespace::Html
                                && node.tag().is_some_and(|tag| tags.contains(&tag))
                        })
                    })
                };
                let head = find(&["head"]);
                let body = find(&["body", "frameset"]);
                if let Some(head) = head {
                    state.dom.head = head;
                }
                if let Some(body) = body {
                    state.dom.body = body;
                }
            }
        }
        read
    };
    let mut state = document.state.borrow_mut();
    state.load.parser = None;
    state.load.pending_xml_scripts = scripts.into();
    state.load.pending_xml_templates = templates;
    state.load.top_level_xml_read_pending = true;
    drop(state);
    script::connected(runtime.context(), &[doc]);
}

pub(super) fn advance_templates(document: &Document, runtime: &mut verve::Runtime) {
    let templates = std::mem::take(&mut document.state.borrow_mut().load.pending_xml_templates);
    for template in templates {
        crate::bind::template::template_target(runtime.context(), template);
    }
}

pub(super) fn advance_script(document: &Document, runtime: &mut verve::Runtime) -> bool {
    let (node, finished_parsing) = {
        let mut state = document.state.borrow_mut();
        let main = state.dom.document;
        let blocked = state
            .load
            .scripts
            .iter()
            .any(|script| script.home == main && script.flow == Flow::Blocking);
        if blocked {
            (None, false)
        } else if let Some(node) = state.load.pending_xml_scripts.pop_front() {
            (Some(node), false)
        } else if state.load.top_level_xml_read_pending
            && state.load.committed_at.is_some()
            && state.load.phase < super::Phase::Read
        {
            state.load.phase = super::Phase::Read;
            state.load.top_level_xml_read_pending = false;
            (None, true)
        } else {
            (None, false)
        }
    };
    if let Some(node) = node {
        script::parsed(document, runtime, node);
        true
    } else {
        finished_parsing
    }
}
