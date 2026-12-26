//! Making nodes and putting them in the tree: the appropriate place for inserting (foster
//! parenting out of a table), elements, text, comments, and the raw text and RCDATA
//! element parsing algorithms.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use super::{Mode, Open, TreeBuilder, is_html_encoding};
use crate::dom::atoms::intern_attr;
use crate::dom::{Dom, ElementData, Namespace, NodeId, NodeKind, class_words, parse_style};
use crate::html::tokenizer::{State, Tag, Token};
use crate::html::{SVG_ATTRIBUTES, process_instruction_node};

/// How many elements a parse makes before it shrinks the child lists of those it has closed.
const SHRINK_BATCH: usize = 4096;

impl TreeBuilder {
    /// The appropriate place for inserting a node: in the current node (or the element at
    /// `target` on the stack), after its last child — unless foster parenting moves it out
    /// of a table, before it.
    pub(super) fn place(&self, dom: &Dom, target: Option<usize>) -> (NodeId, Option<NodeId>) {
        let target = &self.stack[target.unwrap_or(self.stack.len() - 1)];
        if self.foster && target.is_one_of(&["table", "tbody", "tfoot", "thead", "tr"]) {
            let template = self.stack.iter().rposition(|open| open.is("template"));
            let table = self.stack.iter().rposition(|open| open.is("table"));
            if let Some(template) = template
                && table.is_none_or(|table| template > table)
            {
                return (self.stack[template].id, None);
            }
            let Some(table) = table else {
                return (self.stack[0].id, None);
            };
            let table_id = self.stack[table].id;
            if let Some(parent) = dom.parent(table_id) {
                return (parent, Some(table_id));
            }
            return (self.stack[table - 1].id, None);
        }
        (target.id, None)
    }

    /// An element for `tag` in `ns`, not yet in the tree: one of the document's own three when
    /// it is the one the markup calls for.
    pub(super) fn create_element(&mut self, dom: &mut Dom, tag: &Tag, ns: Namespace) -> NodeId {
        let reused = if ns == Namespace::Html {
            self.reserved
                .as_mut()
                .and_then(|reserved| match tag.name.as_str() {
                    "html" => reserved.html.take(),
                    "head" => reserved.head.take(),
                    "body" => reserved.body.take(),
                    _ => None,
                })
                .filter(|id| dom.exists(*id))
        } else {
            None
        };
        let id = match reused {
            // The document's own element takes the attributes it does not have yet.
            Some(id) => {
                self.set_attrs(dom, id, tag, ns);
                id
            }
            // A field's attributes move its value, its checkedness and its type's value mode,
            // in the order they are written: each is set as a script would set it.
            None if matches!(tag.name.as_str(), "input" | "textarea") => {
                let id = dom.create_element_ns(&tag.name, ns);
                self.set_attrs(dom, id, tag, ns);
                id
            }
            None => self.create_parsed(dom, tag, ns),
        };
        self.note_made(dom, id);
        if ns == Namespace::Html {
            let in_template = self.has_template();
            if tag.name == "script" && !(self.streaming && in_template) {
                dom.mark_started(id);
            }
            if self.streaming && !in_template && matches!(tag.name.as_str(), "link" | "style") {
                dom.mark_parser_made(id);
            }
        }
        id
    }

    /// Sets each of `tag`'s attributes on `id` that it does not have yet.
    fn set_attrs(&self, dom: &mut Dom, id: NodeId, tag: &Tag, ns: Namespace) {
        for (key, value) in &tag.attrs {
            let key = attribute_name(key, ns);
            if dom.get_attr(id, &key).is_none() {
                dom.set_attr(id, &key, value);
            }
        }
    }

