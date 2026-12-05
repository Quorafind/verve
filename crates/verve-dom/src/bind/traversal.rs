//! `NodeFilter`, `NodeIterator` and `TreeWalker`: walking a subtree in tree order, seeing the
//! nodes `whatToShow` names that the filter accepts, as DOM's traversal algorithms say.
//!
//! A `NodeIterator` keeps where it stands in the arena ([`crate::dom::IteratorPoint`]), so that a
//! node removed under it moves it, whoever removes it. A `TreeWalker` keeps its current node
//! itself: removals do not move it. Both read the tree as it is at each step, and both refuse
//! to be walked again from inside their own filter.

use std::sync::{Arc, Mutex};

use boa_engine::heap::HeapVal;
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{self, arg, type_error};

use super::node::{read_dom, wrap};
use super::{Accessor, Method, dom_error, node_of, set};
use crate::dom::{Dom, IteratorPoint, NodeId, NodeKind};
use crate::state::{class_prototype, shared};

const SHOW_ALL: u32 = u32::MAX;
const FILTER_ACCEPT: u16 = 1;
const FILTER_REJECT: u16 = 2;
const FILTER_SKIP: u16 = 3;

/// What a `NodeIterator` or a `TreeWalker` object holds.
#[derive(Trace, JsData)]
struct Walk {
    /// The root's object, held so that the tree under it stays.
    root: HeapVal,
    filter: HeapVal,
    /// A walker's current node's object; an iterator keeps its place in the arena instead.
    current: HeapVal,
    #[boa_heap(ignore)]
    root_id: NodeId,
    #[boa_heap(ignore)]
    what: u32,
    /// Set while the filter runs: walking again from inside it is an error.
    #[boa_heap(ignore)]
    active: bool,
    /// An iterator's slot in the arena's table, and where it gives it back.
    #[boa_heap(ignore)]
    slot: Option<(u32, Arc<Mutex<Vec<u32>>>)>,
}

impl Drop for Walk {
    fn drop(&mut self) {
        if let Some((slot, queue)) = &self.slot
            && let Ok(mut queue) = queue.lock()
        {
            queue.push(*slot);
        }
    }
}

/// The global `NodeFilter` with its constants, and the `NodeIterator` and `TreeWalker` classes.
pub fn install(context: &mut Context) -> JsResult<()> {
    let filter = native::object(context);
    for (key, value) in [
        ("FILTER_ACCEPT", 1.),
        ("FILTER_REJECT", 2.),
        ("FILTER_SKIP", 3.),
        ("SHOW_ALL", f64::from(SHOW_ALL)),
        ("SHOW_ELEMENT", 0x1 as f64),
        ("SHOW_ATTRIBUTE", 0x2 as f64),
        ("SHOW_TEXT", 0x4 as f64),
        ("SHOW_CDATA_SECTION", 0x8 as f64),
        ("SHOW_ENTITY_REFERENCE", 0x10 as f64),
        ("SHOW_ENTITY", 0x20 as f64),
        ("SHOW_PROCESSING_INSTRUCTION", 0x40 as f64),
        ("SHOW_COMMENT", 0x80 as f64),
        ("SHOW_DOCUMENT", 0x100 as f64),
        ("SHOW_DOCUMENT_TYPE", 0x200 as f64),
        ("SHOW_DOCUMENT_FRAGMENT", 0x400 as f64),
        ("SHOW_NOTATION", 0x800 as f64),
    ] {
        set(&filter, key, value, context)?;
    }
    context.register_global_property(
        js_string!("NodeFilter"),
        filter,
        boa_engine::property::Attribute::WRITABLE | boa_engine::property::Attribute::CONFIGURABLE,
    )?;
    super::platform::simple_class(
        context,
        "NodeIterator",
        native::illegal_constructor,
        None,
        ITERATOR_METHODS,
        ITERATOR_ACCESSORS,
        true,
    )?;
    super::platform::simple_class(
        context,
        "TreeWalker",
        native::illegal_constructor,
        None,
        WALKER_METHODS,
        WALKER_ACCESSORS,
        true,
    )?;
    Ok(())
}

