//! Same-origin initial `about:blank` subdocuments hosted by connected `<iframe>` elements.

use std::collections::{HashMap, HashSet};

use super::{Dom, Namespace, NodeId};

/// Maps connected blank `<iframe>` elements to their subdocuments and back.
#[derive(Clone, Debug, Default)]
pub(super) struct Iframes {
    docs: HashMap<NodeId, NodeId>,
    hosts: HashMap<NodeId, NodeId>,
    /// `<iframe>` elements currently delegated to out-of-process cross-origin frames (OOPIFs).
    pub(super) remote: HashSet<NodeId>,
    /// Remote `<iframe>` elements disconnected since the bindings last drained them.
    pub(super) removed_remote: Vec<NodeId>,
    /// The frames whose `src` or `srcdoc` changed since the bindings last looked: each is to
    /// be given the document they now name.
    navigations: Vec<NodeId>,
    /// The frames whose `<iframe>` left the document since the bindings last looked, with the
    /// document each showed: their browsing contexts are discarded.
    pub(super) discarded: Vec<(NodeId, NodeId)>,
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

    /// Whether `iframe` is currently delegated to an out-of-process cross-origin frame (OOPIF).
    pub fn is_remote_iframe(&self, iframe: NodeId) -> bool {
        self.iframes.remote.contains(&iframe)
    }

    /// Whether any connected `<iframe>` in this document is delegated to an OOPIF.
    pub fn has_remote_iframes(&self) -> bool {
        !self.iframes.remote.is_empty()
    }

    /// Marks or unmarks `iframe` as delegated to an out-of-process child renderer.
    /// Returns whether the remote state actually changed.
    pub(crate) fn set_remote_iframe(&mut self, iframe: NodeId, remote: bool) -> bool {
        let changed = if remote {
            self.iframes.remote.insert(iframe)
        } else {
            self.iframes.remote.remove(&iframe)
        };
        if changed && self.exists(iframe) {
            self.mark(iframe);
        }
        changed
    }