    /// An element for `tag` with its attributes put in at once: an attribute set like one the
    /// parse made before shares its `ElementData`, and the names and classes are interned.
    /// What setting each would do besides (the inline style's `inherit`, a slot's inputs, a
    /// nonce, an event handler heard) is done here too.
    fn create_parsed(&mut self, dom: &mut Dom, tag: &Tag, ns: Namespace) -> NodeId {
        let (data, inline_inherit, slot_input, nonce) = if tag.attrs.is_empty() {
            (None, false, false, None)
        } else if ns == Namespace::Html
            && let Some((cached, inherit, slot)) = self.interner.lookup_raw_html_attrs(&tag.attrs)
        {
            (Some(cached), inherit, slot, None)
        } else {
            let (mut attrs, mut classes, mut style, mut important) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let (mut inline_inherit, mut slot_input) = (false, false);
            let mut nonce = None;
            for (key, value) in &tag.attrs {
                let key = attribute_name(key, ns);
                // An HTML element's attribute names are in lower case, as `setAttribute` makes them.
                let key = match ns {
                    Namespace::Html if key.bytes().any(|b| b.is_ascii_uppercase()) => {
                        Cow::Owned(key.to_ascii_lowercase())
                    }
                    _ => key,
                };
                if attrs
                    .iter()
                    .any(|(k, _): &(Arc<str>, Box<str>)| k.as_ref() == key)
                {
                    continue;
                }
                slot_input |= matches!(key.as_ref(), "slot" | "name");
                match key.as_ref() {
                    "class" => {
                        classes = class_words(value)
                            .map(|class| self.interner.intern_class(class))
                            .collect();
                    }
                    "style" => {
                        let (declared, marked) = parse_style(value);
                        inline_inherit |= declared
                            .iter()
                            .any(|(_, v)| v.trim().eq_ignore_ascii_case("inherit"));
                        style = declared
                            .into_iter()
                            .map(|(k, v)| (intern_attr(&k), v.into_boxed_str()))
                            .collect();
                        important = marked.into_iter().map(|k| intern_attr(&k)).collect();
                    }
                    "nonce" => nonce = Some(value.as_str()),
                    _ => {}
                }
                attrs.push((intern_attr(&key), Box::from(value.as_str())));
            }
            let data = ElementData {
                attrs: attrs.into_boxed_slice(),
                classes: classes.into_boxed_slice(),
                style: style.into_boxed_slice(),
                important: important.into_boxed_slice(),
                style_attr_dirty: false,
            };
            let data = (!data.is_empty()).then(|| self.interner.intern_element_data(data));
            if ns == Namespace::Html
                && nonce.is_none()
                && let Some(ref arc) = data
            {
                self.interner
                    .insert_raw_html_attrs(&tag.attrs, arc, inline_inherit, slot_input);
            }
            (data, inline_inherit, slot_input, nonce)
        };
        let name = match tag.name.bytes().any(|b| b.is_ascii_uppercase()) {
            true => Cow::Owned(tag.name.to_ascii_lowercase()),
            false => Cow::Borrowed(tag.name.as_str()),
        };
        let handlers = data.clone().filter(|_| dom.watch_attrs);
        let id = dom.create_element_parsed(&name, ns, data, None, inline_inherit, slot_input);
        if let Some(data) = handlers {
            dom.log_parsed_handlers(id, &data);
        }
        if let Some(nonce) = nonce {
            dom.set_nonce(id, nonce);
        }
        id
    }

    /// Notes an element the parse made or filled, whose child list is shrunk once it is
    /// closed; every so often those closed by then are shrunk.
    fn note_made(&mut self, dom: &mut Dom, id: NodeId) {
        self.made.push(id);
        // Those still open stay noted: a batch is a batch of closed ones, however deep the
        // markup nests.
        if self.made.len() < SHRINK_BATCH + self.stack.len() {
            return;
        }
        let open: HashSet<NodeId> = self.stack.iter().map(|o| o.id).collect();
        self.made.retain(|made| {
            let still_open = open.contains(made);
            if !still_open {
                dom.shrink_children(*made);
            }
            still_open
        });
    }

