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

use boa_heap::Trace;

type JsOrderedMap = OrderedMap<JsValue>;
#[derive(Debug, Trace)]
struct MapIteratorLock {
    map: Option<HeapObj<JsOrderedMap>>,
    #[boa_heap(ignore)]
    lock: Option<Rc<Cell<u32>>>,
}

impl MapIteratorLock {
    fn new(js_object: JsObject<OrderedMap<JsValue>>) -> Self {
        let lock = js_object.borrow_mut().data_mut().lock_handle();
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
#[derive(Debug, Trace, JsData)]
pub(crate) struct MapIterator {
    iterated_map: Option<MapIteratorLock>,
    next_index: usize,
    #[boa_heap(ignore)]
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

    /// Zero-`JsString`-materialization, zero-`GlobalSlot` raw step over a `MapIterator` cell.
    #[inline]
    pub(crate) fn advance_raw_cell(iter_cell: boa_heap::CellPtr) -> RawMapStep {
        Self::advance_raw_cell_inner(iter_cell, false)
    }

    /// Like [`Self::advance_raw_cell`], but requires `PropertyNameKind::KeyAndValue` (`entries`)
    /// and returns [`RawMapStep::NotApplicable`] without advancing the iterator otherwise.
    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn advance_entry_raw_cell(iter_cell: boa_heap::CellPtr) -> RawMapStep {
        Self::advance_raw_cell_inner(iter_cell, true)
    }

    #[inline]
    fn advance_raw_cell_inner(iter_cell: boa_heap::CellPtr, require_entry: bool) -> RawMapStep {
        let Some(mut map_iterator) = crate::object::cell::cell_try_downcast_mut::<Self>(iter_cell)
        else {
            return RawMapStep::NotApplicable;
        };
        let item_kind = map_iterator.iteration_kind;
        if require_entry && !matches!(item_kind, PropertyNameKind::KeyAndValue) {
            return RawMapStep::NotApplicable;
        }
        if let Some(obj) = map_iterator.iterated_map.take() {
            let entry = {
                let map_ref = obj.map.as_ref().expect("a taken lock is still held here");
                let Some(entries) = crate::object::cell::cell_try_downcast_ref::<OrderedMap<JsValue>>(
                    map_ref.cell_ptr(),
                ) else {
                    map_iterator.iterated_map = Some(obj);
                    return RawMapStep::NotApplicable;
                };
                let len = entries.full_len();
                loop {
                    let element = entries.get_index_raw(map_iterator.next_index);
                    map_iterator.next_index += 1;
                    if element.is_some() || map_iterator.next_index >= len {
                        break element;
                    }
                }
            };
            if let Some((key, value)) = entry {
                let step = match item_kind {
                    PropertyNameKind::Key => RawMapStep::Next(key, None),
                    PropertyNameKind::Value => RawMapStep::Next(value, None),
                    PropertyNameKind::KeyAndValue => RawMapStep::Next(key, Some(value)),
                };
                map_iterator.iterated_map = Some(obj);
                return step;
            }
            obj.release();
        }
        RawMapStep::Done
    }
}

/// Outcome of a zero-materialization raw advance on a [`MapIterator`] cell.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RawMapStep {
    /// Yielded next raw item (`(first, second_opt)`).
    Next(boa_heap::RawValue, Option<boa_heap::RawValue>),
    /// Iterator exhausted normally.
    Done,
    /// Target cell was not a matching `MapIterator` (iterator state untouched).
    NotApplicable,
}