/// `document.createNodeIterator(root, whatToShow, filter)`, or `createTreeWalker(…)`.
pub fn create(args: &[JsValue], context: &mut Context, walker: bool) -> JsResult<JsValue> {
    let method = if walker {
        "createTreeWalker"
    } else {
        "createNodeIterator"
    };
    let root = arg(args, 0);
    let root_id = node_of(&root).map_err(|_| {
        type_error(format!(
            "Failed to execute '{method}' on 'Document': parameter 1 is not of type 'Node'."
        ))
    })?;
    let what = match arg(args, 1) {
        what if what.is_undefined() => SHOW_ALL,
        what => what.to_u32(context)?,
    };
    let filter = match arg(args, 2) {
        filter if filter.is_null_or_undefined() => JsValue::null(),
        filter if filter.is_object() => filter,
        _ => {
            return Err(type_error(format!(
                "Failed to execute '{method}' on 'Document': The provided value is not of type 'NodeFilter'."
            )));
        }
    };
    let slot = (!walker).then(|| {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let slot = state.dom.new_iterator(root_id);
        (slot, state.dom.iterator_queue())
    });
    let walk = Walk {
        current: HeapVal::from_js_value(if walker {
            root.clone()
        } else {
            JsValue::undefined()
        }),
        root: HeapVal::from_js_value(root),
        filter: HeapVal::from_js_value(filter),
        root_id,
        what,
        active: false,
        slot,
    };
    let class = if walker { "TreeWalker" } else { "NodeIterator" };
    let prototype = class_prototype(context, class);
    Ok(JsObject::from_proto_and_data_in(prototype, walk, context.heap_mut()).into())
}

fn object_of(this: &JsValue) -> JsResult<JsObject> {
    this.as_object()
        .filter(|o| o.downcast_ref::<Walk>().is_some())
        .ok_or_else(|| type_error("Illegal invocation"))
}

/// One field of the walk `this` is.
fn read<T>(this: &JsValue, f: impl FnOnce(&Walk) -> T) -> JsResult<T> {
    let object = object_of(this)?;
    let walk = object
        .downcast_ref::<Walk>()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    Ok(f(&walk))
}

fn write(object: &JsObject, f: impl FnOnce(&mut Walk)) {
    if let Some(mut walk) = object.downcast_mut::<Walk>() {
        f(&mut walk);
    }
}

/// The bit of `whatToShow` for `id`'s kind of node: its `nodeType` less one.
fn type_bit(dom: &Dom, id: NodeId) -> Option<u32> {
    let node_type = match &dom.get(id)?.kind {
        NodeKind::Element(_) => 1,
        NodeKind::Text(_) => 3,
        NodeKind::ProcessingInstruction { .. } => 7,
        NodeKind::Comment(_) => 8,
        NodeKind::Document => 9,
        NodeKind::Doctype(_) => 10,
        NodeKind::Fragment => 11,
    };
    Some(1 << (node_type - 1))
}

/// DOM's "filter": skip what `whatToShow` leaves out, then ask the filter, if there is one —
/// calling it when it is a function, its `acceptNode` otherwise.
fn filter(object: &JsObject, context: &mut Context, id: NodeId) -> JsResult<u16> {
    let (what, filter, active) = {
        let walk = object
            .downcast_ref::<Walk>()
            .ok_or_else(|| type_error("Illegal invocation"))?;
        (walk.what, walk.filter.to_js_value(), walk.active)
    };
    if active {
        return Err(dom_error(
            context,
            "The filter is already running: a walk cannot go on from inside its own filter.",
            "InvalidStateError",
        ));
    }
    let shown = read_dom(context, |dom| type_bit(dom, id)).is_some_and(|bit| what & bit != 0);
    if !shown {
        return Ok(FILTER_SKIP);
    }
    if filter.is_null() {
        return Ok(FILTER_ACCEPT);
    }
    write(object, |walk| walk.active = true);
    let node = wrap(context, id);
    let answer = ask(&filter, node, context);
    write(object, |walk| walk.active = false);
    Ok(answer?.to_u32(context)? as u16)
}

