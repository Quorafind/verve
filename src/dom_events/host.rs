//! Host targets: the objects of a host's nodes, which the host knows by a number, keeps other
//! objects alive with, and may make WebIDL legacy platform objects (a document, a `<form>`, a
//! `<select>`).

use boa_engine::heap::{Heap, HeapObj};
use boa_engine::{JsObject, object::LegacyPlatformObject};
use boa_heap::Trace;

use super::{Kind, TargetData};

/// A new target on `prototype` that a host knows by `id` — a node of its document — allocated in
/// `heap`. See [`host_id`] and [`hold`].
pub fn host_target_in(prototype: JsObject, id: u64, heap: &mut Heap) -> JsObject {
    let data = host_data(id, None, heap);
    JsObject::from_proto_and_data_in(prototype, data, heap)
}

/// [`host_target_in`] for a node that has an object in another world already: `sibling`, which
/// the new one shares its listeners with, as every world's objects for a node hear the same
/// events.
pub fn host_target_beside_in(
    prototype: JsObject,
    id: u64,
    sibling: &JsObject,
    heap: &mut Heap,
) -> JsObject {
    let data = host_data(id, Some(sibling), heap);
    JsObject::from_proto_and_data_in(prototype, data, heap)
}

/// A host target's data: its own listeners, or those of `sibling`, its node's object in another
/// world.
fn host_data(id: u64, sibling: Option<&JsObject>, heap: &mut Heap) -> TargetData {
    let kind = Kind::Host {
        id,
        held: Vec::new(),
        kept: Vec::new(),
    };
    match sibling.and_then(|sibling| sibling.downcast_ref::<TargetData>()) {
        Some(sibling) => sibling.sharing(kind),
        None => TargetData::new(kind, heap),
    }
}

/// The number a host target was made with, when `object` is one.
pub fn host_id(object: &JsObject) -> Option<u64> {
    let data = object.downcast_ref::<TargetData>()?;
    match &*data.kind.borrow() {
        Kind::Host { id, .. } => Some(*id),
        _ => None,
    }
}

/// Changes what a host target keeps alive with it. Does nothing for any other object.
///
/// `f` gets the list itself, not rooted copies of it: a node with many children calls this once
/// for each, and copying the list each time would make that quadratic.
pub fn hold(object: &JsObject, f: impl FnOnce(&mut Vec<HeapObj>)) {
    // `downcast_mut` records the write for the generational collector.
    if let Some(data) = object.downcast_mut::<TargetData>()
        && let Kind::Host { held, .. } = &mut *data.kind.borrow_mut()
    {
        f(held);
    }
}

/// [`host_target`] (or [`host_target_beside`], given a `sibling`) for a node whose object is a
/// WebIDL legacy platform object: a document, a `<form>`, a `<select>`, whose indexed and named
/// properties `H` gives.
pub fn legacy_host_target_in<H: LegacyPlatformObject>(
    prototype: JsObject,
    id: u64,
    sibling: Option<&JsObject>,
    heap: &mut Heap,
) -> JsObject {
    let data = host_data(id, sibling, heap);
    JsObject::from_proto_and_data_legacy_platform_in::<H, _, _>(prototype, data, heap)
}

/// An object a host target keeps for one of its `[SameObject]` attributes.
#[derive(Trace)]
pub(crate) struct Kept {
    #[boa_heap(ignore)]
    key: &'static str,
    object: HeapObj,
}

/// The object the host target `object` keeps for `key`, if it keeps one: what a `[SameObject]`
/// attribute (`childNodes`, `form.elements`) answered the first time. Kept here rather than as a
/// property, so a script never sees it among the object's own properties.
pub fn kept(object: &JsObject, key: &'static str) -> Option<JsObject> {
    let data = object.downcast_ref::<TargetData>()?;
    match &*data.kind.borrow() {
        Kind::Host { kept, .. } => kept
            .iter()
            .find(|kept| kept.key == key)
            .map(|kept| kept.object.to_js_object()),
        _ => None,
    }
}

/// Keeps `value` with the host target `object` as what it answers for `key`: see [`kept`]. Does
/// nothing for any other object.
pub fn keep(object: &JsObject, key: &'static str, value: JsObject) {
    // `downcast_mut` records the write for the generational collector.
    if let Some(data) = object.downcast_mut::<TargetData>()
        && let Kind::Host { kept, .. } = &mut *data.kind.borrow_mut()
    {
        kept.retain(|kept| kept.key != key);
        kept.push(Kept {
            key,
            object: HeapObj::from(value),
        });
    }
}
