//! `Attr` objects: what `getAttributeNode` and `element.attributes` hand out, and
//! `removeAttributeNode`, which takes one back.
//!
//! An `Attr` here is a snapshot of an attribute: its name and value as they were when it was
//! asked for. What ties it to an element and to the attribute it was taken from is kept in the
//! object's native state, where no script can write it: the element, and a number the DOM gives
//! the attribute until it is removed. Only an object made here has that state, so nothing a
//! script builds passes for an `Attr`.

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsResult, JsString, JsValue, js_string};
use verve::native::{arg, js_text};

use super::node::{read_dom, with_dom};
use super::{Handle, Kind, native_instance, node_of};

/// What the native state holds for an `Attr` that belongs to no element.
const NONE: u32 = u32::MAX;

/// An `Attr`: its name and value as they were when it was asked for, and its element.
pub fn attr_object(
    context: &mut Context,
    owner: &JsValue,
    name: &str,
    value: &str,
    _document: &JsValue,
) -> JsResult<JsValue> {
    let element = node_of(owner).ok();
    let serial = element.map_or(0, |id| with_dom(context, |dom| dom.attr_number(id, name)));
    let attr = native_instance(context, "Attr", Kind::Attr, element.unwrap_or(NONE));
    if let Some(mut handle) = attr.downcast_mut::<Handle>() {
        handle.serial = serial;
    }
    let (prefix, local) = match name.split_once(':') {
        Some((prefix, local)) => (js_text(prefix), local),
        None => (JsValue::null(), name),
    };
    for (key, value) in [
        ("name", js_text(name)),
        ("nodeName", js_text(name)),
        ("localName", js_text(local)),
        ("prefix", prefix),
        ("namespaceURI", JsValue::null()),
        ("value", js_text(value)),
        ("nodeValue", js_text(value)),
        ("textContent", js_text(value)),
        ("specified", true.into()),
        ("nodeType", 2.into()),
        ("ownerElement", owner.clone()),
    ] {
        attr.define_property_or_throw(
            JsString::from(key),
            PropertyDescriptor::builder()
                .value(value)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(attr.into())
}

/// `element.removeAttributeNode(attr)`: removes the attribute and answers the very `Attr` it was
/// given, now without an owner. An `Attr` of another element, one that was already taken off, and
/// one of an attribute that was removed (and perhaps set again since) are a `NotFoundError`;
/// anything that is no `Attr` at all is a `TypeError`.
pub fn remove_attribute_node(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let given = arg(args, 0);
    let attr = given
        .as_object()
        .filter(|o| {
            o.downcast_ref::<Handle>()
                .is_some_and(|h| h.kind == Kind::Attr)
        })
        .ok_or_else(|| {
            verve::native::type_error(
                "Failed to execute 'removeAttributeNode' on 'Element': parameter 1 is not of type 'Attr'.",
            )
        })?;
    let (owner, serial) = attr
        .downcast_ref::<Handle>()
        .map(|h| (h.id, h.serial))
        .unwrap_or((NONE, 0));
    let name = if owner == id {
        read_dom(context, |dom| dom.attribute_numbered(serial))
            .filter(|(element, _)| *element == id)
            .map(|(_, name)| name)
    } else {
        None
    };
    let Some(name) = name else {
        return Err(super::dom_error(
            context,
            "Failed to execute 'removeAttributeNode' on 'Element': The node provided is owned by another element.",
            "NotFoundError",
        ));
    };
    with_dom(context, |dom| dom.remove_attr(id, &name));
    if let Some(mut handle) = attr.downcast_mut::<Handle>() {
        handle.id = NONE;
    }
    attr.set(js_string!("ownerElement"), JsValue::null(), false, context)?;
    Ok(given)
}