fn ask(filter: &JsValue, node: JsValue, context: &mut Context) -> JsResult<JsValue> {
    if filter.is_callable() {
        return verve::call(context, filter, &JsValue::undefined(), &[node]);
    }
    let method = filter
        .as_object()
        .map(|o| o.get(js_string!("acceptNode"), context))
        .transpose()?
        .unwrap_or_default();
    if !method.is_callable() {
        return Err(type_error("The NodeFilter has no acceptNode method."));
    }
    verve::call(context, &method, filter, &[node])
}

// ─── NodeIterator ───────────────────────────────────────────────────────────────────────────

const ITERATOR_METHODS: &[Method] = &[
    ("nextNode", 0, |this, _, cx| traverse(this, cx, true)),
    ("previousNode", 0, |this, _, cx| traverse(this, cx, false)),
    ("detach", 0, |_, _, _| Ok(JsValue::undefined())),
];

const ITERATOR_ACCESSORS: &[Accessor] = &[
    (
        "root",
        Some(|this, _, _| read(this, |w| w.root.to_js_value())),
        None,
    ),
    (
        "referenceNode",
        Some(|this, _, cx| {
            let point = point_of(this, cx)?;
            Ok(point.map_or(JsValue::null(), |p| wrap(cx, p.reference)))
        }),
        None,
    ),
    (
        "pointerBeforeReferenceNode",
        Some(|this, _, cx| Ok(point_of(this, cx)?.is_none_or(|p| p.before).into())),
        None,
    ),
    (
        "whatToShow",
        Some(|this, _, _| read(this, |w| JsValue::from(w.what))),
        None,
    ),
    (
        "filter",
        Some(|this, _, _| read(this, |w| w.filter.to_js_value())),
        None,
    ),
];

fn point_of(this: &JsValue, context: &Context) -> JsResult<Option<IteratorPoint>> {
    let slot = read(this, |w| w.slot.as_ref().map(|(slot, _)| *slot))?
        .ok_or_else(|| type_error("Illegal invocation: not a NodeIterator"))?;
    Ok(read_dom(context, |dom| dom.iterator(slot)))
}

/// DOM's "traverse" of a `NodeIterator`: from where it stands, to the next (or previous) node
/// of its root's subtree the filter accepts; it moves only when it finds one.
fn traverse(this: &JsValue, context: &mut Context, next: bool) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let slot = read(this, |w| w.slot.as_ref().map(|(slot, _)| *slot))?
        .ok_or_else(|| type_error("Illegal invocation: not a NodeIterator"))?;
    let Some(IteratorPoint {
        root,
        mut reference,
        mut before,
    }) = read_dom(context, |dom| dom.iterator(slot))
    else {
        return Ok(JsValue::null());
    };
    loop {
        if next {
            if before {
                before = false;
            } else {
                match read_dom(context, |dom| following(dom, reference, root)) {
                    Some(node) => reference = node,
                    None => return Ok(JsValue::null()),
                }
            }
        } else if before {
            match read_dom(context, |dom| preceding(dom, reference, root)) {
                Some(node) => reference = node,
                None => return Ok(JsValue::null()),
            }
        } else {
            before = true;
        }
        if filter(&object, context, reference)? == FILTER_ACCEPT {
            break;
        }
    }
    shared(context).borrow_mut().dom.set_iterator(
        slot,
        IteratorPoint {
            root,
            reference,
            before,
        },
    );
    Ok(wrap(context, reference))
}

