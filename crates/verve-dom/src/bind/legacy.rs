//! The nodes whose objects have properties the tree decides, as WebIDL legacy platform objects:
//! a document has its forms, images, frames, embeds and objects by name
//! (`document.login`); a form has its controls by index and by name (`form[0]`,
//! `form.username`), and keeps the names it answered for (its past names map); a select has its
//! options by index (`select[0]`, `select[1] = option`).
//!
//! A document's and a form's names come before what their prototypes have
//! (`[LegacyOverrideBuiltIns]`): every `document.createElement` asks whether an element is named
//! `createElement`. The arena's counts of `id`s and `name`s ([`Dom::may_be_named`]) answer that
//! at once for a word no element has; for one some element has, what the tree was found to name
//! is kept until the tree changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsValue, object::LegacyPlatformObject,
    property::PropertyDescriptor,
};
use boa_heap::Trace;
use verve::dom_events::{host_target_beside_in, host_target_in, keep, kept, legacy_host_target_in};

use super::live::property_name;
use super::node::{read_dom, wrap};
use crate::dom::{Dom, Namespace, NodeId, NodeKind};

/// The most names one object keeps what it found for between two changes of the tree.
const KEPT: usize = 256;

/// The object of the node `id`, on `prototype`, known to the host by `host`: a legacy platform
/// object for a document, a `<form>` or a `<select>`. `sibling` is the node's object in another
/// world, whose listeners it shares.
pub(super) fn node_object(
    context: &mut Context,
    id: NodeId,
    prototype: JsObject,
    host: u64,
    sibling: Option<&JsObject>,
) -> JsObject {
    let shape = read_dom(context, |dom| {
        dom.get(id).map(|node| match (&node.kind, node.namespace) {
            (NodeKind::Document, _) => Shape::Document,
            (_, Namespace::Html) if node.tag() == Some("form") => Shape::Form,
            (_, Namespace::Html) if node.tag() == Some("select") => Shape::Select,
            _ => Shape::Plain,
        })
    });
    let heap = context.heap_mut();
    match shape {
        Some(Shape::Document) => {
            let object =
                legacy_host_target_in::<DocumentProperties>(prototype, host, sibling, heap);
            give_location(&object, context);
            object
        }
        Some(Shape::Form) => {
            legacy_host_target_in::<FormProperties>(prototype, host, sibling, heap)
        }
        Some(Shape::Select) => {
            legacy_host_target_in::<SelectProperties>(prototype, host, sibling, heap)
        }
        Some(Shape::Plain) | None => match sibling {
            Some(sibling) => host_target_beside_in(prototype, host, sibling, heap),
            None => host_target_in(prototype, host, heap),
        },
    }
}

enum Shape {
    Document,
    Form,
    Select,
    Plain,
}

/// Puts `location` on a document's object as its own property, which no name hides: it is
/// `[LegacyUnforgeable]`.
fn give_location(object: &JsObject, context: &mut Context) {
    let get = verve::native::function(context, "get location", 0, super::document::location_get);
    let set = verve::native::function(context, "set location", 1, super::document::location_set);
    object.insert_property_in(
        JsString::from("location"),
        PropertyDescriptor::builder()
            .get(get)
            .set(set)
            .enumerable(true)
            .configurable(false)
            .build(),
        context.heap_mut(),
    );
}

/// The node `object` is the object of.
fn node(object: &JsObject) -> Option<NodeId> {
    super::node_id(&object.clone().into())
}

/// The nodes each name was found to name, and the tree's revision then.
type Found = (u64, HashMap<Box<str>, Rc<Vec<NodeId>>>);

/// What a document's or a form's object keeps with it: what names were found to name, until the
/// tree changes, and a form's past names map.
#[derive(Default, Trace, JsData)]
struct Kept {
    #[boa_heap(ignore)]
    found: RefCell<Found>,
    /// A form's past names map: the control each name last answered, oldest first.
    #[boa_heap(ignore)]
    past: RefCell<Vec<(String, NodeId)>>,
}

/// What `object` keeps, made the first time it is asked for.
fn kept_of(object: &JsObject, context: &mut Context) -> JsObject {
    if let Some(found) = kept(object, "named properties") {
        return found;
    }
    let made = JsObject::from_proto_and_data_in(None, Kept::default(), context.heap_mut());
    keep(object, "named properties", made.clone());
    made
}

