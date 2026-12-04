//! This module implements the `MapIterator` object.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-map-iterator-objects

use super::ordered_map::OrderedMap;
use crate::{
    Context, JsData, JsResult,
    builtins::{
        BuiltInBuilder, IntrinsicObject, JsValue,
        iterable::{join_step, step_to_result_object},
    },
    context::intrinsics::Intrinsics,
    error::JsNativeError,
    heap::HeapObj,
    js_string,
    object::JsObject,
    property::{Attribute, PropertyNameKind},
    realm::Realm,
    symbol::JsSymbol,
};
use std::{cell::Cell, rc::Rc};

use boa_gc::{Finalize, Trace};

type JsOrderedMap = OrderedMap<JsValue>;

#[derive(Debug, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
struct MapIteratorLock {
    map: Option<HeapObj<JsOrderedMap>>,
    #[unsafe_ignore_trace]
    lock: Option<Rc<Cell<u32>>>,
}

impl MapIteratorLock {
    fn new(js_object: JsObject<OrderedMap<JsValue>>) -> Self {
        let lock = js_object.borrow().data().lock_handle();
        lock.set(lock.get() + 1);
        Self {
            map: Some(HeapObj::from_js_object(js_object)),
            lock: Some(lock),
        }
    }

    /// Releases the lock at normal iterator exhaustion and compacts tombstones if unlocked.
    fn release(mut self) {
        if let Some(lock) = self.lock.take() {
            let next = lock.get().saturating_sub(1);
            lock.set(next);
            if next == 0
                && let Some(js_object) = self.map.take()
            {
                js_object.borrow_mut().data_mut().drop_tombstones();
            }
        }
    }
}

impl Drop for MapIteratorLock {
    fn drop(&mut self) {
        // Only touch the shared `Rc<Cell<u32>>` so GC drop order can never UAF the map cell.
        if let Some(lock) = self.lock.take() {
            lock.set(lock.get().saturating_sub(1));
        }
    }
}

/// The Map Iterator object represents an iteration over a map. It implements the iterator protocol.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-map-iterator-objects
#[derive(Debug, Finalize, Trace, JsData)]
pub(crate) struct MapIterator {
    iterated_map: Option<MapIteratorLock>,
    next_index: usize,
    #[unsafe_ignore_trace]
    iteration_kind: PropertyNameKind,
}

impl IntrinsicObject for MapIterator {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        BuiltInBuilder::with_intrinsic::<Self>(realm, heap)
            .prototype(realm.intrinsics().constructors().iterator().prototype())
            .static_method(Self::next, js_string!("next"), 0)
            .static_property(
                JsSymbol::to_string_tag(),
                js_string!("Map Iterator"),
                Attribute::CONFIGURABLE,
            )
            .build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        intrinsics.objects().iterator_prototypes().map()
    }
}

impl MapIterator {
    /// Abstract operation `CreateMapIterator( map, kind )`
    ///
    /// Creates a new iterator over the given map.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createmapiterator
    pub(crate) fn create_map_iterator(
        map: JsObject<OrderedMap<JsValue>>,
        kind: PropertyNameKind,
        context: &mut Context,
    ) -> JsValue {
        let iter = Self {
            iterated_map: Some(MapIteratorLock::new(map)),
            next_index: 0,
            iteration_kind: kind,
        };
        let map_iterator = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().objects().iterator_prototypes().map(),
            iter,
            &mut context.heap,
        );
        map_iterator.into()
    }

    /// %MapIteratorPrototype%.next( )
    ///
    /// Advances the iterator and gets the next result in the map.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-%mapiteratorprototype%.next
    pub(crate) fn next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        let object = this
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not a MapIterator"))?;
        let mut second = None;
        let step =
            Self::advance(&object, &mut second)?.map(|first| join_step(first, second, context));
        Ok(step_to_result_object(step, context))
    }

    /// The body of `next` without the result object: the next item, or `None` once the map is
    /// exhausted. An entry iterator answers the key and value, not the array of them.
    pub(crate) fn advance(
        object: &JsObject,
        second: &mut Option<JsValue>,
    ) -> JsResult<Option<JsValue>> {
        let mut map_iterator = object
            .downcast_mut::<Self>()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not a MapIterator"))?;

        let item_kind = map_iterator.iteration_kind;

        if let Some(obj) = map_iterator.iterated_map.take() {
            let e = {
                let entries = obj.map.as_ref().expect("a taken lock is still held here");
                let mut entries = entries.borrow_mut();
                let entries = entries.data_mut();
                let len = entries.full_len();
                loop {
                    let element = entries.get_index(map_iterator.next_index);
                    map_iterator.next_index += 1;
                    if element.is_some() || map_iterator.next_index >= len {
                        break element;
                    }
                }
            };
            if let Some((key, value)) = e {
                let item = match item_kind {
                    PropertyNameKind::Key => key,
                    PropertyNameKind::Value => value,
                    PropertyNameKind::KeyAndValue => {
                        *second = Some(value);
                        key
                    }
                };
                map_iterator.iterated_map = Some(obj);
                return Ok(Some(item));
            }
            // The end of the map: give the lock back rather than dropping it while it is taken.
            obj.release();
        }

        Ok(None)
    }
}