    /// Makes an element for `tag`, puts it in the appropriate place and on the stack.
    pub(super) fn insert_element(&mut self, dom: &mut Dom, tag: &Tag, ns: Namespace) -> NodeId {
        let (parent, before) = self.place(dom, None);
        let id = self.create_element(dom, tag, ns);
        // A form-associated element made while a form is open is that form's, wherever it goes
        // (`<table><form><tr><td><input>`), unless a listed one names its form itself.
        if ns == Namespace::Html
            && let Some(form) = self.form
            && !self.forms_as_in_template()
            && matches!(
                tag.name.as_str(),
                "button"
                    | "fieldset"
                    | "input"
                    | "object"
                    | "output"
                    | "select"
                    | "textarea"
                    | "img"
            )
            && (tag.name == "img" || tag.attr("form").is_none())
            && dom.is_connected(form)
            && dom.root_of(parent) == dom.root_of(form)
        {
            dom.link_form(id, form);
        }
        dom.insert_before(parent, id, before);
        let html_annotation = ns == Namespace::MathMl
            && tag.name == "annotation-xml"
            && is_html_encoding(tag.attr("encoding"));
        self.stack.push(Open {
            id,
            name: tag.name.clone(),
            ns,
            html_annotation,
        });
        id
    }

    pub(super) fn insert_html(&mut self, dom: &mut Dom, tag: &Tag) -> NodeId {
        self.insert_element(dom, tag, Namespace::Html)
    }

    /// An element that is empty: inserted, and off the stack again.
    pub(super) fn insert_empty(&mut self, dom: &mut Dom, tag: &Tag) -> NodeId {
        let id = self.insert_html(dom, tag);
        self.stack.pop();
        id
    }

    pub(super) fn insert_text(&mut self, dom: &mut Dom, text: &str) {
        if text.is_empty() {
            return;
        }
        let (parent, before) = self.place(dom, None);
        if dom
            .get(parent)
            .is_some_and(|node| matches!(node.kind, NodeKind::Document))
        {
            return;
        }
        let previous = match before {
            Some(before) => dom.sibling(before, -1, false),
            None => dom.children(parent).last().copied(),
        };
        if let Some(previous) = previous
            && dom.get(previous).is_some_and(|node| node.is_text())
        {
            dom.append_text(previous, text);
            return;
        }
        let node = dom.create_text_arc(self.interner.intern_text(text));
        dom.insert_before(parent, node, before);
    }

    /// A comment or processing instruction, in `parent` after what it holds, or else in the
    /// appropriate place.
    pub(super) fn insert_comment(&mut self, dom: &mut Dom, token: Token, parent: Option<NodeId>) {
        let node = match token {
            Token::Comment(data) => dom.create_comment(&data),
            Token::ProcessingInstruction { target, data } => {
                process_instruction_node(dom, &target, &data)
            }
            _ => return,
        };
        let (parent, before) = match parent {
            Some(parent) => (parent, None),
            None => self.place(dom, None),
        };
        dom.insert_before(parent, node, before);
    }

    /// The generic raw text and RCDATA element parsing algorithms.
    pub(super) fn raw_text(&mut self, dom: &mut Dom, tag: &Tag, state: State) {
        self.insert_html(dom, tag);
        self.next_state = Some(state);
        self.original = self.mode;
        self.mode = Mode::Text;
    }

    pub(super) fn stop(&mut self) {
        self.stack.clear();
    }
}

/// `key`, an attribute name as the tokenizer read it, as an element in `ns` keeps it: SVG's
/// mixed-case names given back their case, MathML's `definitionURL`.
fn attribute_name(key: &str, ns: Namespace) -> Cow<'_, str> {
    match ns {
        Namespace::Svg => crate::html::svg_case(SVG_ATTRIBUTES, key),
        Namespace::MathMl if key == "definitionurl" => Cow::Borrowed("definitionURL"),
        _ => Cow::Borrowed(key),
    }
}