/// The nodes `find` answers for `name` in the tree as it is, asked again only after it changes.
fn cached(
    object: &JsObject,
    name: &str,
    context: &mut Context,
    find: impl FnOnce(&Dom) -> Vec<NodeId>,
) -> Rc<Vec<NodeId>> {
    let holder = kept_of(object, context);
    let Some(kept) = holder.downcast_ref::<Kept>() else {
        return Rc::new(read_dom(context, find));
    };
    let revision = read_dom(context, |dom| dom.revision);
    let mut found = kept.found.borrow_mut();
    if found.0 != revision || found.1.len() >= KEPT {
        *found = (revision, HashMap::new());
    }
    if let Some(known) = found.1.get(name) {
        return known.clone();
    }
    let nodes = Rc::new(read_dom(context, find));
    found.1.insert(name.into(), nodes.clone());
    nodes
}

// ─── Documents ──────────────────────────────────────────────────────────────────────────────

/// Whether `id` is an `<embed>` or an `<object>` that no `<object>` around it hides.
fn exposed(dom: &Dom, id: NodeId) -> bool {
    let mut at = dom.parent(id);
    while let Some(node) = at {
        if dom.get(node).and_then(|n| n.tag()) == Some("object") {
            return false;
        }
        at = dom.parent(node);
    }
    true
}

/// The names `id` gives its document (HTML § 3.1.6): an `<embed>`, `<form>`, `<iframe>`,
/// `<img>` or exposed `<object>` its `name`; an exposed `<object>` its `id`, and an `<img>` its
/// `id` when it has a `name` too. The `id` comes first.
fn document_names_of(dom: &Dom, id: NodeId) -> [Option<String>; 2] {
    let Some(node) = dom.get(id).filter(|n| n.namespace == Namespace::Html) else {
        return [None, None];
    };
    let own = |attribute| {
        node.attr(attribute)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    match node.tag() {
        Some("embed" | "object") if !exposed(dom, id) => [None, None],
        Some("object") => [own("id"), own("name")],
        Some("img") if own("name").is_some() => [own("id"), own("name")],
        Some("embed" | "form" | "iframe" | "img") => [None, own("name")],
        _ => [None, None],
    }
}

/// The elements of the document `doc`, in tree order, but none in a `<template>`'s contents,
/// which are in a fragment of their own.
fn document_tree(dom: &Dom, doc: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = dom.children(doc).iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        let Some(node) = dom.get(id).filter(|n| n.is_element()) else {
            continue;
        };
        out.push(id);
        if !(node.namespace == Namespace::Html && node.tag() == Some("template")) {
            stack.extend(dom.children(id).iter().rev());
        }
    }
    out
}

/// The elements `name` names in the document `doc`, in tree order.
fn document_named(dom: &Dom, doc: NodeId, name: &str) -> Vec<NodeId> {
    if !dom.may_be_named(name) {
        return Vec::new();
    }
    document_tree(dom, doc)
        .into_iter()
        .filter(|id| {
            document_names_of(dom, *id)
                .iter()
                .flatten()
                .any(|n| n == name)
        })
        .collect()
}

/// A document: its named elements by name.
struct DocumentProperties;

impl DocumentProperties {
    fn named(object: &JsObject, name: &JsString, context: &mut Context) -> Rc<Vec<NodeId>> {
        let (Some(doc), Some(name)) = (node(object), property_name(name)) else {
            return Rc::default();
        };
        if !read_dom(context, |dom| dom.may_be_named(&name)) {
            return Rc::default();
        }
        cached(object, &name, context, |dom| {
            document_named(dom, doc, &name)
        })
    }
}

