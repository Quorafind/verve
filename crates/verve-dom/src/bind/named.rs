//! Named access on the window: `<div id=box>` is `box` to a script, and `<iframe name=f>` is
//! `f`, the frame's window (HTML § 7.2.2.3).
//!
//! The names live on a WebIDL `WindowProperties` legacy platform object between
//! `Window.prototype` and `EventTarget.prototype`, so the window's own properties,
//! `Window.prototype`'s, `EventTarget.prototype`'s and `Object.prototype`'s all come first: a
//! `var box` or an `addEventListener` is never an element. What was found is kept until the tree
//! changes (the arena's `revision`), so a script that asks `typeof x` in a loop walks the
//! document once.

use std::cell::RefCell;
use std::collections::HashMap;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsSymbol, JsValue, object::LegacyPlatformObject,
    property::PropertyDescriptor,
};
use boa_heap::Trace;

use super::node::{read_dom, wrap};
use crate::dom::{Dom, Namespace, NodeId};

/// The most names kept between two changes of the tree; past it the list starts again.
const KEPT: usize = 1024;

/// What a name is on the window.
#[derive(Clone)]
enum Named {
    /// A frame's window, by the frame's `name`: before any element.
    Frame(NodeId),
    /// The elements with the name as `id`, or as `name` for those whose names count, in tree
    /// order; one is the element, more are a collection.
    Elements(Vec<NodeId>),
}

/// Internal state of `WindowProperties`: the document and per-revision lookup cache.
#[derive(Trace, JsData)]
struct WindowNames {
    /// The document of the window whose names these are: the window's own, or a frame's.
    #[boa_heap(ignore)]
    document: NodeId,
    #[boa_heap(ignore)]
    found: RefCell<Found>,
}

/// What each name was found to be, and the arena's `revision` it was found at.
type Found = (u64, HashMap<Box<str>, Option<Named>>);

struct WindowProperties;

impl LegacyPlatformObject for WindowProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let Some(names) = object.downcast_ref::<WindowNames>() else {
            return Ok(0);
        };
        let state = crate::state::shared(context);
        let state = state.borrow();
        Ok(
            u32::try_from(super::frames::child_frames(&state, names.document).len())
                .unwrap_or(u32::MAX),
        )
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some(frame) = frame_at(object, index, context) else {
            return Ok(JsValue::undefined());
        };
        let element = wrap(context, frame);
        super::iframe::content_window(&element, &[], context)
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(found(object, &name.to_std_string_escaped(), context).is_some())
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let name = name.to_std_string_escaped();
        Ok(match found(object, &name, context) {
            None => None,
            Some(Named::Frame(frame)) => {
                let element = wrap(context, frame);
                Some(super::iframe::content_window(&element, &[], context)?)
            }
            Some(Named::Elements(elements)) if elements.len() == 1 => {
                Some(wrap(context, elements[0]))
            }
            Some(Named::Elements(_)) => {
                let document = object
                    .downcast_ref::<WindowNames>()
                    .map_or_else(|| read_dom(context, |dom| dom.document), |n| n.document);
                Some(super::live::collection(context, move |dom| {
                    match lookup(dom, document, &name) {
                        Some(Named::Elements(elements)) => elements,
                        _ => Vec::new(),
                    }
                })?)
            }
        })
    }
}

/// Puts the names' object in the window's prototype chain, under `Window.prototype`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let window = crate::state::class_prototype(context, "Window");
    let parent = window.prototype();
    let names = WindowNames {
        document: super::frames::window_document(context),
        found: RefCell::default(),
    };
    let object = JsObject::from_proto_and_data_legacy_platform_in::<WindowProperties, _, _>(
        parent,
        names,
        context.heap_mut(),
    );
    object.define_property_or_throw(
        JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(JsString::from("WindowProperties"))
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    window.set_prototype_in(Some(object), context.heap_mut());
    Ok(())
}

/// The `<iframe>` of the window's `index`th frame (`window[0]`, `frames[1]`), if it has one.
fn frame_at(target: &JsObject, index: u32, context: &Context) -> Option<NodeId> {
    let document = target.downcast_ref::<WindowNames>()?.document;
    let state = crate::state::shared(context);
    let state = state.borrow();
    super::frames::child_frames(&state, document)
        .get(usize::try_from(index).ok()?)
        .copied()
}

/// What `name` is on the window, from what was found since the tree last changed.
fn found(target: &JsObject, name: &str, context: &Context) -> Option<Named> {
    if name.is_empty() {
        return None;
    }
    let names = target.downcast_ref::<WindowNames>()?;
    let revision = read_dom(context, |dom| dom.revision);
    let mut found = names.found.borrow_mut();
    if found.0 != revision || found.1.len() >= KEPT {
        *found = (revision, HashMap::new());
    }
    if let Some(known) = found.1.get(name) {
        return known.clone();
    }
    let document = names.document;
    let named = read_dom(context, |dom| lookup(dom, document, name));
    found.1.insert(name.into(), named.clone());
    named
}

/// The elements whose `name` attribute names them on the window (besides any element's `id`).
const NAMED_BY_NAME: [&str; 4] = ["embed", "form", "img", "object"];

/// What `name` is in the window's document `document`, walking it in tree order.
fn lookup(dom: &Dom, document: NodeId, name: &str) -> Option<Named> {
    let mut elements = Vec::new();
    for id in dom.descendants(document) {
        let Some(node) = dom.get(id) else {
            continue;
        };
        let by_name = node.attr("name") == Some(name);
        let html = node.namespace == Namespace::Html;
        if by_name && html && node.tag() == Some("iframe") {
            return Some(Named::Frame(id));
        }
        if node.attr("id") == Some(name)
            || (by_name && html && node.tag().is_some_and(|tag| NAMED_BY_NAME.contains(&tag)))
        {
            elements.push(id);
        }
    }
    (!elements.is_empty()).then_some(Named::Elements(elements))
}
