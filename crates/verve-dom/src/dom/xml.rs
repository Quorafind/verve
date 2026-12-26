//! XML documents, and the names elements have in them. A document that is no HTML document has
//! a content type and is written out as XML; an element there keeps the case of its name, and
//! may have a prefix and a namespace beyond the four the DOM knows.

use std::sync::Arc;

use super::{Dom, Namespace, Node, NodeId, NodeKind, atoms};

/// What a document that is no HTML document is.
#[derive(Clone, Debug)]
pub(crate) struct XmlDocument {
    content_type: Arc<str>,
    /// Its class is `Document` (`new Document()`'s, `DOMParser`'s, `responseXML`), not
    /// `XMLDocument` (`createDocument`'s).
    plain: bool,
}

/// What an element's name has beyond its local name and the namespace the DOM knows it in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct XmlName {
    /// Its namespace, when that is none of the four (`Namespace::Other`); `None` for no
    /// namespace at all.
    uri: Option<Arc<str>>,
    prefix: Option<Arc<str>>,
}

impl Dom {
    pub(crate) fn reset_document_as_xml(&mut self, doc: NodeId, content_type: &str) {
        for child in self.children(doc).to_vec() {
            self.detach(child);
        }
        self.xml_documents.insert(
            doc,
            XmlDocument {
                content_type: Arc::from(content_type),
                plain: false,
            },
        );
    }

    /// A document of its own that is an XML document of `content_type`; `plain` for one whose
    /// class is `Document`, not `XMLDocument`.
    pub fn create_xml_document(&mut self, content_type: &str, plain: bool) -> NodeId {
        let doc = self.create_document();
        self.xml_documents.insert(
            doc,
            XmlDocument {
                content_type: Arc::from(content_type),
                plain,
            },
        );
        doc
    }

    /// Whether the document `doc` is an HTML document: the window's, a frame's, and those made
    /// as HTML (`createHTMLDocument`, `DOMParser`'s `text/html`).
    pub fn is_html_document(&self, doc: NodeId) -> bool {
        !self.xml_documents.contains_key(&doc)
    }

    /// The class of the document `doc`'s object.
    pub fn document_class(&self, doc: NodeId) -> &'static str {
        match self.xml_documents.get(&doc) {
            None => "HTMLDocument",
            Some(xml) if xml.plain => "Document",
            Some(_) => "XMLDocument",
        }
    }

    /// The document `doc`'s content type: `text/html` for an HTML document.
    pub fn content_type(&self, doc: NodeId) -> &str {
        self.xml_documents
            .get(&doc)
            .map_or("text/html", |xml| &xml.content_type)
    }

    /// Whether `id` is in an HTML document, where an HTML element's names fold case.
    pub fn in_html_document(&self, id: NodeId) -> bool {
        self.xml_documents.is_empty() || self.is_html_document(self.node_document(id))
    }

    /// An element named `local` as it is written, in `namespace`.
    pub fn create_element_exact(&mut self, local: &str, namespace: Namespace) -> NodeId {
        let mut node = Node::new(NodeKind::Element(atoms::intern_tag(local)));
        node.namespace = namespace;
        if namespace != Namespace::Html {
            node.set_draft(None);
        }
        let id = self.insert(node);
        if local == "style" {
            self.styles.insert(id);
        }
        id
    }

    /// The element `local` in the namespace `uri` (in none for `None` or the empty string), with
    /// `prefix`: what `createElementNS` and the XML parser make. SVG's and MathML's names are
    /// kept in lower case, as the HTML parser keeps them, and SVG's read back in their case.
    pub fn create_element_named(
        &mut self,
        local: &str,
        uri: Option<&str>,
        prefix: Option<&str>,
    ) -> NodeId {
        let uri = uri.filter(|uri| !uri.is_empty());
        let namespace = match uri {
            None => Namespace::Other,
            uri => Namespace::from_uri(uri),
        };
        let id = match namespace {
            Namespace::Svg | Namespace::MathMl => {
                self.create_element_exact(&local.to_ascii_lowercase(), namespace)
            }
            _ => self.create_element_exact(local, namespace),
        };
        let name = XmlName {
            uri: uri.filter(|_| namespace == Namespace::Other).map(Arc::from),
            prefix: prefix.filter(|p| !p.is_empty()).map(Arc::from),
        };
        if name != XmlName::default() {
            self.xml_names.insert(id, name);
        }
        id
    }

    /// The namespace the element `id` is in, as `namespaceURI` answers it.
    pub fn namespace_uri(&self, id: NodeId) -> Option<&str> {
        match self.get(id)?.namespace {
            Namespace::Other => self.xml_names.get(&id)?.uri.as_deref(),
            namespace => namespace.uri(),
        }
    }

    /// The element `id`'s namespace prefix.
    pub fn prefix(&self, id: NodeId) -> Option<&str> {
        self.xml_names.get(&id)?.prefix.as_deref()
    }

    /// Sets a namespaced attribute (`namespace_uri` non-empty) on `id`.
    pub fn set_attr_ns(&mut self, id: NodeId, namespace_uri: &str, local_name: &str, value: &str) {
        let list = self.ns_attrs.entry(id).or_default();
        if let Some(slot) = list
            .iter_mut()
            .find(|(ns, local, _)| ns == namespace_uri && local == local_name)
        {
            slot.2 = value.to_owned();
        } else {
            list.push((
                namespace_uri.to_owned(),
                local_name.to_owned(),
                value.to_owned(),
            ));
        }
        self.mark(id);
    }

    /// Removes a namespaced attribute from `id`.
    pub fn remove_attr_ns(&mut self, id: NodeId, namespace_uri: &str, local_name: &str) {
        let mut changed = false;
        let mut empty = false;
        if let Some(list) = self.ns_attrs.get_mut(&id) {
            let before = list.len();
            list.retain(|(ns, local, _)| !(ns == namespace_uri && local == local_name));
            changed = before != list.len();
            empty = list.is_empty();
        }
        if empty {
            self.ns_attrs.remove(&id);
        }
        if changed {
            self.mark(id);
        }
    }

    /// Returns all namespaced attributes `(namespace_uri, local_name, value)` stored on `id`.
    pub fn ns_attrs(&self, id: NodeId) -> &[(String, String, String)] {
        self.ns_attrs.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Looks up a namespaced attribute's value by exact `(namespace_uri, local_name)`.
    pub fn get_attr_ns(&self, id: NodeId, namespace_uri: &str, local_name: &str) -> Option<String> {
        self.ns_attrs(id)
            .iter()
            .find(|(ns, local, _)| ns == namespace_uri && local == local_name)
            .map(|(_, _, value)| value.clone())
    }

    /// Gives `copy` what `original` is beyond its node: its name's namespace and prefix, or
    /// what kind of XML document it is.
    pub(super) fn copy_xml(&mut self, original: NodeId, copy: NodeId) {
        if let Some(name) = self.xml_names.get(&original).cloned() {
            self.xml_names.insert(copy, name);
        }
        if let Some(xml) = self.xml_documents.get(&original).cloned() {
            self.xml_documents.insert(copy, xml);
        }
        if let Some(attrs) = self.ns_attrs.get(&original).cloned() {
            self.ns_attrs.insert(copy, attrs);
        }
    }

    /// Forgets what `id` was beyond its node, once it is reclaimed.
    pub(super) fn forget_xml(&mut self, id: NodeId) {
        self.xml_names.remove(&id);
        self.xml_documents.remove(&id);
        self.ns_attrs.remove(&id);
        self.quirky.remove(&id);
    }
}