impl LegacyPlatformObject for DocumentProperties {
    const OVERRIDE_BUILTINS: bool = true;
    const NAMED: bool = true;

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let named = Self::named(object, name, context);
        match named.as_slice() {
            [] => Ok(None),
            [one] => {
                let element = wrap(context, *one);
                let frame = read_dom(context, |dom| {
                    dom.get(*one).and_then(|n| n.tag()) == Some("iframe")
                });
                if frame {
                    let window = super::iframe::content_window(&element, &[], context)?;
                    if !window.is_null() {
                        return Ok(Some(window));
                    }
                }
                Ok(Some(element))
            }
            _ => {
                let (Some(doc), Some(name)) = (node(object), property_name(name)) else {
                    return Ok(None);
                };
                Ok(Some(super::live::collection(context, move |dom| {
                    document_named(dom, doc, &name)
                })?))
            }
        }
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(!Self::named(object, name, context).is_empty())
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        let Some(doc) = node(object) else {
            return Ok(Vec::new());
        };
        let names = read_dom(context, |dom| {
            let mut seen = std::collections::HashSet::new();
            let mut names = Vec::new();
            for id in document_tree(dom, doc) {
                for name in document_names_of(dom, id).into_iter().flatten() {
                    if seen.insert(name.clone()) {
                        names.push(name);
                    }
                }
            }
            names
        });
        Ok(names.iter().map(|n| JsString::from(n.as_str())).collect())
    }
}

// ─── Forms ──────────────────────────────────────────────────────────────────────────────────

/// Whether `id` has `name` as its `id` or its `name`.
fn has_name(dom: &Dom, id: NodeId, name: &str) -> bool {
    dom.get_attr(id, "id").as_deref() == Some(name)
        || dom.get_attr(id, "name").as_deref() == Some(name)
}

/// The `<img>`s `form` owns, in tree order.
fn form_images(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    dom.descendants(dom.root_of(form))
        .into_iter()
        .filter(|id| {
            dom.get(*id)
                .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some("img"))
                && dom.form_owner(*id) == Some(form)
        })
        .collect()
}

/// The controls of `form`'s `elements` that `name` names, or else its images that it names.
fn form_candidates(dom: &Dom, form: NodeId, name: &str) -> Vec<NodeId> {
    if !dom.may_be_named(name) {
        return Vec::new();
    }
    let controls: Vec<NodeId> = super::element::form_elements(dom, form)
        .into_iter()
        .filter(|id| has_name(dom, *id, name))
        .collect();
    if !controls.is_empty() {
        return controls;
    }
    form_images(dom, form)
        .into_iter()
        .filter(|id| has_name(dom, *id, name))
        .collect()
}

/// A form: its controls by index, and by name (HTML § 4.10.3).
struct FormProperties;

impl FormProperties {
    /// The controls of the form's `elements`, as that collection last found them.
    fn elements(object: &JsObject, context: &mut Context) -> JsResult<Rc<Vec<NodeId>>> {
        let Some(form) = node(object) else {
            return Ok(Rc::default());
        };
        let elements =
            super::live::form_controls_collection(&object.clone().into(), context, move |dom| {
                super::element::form_elements(dom, form)
            })?;
        Ok(elements
            .as_object()
            .map(|elements| super::live::collection_nodes(&elements, context))
            .unwrap_or_default())
    }

    fn candidates(
        object: &JsObject,
        form: NodeId,
        name: &str,
        context: &mut Context,
    ) -> Rc<Vec<NodeId>> {
        if !read_dom(context, |dom| dom.may_be_named(name)) {
            return Rc::default();
        }
        cached(object, name, context, |dom| {
            form_candidates(dom, form, name)
        })
    }

    /// The control the past names map has for `name`, while it is still the form's.
    fn past(object: &JsObject, form: NodeId, name: &str, context: &Context) -> Option<NodeId> {
        let holder = kept(object, "named properties")?;
        let kept = holder.downcast_ref::<Kept>()?;
        let mut past = kept.past.borrow_mut();
        // A control that has left the form is no longer in its map.
        read_dom(context, |dom| {
            past.retain(|(_, id)| dom.exists(*id) && dom.form_owner(*id) == Some(form));
        });
        past.iter().find(|(n, _)| n == name).map(|(_, id)| *id)
    }

    fn remember(object: &JsObject, name: &str, id: NodeId, context: &mut Context) {
        let holder = kept_of(object, context);
        if let Some(kept) = holder.downcast_ref::<Kept>() {
            let mut past = kept.past.borrow_mut();
            past.retain(|(n, _)| n != name);
            past.push((name.to_owned(), id));
        }
    }
}