/// The node after `node` in tree order, inside `root`.
fn following(dom: &Dom, node: NodeId, root: NodeId) -> Option<NodeId> {
    if let Some(first) = dom.children(node).first() {
        return Some(*first);
    }
    let mut at = node;
    loop {
        if at == root {
            return None;
        }
        if let Some(next) = dom.sibling(at, 1, false) {
            return Some(next);
        }
        at = dom.parent(at)?;
    }
}

/// The node before `node` in tree order, inside `root`.
fn preceding(dom: &Dom, node: NodeId, root: NodeId) -> Option<NodeId> {
    if node == root {
        return None;
    }
    match dom.sibling(node, -1, false) {
        Some(previous) => Some(dom.last_inclusive_descendant(previous)),
        None => dom.parent(node),
    }
}

// ─── TreeWalker ─────────────────────────────────────────────────────────────────────────────

const WALKER_METHODS: &[Method] = &[
    ("parentNode", 0, walker_parent),
    ("firstChild", 0, |this, _, cx| children(this, cx, true)),
    ("lastChild", 0, |this, _, cx| children(this, cx, false)),
    ("nextSibling", 0, |this, _, cx| siblings(this, cx, true)),
    ("previousSibling", 0, |this, _, cx| {
        siblings(this, cx, false)
    }),
    ("nextNode", 0, walker_next),
    ("previousNode", 0, walker_previous),
];

const WALKER_ACCESSORS: &[Accessor] = &[
    (
        "root",
        Some(|this, _, _| read(this, |w| w.root.to_js_value())),
        None,
    ),
    (
        "whatToShow",
        Some(|this, _, _| read(this, |w| JsValue::from(w.what))),
        None,
    ),
    (
        "filter",
        Some(|this, _, _| read(this, |w| w.filter.to_js_value())),
        None,
    ),
    (
        "currentNode",
        Some(|this, _, _| read(this, |w| w.current.to_js_value())),
        Some(|this, args, _| {
            let node = arg(args, 0);
            node_of(&node).map_err(|_| {
                type_error(
                    "Failed to set the 'currentNode' property on 'TreeWalker': The provided value is not of type 'Node'.",
                )
            })?;
            write(&object_of(this)?, |w| {
                w.current = HeapVal::from_js_value(node)
            });
            Ok(JsValue::undefined())
        }),
    ),
];

fn current_of(object: &JsObject) -> JsResult<(NodeId, NodeId)> {
    let walk = object
        .downcast_ref::<Walk>()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    if walk.slot.is_some() {
        return Err(type_error("Illegal invocation: not a TreeWalker"));
    }
    Ok((node_of(&walk.current.to_js_value())?, walk.root_id))
}

/// Makes `id` the walker's current node and answers it.
fn land(object: &JsObject, context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let node = wrap(context, id);
    write(object, |w| w.current = HeapVal::from_js_value(node.clone()));
    Ok(node)
}

fn walker_parent(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let (mut node, root) = current_of(&object)?;
    while node != root {
        let Some(parent) = read_dom(context, |dom| dom.parent(node)) else {
            break;
        };
        node = parent;
        if filter(&object, context, node)? == FILTER_ACCEPT {
            return land(&object, context, node);
        }
    }
    Ok(JsValue::null())
}

/// DOM's "traverse children": the first (or last) child the filter accepts, looking into the
/// children of a skipped one.
fn children(this: &JsValue, context: &mut Context, first: bool) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let (current, root) = current_of(&object)?;
    let end = |dom: &Dom, id: NodeId| {
        let children = dom.children(id);
        if first {
            children.first().copied()
        } else {
            children.last().copied()
        }
    };
    let step = |dom: &Dom, id: NodeId| dom.sibling(id, if first { 1 } else { -1 }, false);
    let mut at = read_dom(context, |dom| end(dom, current));
    'nodes: while let Some(node) = at {
        let result = filter(&object, context, node)?;
        if result == FILTER_ACCEPT {
            return land(&object, context, node);
        }
        if result == FILTER_SKIP
            && let Some(child) = read_dom(context, |dom| end(dom, node))
        {
            at = Some(child);
            continue;
        }
        let mut node = node;
        loop {
            if let Some(sibling) = read_dom(context, |dom| step(dom, node)) {
                at = Some(sibling);
                continue 'nodes;
            }
            let parent = read_dom(context, |dom| dom.parent(node));
            match parent {
                Some(parent) if parent != root && parent != current => node = parent,
                _ => return Ok(JsValue::null()),
            }
        }
    }
    Ok(JsValue::null())
}

