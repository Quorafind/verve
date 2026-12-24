//! Collections of nodes: the `NodeList`s of `childNodes` and `querySelectorAll`, the
//! `HTMLCollection`s of `children`, `getElementsByTagName`, `form.elements`, `select.options`…
//!
//! Each is a WebIDL legacy platform object (boa's `LegacyPlatformObject`, see [`kinds`]): its
//! indices, and an `HTMLCollection`'s names of its elements, are its own properties, which the
//! tree decides when they are asked for. A live one carries the query that finds its nodes and
//! keeps what it found until the arena's `revision` moves, so reading `length` in a loop costs
//! one query per change, not one per read; a static one (`querySelectorAll`'s) holds its nodes.

mod classes;
mod kinds;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use boa_engine::heap::{HeapObj, HeapRefCell};
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue};
use boa_heap::Trace;

pub(super) use classes::install;
pub(in crate::bind) use classes::{set_length, set_option};

use super::node::read_dom;
use crate::dom::{Dom, Namespace, NodeId};
use crate::fxhash::FxHashSet;
use crate::state::shared;

type Query = Rc<dyn Fn(&Dom) -> Vec<NodeId>>;

/// Where a collection's nodes come from.
enum Nodes {
    /// Found by `query`, kept with the arena's `revision` they were found at.
    Live {
        query: Query,
        found: RefCell<Option<(u64, Rc<Vec<NodeId>>)>>,
    },
    /// Found once, when the collection was made.
    Fixed(Rc<Vec<NodeId>>),
}

/// What a collection object holds.
#[derive(Trace, JsData)]
pub(super) struct Collection {
    #[boa_heap(ignore)]
    nodes: Nodes,
    /// What the collection is of, when it passes calls on to it: an `HTMLOptionsCollection`'s
    /// `<select>`.
    owner: Option<HeapObj>,
    /// Existing or lazily accessed JS node wrappers kept alive by a static list so expandos and
    /// event listeners on detached nodes survive GC while the list is reachable.
    held: HeapRefCell<Vec<HeapObj>>,
    /// Node ids already recorded in `held`, allocated lazily on first indexed access or when
    /// pre-existing wrappers are retained.
    #[boa_heap(ignore)]
    held_ids: RefCell<Option<FxHashSet<NodeId>>>,
}

impl Collection {
    /// Retains a lazily wrapped node object on a static list so its JS wrapper (and any expandos
    /// or listeners added to it) stays alive while the list does.
    pub(super) fn retain_fixed_wrapper(&self, id: NodeId, value: &JsValue) {
        if !matches!(self.nodes, Nodes::Fixed(_)) {
            return;
        }
        let Some(object) = value.as_object() else {
            return;
        };
        let mut ids = self.held_ids.borrow_mut();
        let set = ids.get_or_insert_with(FxHashSet::default);
        if set.insert(id) {
            self.held.borrow_mut().push(HeapObj::from(object));
        }
    }
    /// The nodes now: a live collection's found again only if the tree changed since it was
    /// last asked.
    fn nodes(&self, context: &Context) -> Rc<Vec<NodeId>> {
        match &self.nodes {
            Nodes::Fixed(nodes) => nodes.clone(),
            Nodes::Live { query, found } => {
                let revision = read_dom(context, |dom| dom.revision);
                let mut found = found.borrow_mut();
                match &*found {
                    Some((seen, nodes)) if *seen == revision => nodes.clone(),
                    _ => {
                        let nodes = Rc::new(read_dom(context, |dom| query(dom)));
                        *found = Some((revision, nodes.clone()));
                        nodes
                    }
                }
            }
        }
    }
}

/// The interfaces a collection can be.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    NodeList,
    RadioNodeList,
    HtmlCollection,
    AllCollection,
    OptionsCollection,
    FormControlsCollection,
}

impl Kind {
    fn class(self) -> &'static str {
        match self {
            Kind::NodeList => "NodeList",
            Kind::RadioNodeList => "RadioNodeList",
            Kind::HtmlCollection => "HTMLCollection",
            Kind::AllCollection => "HTMLAllCollection",
            Kind::OptionsCollection => "HTMLOptionsCollection",
            Kind::FormControlsCollection => "HTMLFormControlsCollection",
        }
    }
}

fn make(context: &mut Context, kind: Kind, nodes: Nodes, owner: Option<JsObject>) -> JsValue {
    let prototype = crate::state::class_prototype(context, kind.class());
    let (held, held_ids) = match &nodes {
        Nodes::Fixed(ids) if !ids.is_empty() => {
            let world = verve::object_world(context, verve::current_world(context));
            let state = shared(context);
            let mut state = state.borrow_mut();
            state.pin_node_list(Rc::downgrade(ids));
            let mut kept = Vec::new();
            let mut kept_ids: Option<FxHashSet<NodeId>> = None;
            if !state.wrappers.is_empty() {
                for &id in ids.iter() {
                    if let Some(obj) = state.wrappers.get(&(world, id)).and_then(|w| w.upgrade()) {
                        let set = kept_ids.get_or_insert_with(FxHashSet::default);
                        if set.insert(id) {
                            kept.push(HeapObj::from(obj));
                        }
                    }
                }
            }
            (kept, kept_ids)
        }
        _ => (Vec::new(), None),
    };
    let owner = owner.map(HeapObj::from);
    let data = Collection {
        nodes,
        owner,
        held: HeapRefCell::new(held),
        held_ids: RefCell::new(held_ids),
    };
    kinds::collection_object(kind, prototype, data, context.heap_mut()).into()
}

