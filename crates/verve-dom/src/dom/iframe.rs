//! Same-origin initial `about:blank` subdocuments hosted by connected `<iframe>` elements.

use std::collections::HashMap;

use super::{Dom, Namespace, NodeId};

/// Maps connected blank `<iframe>` elements to their subdocuments and back.
#[derive(Clone, Debug, Default)]
pub(super) struct Iframes {
    docs: HashMap<NodeId, NodeId>,
    hosts: HashMap<NodeId, NodeId>,
}

impl Iframes {
    pub(super) fn doc_of_host(&self, host: NodeId) -> Option<NodeId> {
        self.docs.get(&host).copied()
    }

    pub(super) fn host_of_doc(&self, doc: NodeId) -> Option<NodeId> {
        self.hosts.get(&doc).copied()
    }

    pub(super) fn forget(&mut self, id: NodeId) -> Option<NodeId> {
        if let Some(host) = self.hosts.remove(&id) {
            self.docs.remove(&host);
        }
        let doc = self.docs.remove(&id);
        if let Some(doc) = doc {
            self.hosts.remove(&doc);
        }
        doc
    }
}

impl Dom {
    /// Whether `id` is a connected HTML `<iframe>` whose initial document is same-origin
    /// `about:blank` (no `srcdoc`, and `src` omitted, empty or `about:blank`).
    pub fn is_blank_iframe(&self, id: NodeId) -> bool {
        let Some(node) = self.get(id) else {
            return false;
        };
        if node.namespace != Namespace::Html || node.tag() != Some("iframe") {
            return false;
        }
        if !self.is_connected(id) || node.attr("srcdoc").is_some() {
            return false;
        }
        match node.attr("src").map(str::trim) {
            None | Some("") => true,
            Some(src) => src.eq_ignore_ascii_case("about:blank"),
        }
    }

    /// The `about:blank` subdocument currently hosted by `iframe`, if any.
    pub fn iframe_document(&self, iframe: NodeId) -> Option<NodeId> {
        self.iframes.doc_of_host(iframe)
    }

    /// The `<iframe>` element hosting `doc`, if `doc` is an iframe subdocument.
    pub fn iframe_host(&self, doc: NodeId) -> Option<NodeId> {
        self.iframes.host_of_doc(doc)
    }

    /// Whether `id` is the root element (`<html>`) directly inside an iframe subdocument.
    pub fn is_iframe_document_root(&self, id: NodeId) -> bool {
        self.parent(id)
            .is_some_and(|parent| self.iframe_host(parent).is_some())
    }

    /// Returns (creating on demand) the initial `about:blank` subdocument of a connected blank
    /// `<iframe>`. Returns `None` for disconnected frames or frames pointing at another URL.
    pub fn ensure_iframe_document(&mut self, iframe: NodeId) -> Option<NodeId> {
        if !self.is_blank_iframe(iframe) {
            return None;
        }
        if let Some(doc) = self.iframes.doc_of_host(iframe) {
            return Some(doc);
        }
        let (doc, html, _, _) = self.create_html_document();
        self.roots.remove(&doc);
        self.iframes.docs.insert(iframe, doc);
        self.iframes.hosts.insert(doc, iframe);
        self.set_connected(doc, true);
        self.mark(iframe);
        self.mark(doc);
        self.mark(html);
        Some(doc)
    }

    /// Detaches any hosted subdocument from `iframe` so it is disconnected and eligible for
    /// reclamation once scripts drop references to it.
    pub(crate) fn detach_iframe_document(&mut self, iframe: NodeId) -> Option<NodeId> {
        let doc = self.iframes.docs.remove(&iframe)?;
        self.iframes.hosts.remove(&doc);
        if self.exists(doc) {
            self.roots.insert(doc);
            self.set_connected(doc, false);
        }
        if self.exists(iframe) {
            self.mark(iframe);
        }
        Some(doc)
    }
}