/// DOM's "traverse siblings": the next (or previous) sibling the filter accepts, looking into
/// skipped ones, and on up through parents the filter does not accept.
fn siblings(this: &JsValue, context: &mut Context, next: bool) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let (mut node, root) = current_of(&object)?;
    if node == root {
        return Ok(JsValue::null());
    }
    let step = |dom: &Dom, id: NodeId| dom.sibling(id, if next { 1 } else { -1 }, false);
    let end = |dom: &Dom, id: NodeId| {
        let children = dom.children(id);
        if next {
            children.first().copied()
        } else {
            children.last().copied()
        }
    };
    loop {
        let mut sibling = read_dom(context, |dom| step(dom, node));
        while let Some(at) = sibling {
            node = at;
            let result = filter(&object, context, node)?;
            if result == FILTER_ACCEPT {
                return land(&object, context, node);
            }
            sibling = read_dom(context, |dom| end(dom, node));
            if result == FILTER_REJECT || sibling.is_none() {
                sibling = read_dom(context, |dom| step(dom, node));
            }
        }
        match read_dom(context, |dom| dom.parent(node)) {
            Some(parent) if parent != root => node = parent,
            _ => return Ok(JsValue::null()),
        }
        if filter(&object, context, node)? == FILTER_ACCEPT {
            return Ok(JsValue::null());
        }
    }
}

/// DOM's `previousNode()`: the last node before the current one the filter accepts, a
/// rejected node's subtree left out.
fn walker_previous(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let (mut node, root) = current_of(&object)?;
    while node != root {
        let mut sibling = read_dom(context, |dom| dom.sibling(node, -1, false));
        while let Some(at) = sibling {
            node = at;
            let mut result = filter(&object, context, node)?;
            while result != FILTER_REJECT
                && let Some(last) = read_dom(context, |dom| dom.children(node).last().copied())
            {
                node = last;
                result = filter(&object, context, node)?;
            }
            if result == FILTER_ACCEPT {
                return land(&object, context, node);
            }
            sibling = read_dom(context, |dom| dom.sibling(node, -1, false));
        }
        let parent = read_dom(context, |dom| dom.parent(node));
        let Some(parent) = parent.filter(|_| node != root) else {
            return Ok(JsValue::null());
        };
        node = parent;
        if filter(&object, context, node)? == FILTER_ACCEPT {
            return land(&object, context, node);
        }
    }
    Ok(JsValue::null())
}

/// DOM's `nextNode()`: the first node after the current one the filter accepts, a rejected
/// node's subtree left out.
fn walker_next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let object = object_of(this)?;
    let (mut node, root) = current_of(&object)?;
    let mut result = FILTER_ACCEPT;
    loop {
        while result != FILTER_REJECT
            && let Some(first) = read_dom(context, |dom| dom.children(node).first().copied())
        {
            node = first;
            result = filter(&object, context, node)?;
            if result == FILTER_ACCEPT {
                return land(&object, context, node);
            }
        }
        let mut temporary = Some(node);
        let mut found = None;
        while let Some(at) = temporary {
            if at == root {
                return Ok(JsValue::null());
            }
            if let Some(sibling) = read_dom(context, |dom| dom.sibling(at, 1, false)) {
                found = Some(sibling);
                break;
            }
            temporary = read_dom(context, |dom| dom.parent(at));
        }
        let Some(sibling) = found else {
            return Ok(JsValue::null());
        };
        node = sibling;
        result = filter(&object, context, node)?;
        if result == FILTER_ACCEPT {
            return land(&object, context, node);
        }
    }
}