fn live(query: Query) -> Nodes {
    Nodes::Live {
        query,
        found: RefCell::default(),
    }
}

/// A `NodeList` that follows the tree: `query` is asked whenever the tree has changed.
pub fn node_list(
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    Ok(make(context, Kind::NodeList, live(Rc::new(query)), None))
}

/// A `NodeList` of `ids` as they are now: what `querySelectorAll` answers.
pub fn static_node_list(context: &mut Context, ids: Vec<NodeId>) -> JsValue {
    make(context, Kind::NodeList, Nodes::Fixed(Rc::new(ids)), None)
}

/// A `RadioNodeList` that follows the tree: what a form and its `elements` answer for a name
/// more than one control has.
pub fn radio_node_list(
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsValue {
    make(context, Kind::RadioNodeList, live(Rc::new(query)), None)
}

/// An `HTMLCollection` that follows the tree.
pub fn collection(
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    Ok(make(
        context,
        Kind::HtmlCollection,
        live(Rc::new(query)),
        None,
    ))
}

/// `document.all`, the same each time: all elements in the document as an `HTMLAllCollection`.
pub fn all_collection(
    this: &JsValue,
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    same_object(this, "all", context, |context| {
        Ok(make(
            context,
            Kind::AllCollection,
            live(Rc::new(query)),
            None,
        ))
    })
}

/// `select.options`, the same each time: the select's options, live, as an
/// `HTMLOptionsCollection`, which keeps the select for what it passes on to it
/// (`selectedIndex`, `add()`, `remove()`, setting an index or `length`).
pub fn options_collection(
    this: &JsValue,
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    same_object(this, "options", context, |context| {
        let owner = this.as_object();
        Ok(make(
            context,
            Kind::OptionsCollection,
            live(Rc::new(query)),
            owner,
        ))
    })
}

/// `form.elements`, the same each time: the form's listed controls, live, as an
/// `HTMLFormControlsCollection`.
pub fn form_controls_collection(
    this: &JsValue,
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    same_object(this, "elements", context, |context| {
        Ok(make(
            context,
            Kind::FormControlsCollection,
            live(Rc::new(query)),
            None,
        ))
    })
}

/// `name` as a property name that may name elements: the empty string names none, nor does a
/// string with a lone surrogate, which no attribute value can hold.
pub(in crate::bind) fn property_name(name: &boa_engine::JsString) -> Option<String> {
    name.to_std_string().ok().filter(|name| !name.is_empty())
}

/// The nodes of the collection `object` now; none for an object that is no collection.
pub(in crate::bind) fn collection_nodes(object: &JsObject, context: &Context) -> Rc<Vec<NodeId>> {
    kinds::nodes(object, context)
}

/// [`collection`], the same one each time `this` is asked for `key`.
pub fn same_collection(
    this: &JsValue,
    key: &'static str,
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    same_object(this, key, context, |context| collection(context, query))
}

/// [`node_list`], the same one each time `this` is asked for `key`.
pub fn same_node_list(
    this: &JsValue,
    key: &'static str,
    context: &mut Context,
    query: impl Fn(&Dom) -> Vec<NodeId> + 'static,
) -> JsResult<JsValue> {
    same_object(this, key, context, |context| node_list(context, query))
}

/// The object `[SameObject]` says: made the first time `this` (a node's object) is asked for
/// `key`, then kept with it, so `el.childNodes === el.childNodes`. It is kept out of the node's
/// properties: a form's own property names are its controls' indices and nothing else.
pub fn same_object(
    this: &JsValue,
    key: &'static str,
    context: &mut Context,
    make: impl FnOnce(&mut Context) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    let Some(owner) = this.as_object() else {
        return make(context);
    };
    if let Some(kept) = verve::dom_events::kept(&owner, key) {
        return Ok(kept.into());
    }
    let made = make(context)?;
    if let Some(object) = made.as_object() {
        if let Some(collection) = object.downcast_ref::<Collection>() {
            collection
                .held
                .borrow_mut()
                .push(HeapObj::from(owner.clone()));
        }
        verve::dom_events::keep(&owner, key, object);
    }
    Ok(made)
}

/// Whether `id` has `name` as its `id`, or, an HTML element, as its `name`: what names an
/// element in an `HTMLCollection`.
fn has_name(dom: &Dom, id: NodeId, name: &str) -> bool {
    dom.get_attr(id, "id").as_deref() == Some(name)
        || (dom.get(id).is_some_and(|n| n.namespace == Namespace::Html)
            && dom.get_attr(id, "name").as_deref() == Some(name))
}

/// The first of `nodes` whose `id` is `name`, or for an HTML element whose `name` is:
/// `namedItem`. The empty string names nothing.
pub fn named_item(context: &Context, nodes: &[NodeId], name: &str) -> Option<NodeId> {
    if name.is_empty() {
        return None;
    }
    read_dom(context, |dom| {
        if !dom.may_be_named(name) {
            return None;
        }
        nodes.iter().copied().find(|id| has_name(dom, *id, name))
    })
}

/// The names an `HTMLCollection` of `nodes` has as properties, in order: each element's `id`,
/// then, an HTML element's, its `name`; each once, none empty.
fn supported_names(dom: &Dom, nodes: &[NodeId]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for id in nodes {
        let html = dom.get(*id).is_some_and(|n| n.namespace == Namespace::Html);
        let own = [
            dom.get_attr(*id, "id"),
            html.then(|| dom.get_attr(*id, "name")).flatten(),
        ];
        for name in own.into_iter().flatten() {
            if !name.is_empty() && seen.insert(name.clone()) {
                names.push(name);
            }
        }
    }
    names
}