    pub(crate) fn take_removed_remote_frames(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.iframes.removed_remote)
    }

    /// The `about:blank` subdocument currently hosted by `iframe`, if any.
    pub fn iframe_document(&self, iframe: NodeId) -> Option<NodeId> {
        self.iframes.doc_of_host(iframe)
    }

    /// The `<iframe>` element hosting `doc`, if `doc` is an iframe subdocument.
    pub fn iframe_host(&self, doc: NodeId) -> Option<NodeId> {
        self.iframes.host_of_doc(doc)
    }

    /// 仍有子文档挂在窗口上时，创建节点包装对象才需要区分窗口。
    pub(crate) fn has_iframe_documents(&self) -> bool {
        !self.iframes.hosts.is_empty()
    }

    /// The document `id` is in, a shadow tree's being its host's; the window's for a node in
    /// none.
    pub fn node_document(&self, id: NodeId) -> NodeId {
        let mut at = id;
        loop {
            let root = self.root_of(at);
            match self.shadow_host(root) {
                Some(host) => at = host,
                None => {
                    return self.document_of(root).unwrap_or_else(|| {
                        self.owners
                            .get(&root)
                            .copied()
                            .filter(|doc| self.exists(*doc))
                            .unwrap_or(self.document)
                    });
                }
            }
        }
    }

    /// Makes `doc` the node document of `id`, the root of a tree that is no document's: a node
    /// a document made, or adopted.
    pub fn set_owner(&mut self, id: NodeId, doc: NodeId) {
        if doc == self.document {
            self.owners.remove(&id);
        } else {
            self.owners.insert(id, doc);
        }
    }

    pub(crate) fn note_adoption(&mut self, root: NodeId, destination: NodeId) {
        if self.adoptions.is_none()
            || (self.children(root).is_empty()
                && self.shadow_root(root).is_none()
                && self.get(root).and_then(|node| node.tag()) != Some("template"))
        {
            return;
        }
        let document = self.node_document(destination);
        if self.node_document(root) == document {
            return;
        }
        // 在 fragment 被搬空之前记录受影响的树；普通插入不遍历子树。
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            pending.extend_from_slice(self.children(node));
            if let Some(shadow) = self.shadow_root(node) {
                pending.push(shadow);
            }
            if (self.is_shadow_root(node)
                || self.get(node).and_then(|node| node.tag()) == Some("template"))
                && let Some(adoptions) = &mut self.adoptions
            {
                adoptions.push((node, document));
            }
        }
    }

    /// Whether the document `id` is in is shown by a window: the window's own, or a frame's.
    /// Only such a document's scripts and handlers run.
    pub fn has_window(&self, id: NodeId) -> bool {
        let doc = self.node_document(id);
        doc == self.document || self.iframe_host(doc).is_some()
    }

    /// Whether `id` is the root element directly inside an iframe subdocument.
    pub fn is_iframe_document_root(&self, id: NodeId) -> bool {
        !self.iframes.hosts.is_empty()
            && self
                .parent(id)
                .is_some_and(|parent| self.iframe_host(parent).is_some())
    }

    /// 主文档和子文档的根元素都要块化，不依赖标签名或命名空间。
    pub fn is_window_document_root(&self, element: NodeId) -> bool {
        element == self.html || self.is_iframe_document_root(element)
    }

    /// Returns (creating on demand) the initial `about:blank` subdocument of a connected blank
    /// `<iframe>`. Returns `None` for disconnected frames or frames pointing at another URL.
    pub fn ensure_iframe_document(&mut self, iframe: NodeId) -> Option<NodeId> {
        if let Some(doc) = self.iframes.doc_of_host(iframe) {
            return Some(doc);
        }
        if !self.is_blank_iframe(iframe) {
            return None;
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

    /// Whether `id` is an `<iframe>` (with no `srcdoc`) whose `src` is a `javascript:` address.
    pub fn is_javascript_iframe(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|node| {
            node.tag() == Some("iframe")
                && node.attr("srcdoc").is_none()
                && node.attr("src").is_some_and(|src| {
                    src.trim_ascii()
                        .get(..11)
                        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
                })
        })
    }

    /// Whether `id` is an HTML `<iframe>` in the document.
    pub fn is_connected_iframe(&self, id: NodeId) -> bool {
        self.get(id)
            .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some("iframe"))
            && self.is_connected(id)
    }

    /// `iframe`'s `src` or `srcdoc` changed: what it shows is to be read again.
    pub(crate) fn note_iframe_navigation(&mut self, iframe: NodeId) {
        if self.is_connected_iframe(iframe) && !self.iframes.navigations.contains(&iframe) {
            self.iframes.navigations.push(iframe);
        }
    }

    /// The frames to read again, as [`Dom::note_iframe_navigation`] noted them.
    /// The frames whose `<iframe>` left the document since this was last asked, with the
    /// document each showed: their browsing contexts are discarded (a frame put back in is a
    /// browsing context of its own).
    pub(crate) fn take_discarded_frames(&mut self) -> Vec<(NodeId, NodeId)> {
        std::mem::take(&mut self.iframes.discarded)
    }

    pub(crate) fn has_discarded_frames(&self) -> bool {
        !self.iframes.discarded.is_empty() || !self.iframes.removed_remote.is_empty()
    }

    pub(crate) fn take_iframe_navigations(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.iframes.navigations)
    }

    pub(crate) fn has_iframe_navigations(&self) -> bool {
        !self.iframes.navigations.is_empty()
    }

    /// Puts in `iframe` a new same-origin document read from `markup` (its `srcdoc`, or a
    /// `blob:` URL's text), in place of what it had.
    pub fn load_iframe_document(&mut self, iframe: NodeId, markup: &str) -> NodeId {
        let doc = self.new_iframe_document(iframe);
        self.read_iframe_document(doc, markup);
        doc
    }

    /// Puts in `iframe` a new, empty same-origin document (its `html`, `head` and `body`), in
    /// place of what it had, for a parser to read into.
    pub(crate) fn new_iframe_document(&mut self, iframe: NodeId) -> NodeId {
        let (doc, ..) = self.create_html_document();
        self.attach_iframe_document(iframe, doc);
        doc
    }

    /// Puts in `iframe` a new, empty XML document of `content_type` (`XMLDocument`), in place of
    /// what it had.
    pub(crate) fn new_iframe_xml_document(&mut self, iframe: NodeId, content_type: &str) -> NodeId {
        let doc = self.create_xml_document(content_type, false);
        self.attach_iframe_document(iframe, doc);
        doc
    }

    fn attach_iframe_document(&mut self, iframe: NodeId, doc: NodeId) {
        self.detach_iframe_document(iframe);
        self.roots.remove(&doc);
        self.iframes.docs.insert(iframe, doc);
        self.iframes.hosts.insert(doc, iframe);
        self.set_connected(doc, true);
        self.mark(iframe);
        self.mark(doc);
    }

    /// Reads the whole of `markup` into the frame's new document `doc` at once, with no parser of
    /// its own: its scripts are not to run.
    pub(crate) fn read_iframe_document(&mut self, doc: NodeId, markup: &str) {
        crate::html::parse_document(self, doc, markup);
        let scripts: Vec<NodeId> = self
            .descendants(doc)
            .into_iter()
            .filter(|id| self.get(*id).and_then(|n| n.tag()) == Some("script"))
            .collect();
        for script in scripts {
            self.mark_started(script);
        }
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
