//! Named access on the window: `<div id=box>` is `box` to a script, and `<iframe name=f>` is
//! `f`, the frame's window (HTML § 7.2.2.3).
//!
//! The names live on an object between `Window.prototype` and `EventTarget.prototype`, as the
//! HTML standard's `WindowProperties` does, so the window's own properties, `Window.prototype`'s,
//! `EventTarget.prototype`'s and `Object.prototype`'s all come first: a `var box` or an
//! `addEventListener` is never an element. It is a `Proxy` whose traps look the name up in the
//! document; what was found is kept until the tree changes (the arena's `revision`), so a script
//! that asks `typeof x` in a loop walks the document once.

use std::cell::RefCell;
use std::collections::HashMap;

use boa_engine::heap::HeapObj;
use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsSymbol, JsValue,
    object::builtins::JsProxyBuilder,
    property::{PropertyDescriptor, PropertyKey},
};
use boa_heap::Trace;
use verve::native::arg;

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

/// The hidden target of the names' `Proxy`: what it found, and `Reflect.get` as it was.
#[derive(Trace, JsData)]
struct WindowNames {
    reflect_get: HeapObj,
    /// The document of the window whose names these are: the window's own, or a frame's.
    #[boa_heap(ignore)]
    document: NodeId,
    #[boa_heap(ignore)]
    found: RefCell<Found>,
}

/// What each name was found to be, and the arena's `revision` it was found at.
type Found = (u64, HashMap<Box<str>, Option<Named>>);

/// Puts the names' object in the window's prototype chain, under `Window.prototype`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let window = crate::state::class_prototype(context, "Window");
    let parent = window.prototype();
    // Taken before any script runs, so a page's own `Reflect.get` is not the one called.
    let reflect = context
        .global_object()
        .get(JsString::from("Reflect"), context)?;
    let reflect_get = reflect
        .as_object()
        .map(|reflect| reflect.get(JsString::from("get"), context))
        .transpose()?
        .and_then(|get| get.as_object())
        .ok_or_else(|| boa_engine::JsNativeError::typ().with_message("no Reflect.get"))?;
    let names = WindowNames {
        reflect_get: HeapObj::from(reflect_get),
        document: super::frames::window_document(context),
        found: RefCell::default(),
    };
    let target = JsObject::from_proto_and_data_in(parent, names, context.heap_mut());
    target.define_property_or_throw(
        JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(JsString::from("WindowProperties"))
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    let proxy = JsProxyBuilder::new(target)
        .get(trap_get)
        .has(trap_has)
        .build(context)?;
    window.set_prototype_in(Some(proxy.into()), context.heap_mut());
    Ok(())
}

fn target_of(args: &[JsValue]) -> JsResult<JsObject> {
    arg(args, 0).as_object().ok_or_else(|| {
        boa_engine::JsNativeError::typ()
            .with_message("no target")
            .into()
    })
}

fn trap_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = target_of(args)?;
    let key = arg(args, 1).to_property_key(context)?;
    // Whatever `EventTarget.prototype` or `Object.prototype` has comes before a name.
    if !target.has_property(key.clone(), context)?
        && let Some(value) = value_of(&target, &key, context)?
    {
        return Ok(value);
    }
    let reflect_get = target
        .downcast_ref::<WindowNames>()
        .map(|names| names.reflect_get.to_js_object())
        .ok_or_else(|| boa_engine::JsNativeError::typ().with_message("no names"))?;
    reflect_get.call(
        &JsValue::undefined(),
        &[target.into(), arg(args, 1), arg(args, 2)],
        context,
    )
}

fn trap_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = target_of(args)?;
    let key = arg(args, 1).to_property_key(context)?;
    if target.has_property(key.clone(), context)? {
        return Ok(true.into());
    }
    if let PropertyKey::Index(index) = &key {
        return Ok(frame_at(&target, index.get(), context).is_some().into());
    }
    let PropertyKey::String(name) = &key else {
        return Ok(false.into());
    };
    Ok(found(&target, &name.to_std_string_escaped(), context)
        .is_some()
        .into())
}

/// What `key` names on the window, if anything.
fn value_of(
    target: &JsObject,
    key: &PropertyKey,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    if let PropertyKey::Index(index) = key {
        return match frame_at(target, index.get(), context) {
            Some(frame) => {
                let element = wrap(context, frame);
                super::iframe::content_window(&element, &[], context).map(Some)
            }
            None => Ok(None),
        };
    }
    let PropertyKey::String(name) = key else {
        return Ok(None);
    };
    let name = name.to_std_string_escaped();
    Ok(match found(target, &name, context) {
        None => None,
        Some(Named::Frame(frame)) => {
            let element = wrap(context, frame);
            Some(super::iframe::content_window(&element, &[], context)?)
        }
        Some(Named::Elements(elements)) if elements.len() == 1 => Some(wrap(context, elements[0])),
        Some(Named::Elements(_)) => {
            let document = target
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