impl LegacyPlatformObject for FormProperties {
    const OVERRIDE_BUILTINS: bool = true;
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let count = Self::elements(object, context)?.len();
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let found = Self::elements(object, context)?
            .get(index as usize)
            .copied();
        Ok(found.map_or(JsValue::undefined(), |id| wrap(context, id)))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let (Some(form), Some(name)) = (node(object), property_name(name)) else {
            return Ok(None);
        };
        let candidates = Self::candidates(object, form, &name, context);
        match candidates.as_slice() {
            [] => Ok(Self::past(object, form, &name, context).map(|id| wrap(context, id))),
            [one] => {
                Self::remember(object, &name, *one, context);
                Ok(Some(wrap(context, *one)))
            }
            _ => Ok(Some(super::live::radio_node_list(context, move |dom| {
                form_candidates(dom, form, &name)
            }))),
        }
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let (Some(form), Some(name)) = (node(object), property_name(name)) else {
            return Ok(false);
        };
        Ok(!Self::candidates(object, form, &name, context).is_empty()
            || Self::past(object, form, &name, context).is_some())
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        let Some(form) = node(object) else {
            return Ok(Vec::new());
        };
        let past = {
            let holder = kept_of(object, context);
            holder
                .downcast_ref::<Kept>()
                .map(|kept| kept.past.borrow().clone())
                .unwrap_or_default()
        };
        let names = read_dom(context, |dom| form_names(dom, form, &past));
        Ok(names.iter().map(|n| JsString::from(n.as_str())).collect())
    }
}

/// A form's supported property names (HTML § 4.10.3): its controls' `id`s and `name`s, its
/// images', and its past names, in the tree order of the elements they come from (for one
/// element, `id` before `name`, a control's before an image's, past names last); each once.
fn form_names(dom: &Dom, form: NodeId, past: &[(String, NodeId)]) -> Vec<String> {
    let order: HashMap<NodeId, usize> = dom
        .descendants(dom.root_of(form))
        .into_iter()
        .enumerate()
        .map(|(at, id)| (id, at))
        .collect();
    // (tree position, source, age, name)
    let mut sourced: Vec<(usize, u8, usize, String)> = Vec::new();
    let mut add = |id: NodeId, attribute: &str, source: u8, age: usize| {
        if let Some(value) = dom.get_attr(id, attribute) {
            let at = order.get(&id).copied().unwrap_or(usize::MAX);
            sourced.push((at, source, age, value));
        }
    };
    for id in super::element::form_elements(dom, form) {
        add(id, "id", 0, 0);
        add(id, "name", 1, 0);
    }
    for id in form_images(dom, form) {
        add(id, "id", 2, 0);
        add(id, "name", 2, 0);
    }
    let mut sourced_past: Vec<(usize, u8, usize, String)> = past
        .iter()
        .enumerate()
        .filter(|(_, (_, id))| dom.exists(*id) && dom.form_owner(*id) == Some(form))
        .map(|(age, (name, id))| {
            let at = order.get(id).copied().unwrap_or(usize::MAX);
            (at, 3, age, name.clone())
        })
        .collect();
    sourced.append(&mut sourced_past);
    sourced.sort_by_key(|(at, source, age, _)| (*at, *source, *age));
    let mut seen = std::collections::HashSet::new();
    sourced
        .into_iter()
        .map(|(_, _, _, name)| name)
        .filter(|name| !name.is_empty() && seen.insert(name.clone()))
        .collect()
}

// ─── Selects ────────────────────────────────────────────────────────────────────────────────

/// A select: its options by index, which can be set (HTML § 4.10.7).
struct SelectProperties;

impl LegacyPlatformObject for SelectProperties {
    const INDEXED: bool = true;
    const INDEXED_SETTER: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let Some(select) = node(object) else {
            return Ok(0);
        };
        let count = read_dom(context, |dom| dom.options(select).len());
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some(select) = node(object) else {
            return Ok(JsValue::undefined());
        };
        let found = read_dom(context, |dom| {
            dom.options(select).get(index as usize).copied()
        });
        Ok(found.map_or(JsValue::undefined(), |id| wrap(context, id)))
    }

    fn set_index(
        object: &JsObject,
        index: u32,
        value: JsValue,
        context: &mut Context,
    ) -> JsResult<()> {
        super::live::set_option(object, index, &value, context)
    }
}
