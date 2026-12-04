//! This module implements the `SetIterator` object.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-set-iterator-objects

use super::ordered_set::OrderedSet;
use crate::{
    Context, JsData, JsResult,
    builtins::{Array, BuiltInBuilder, IntrinsicObject, JsValue, iterable::step_to_result_object},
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

#[derive(Debug, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
struct SetIteratorLock {
    set: Option<HeapObj<OrderedSet>>,
    #[unsafe_ignore_trace]
    lock: Option<Rc<Cell<u32>>>,
}

impl SetIteratorLock {
    fn new(js_object: JsObject<OrderedSet>) -> Self {
        let lock = js_object.borrow().data().lock_handle();
        lock.set(lock.get() + 1);
        Self {
            set: Some(HeapObj::from_js_object(js_object)),
            lock: Some(lock),
        }
    }

    /// Releases the lock at normal iterator exhaustion and compacts tombstones if unlocked.
    fn release(mut self) {
        if let Some(lock) = self.lock.take() {
            let next = lock.get().saturating_sub(1);
            lock.set(next);
            if next == 0
                && let Some(js_object) = self.set.take()
            {
                js_object.borrow_mut().data_mut().drop_tombstones();
            }
        }
    }
}

impl Drop for SetIteratorLock {
    fn drop(&mut self) {
        // Only touch the shared `Rc<Cell<u32>>` so GC drop order can never UAF the set cell.
        if let Some(lock) = self.lock.take() {
            lock.set(lock.get().saturating_sub(1));
        }
    }
}

/// The Set Iterator object represents an iteration over a set. It implements the iterator protocol.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-set-iterator-objects
#[derive(Debug, Finalize, Trace, JsData)]
pub(crate) struct SetIterator {
    iterated_set: Option<SetIteratorLock>,
    next_index: usize,
    #[unsafe_ignore_trace]
    iteration_kind: PropertyNameKind,
}

impl IntrinsicObject for SetIterator {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        BuiltInBuilder::with_intrinsic::<Self>(realm, heap)
            .prototype(realm.intrinsics().constructors().iterator().prototype())
            .static_method(Self::next, js_string!("next"), 0)
            .static_property(
                JsSymbol::to_string_tag(),
                js_string!("Set Iterator"),
                Attribute::CONFIGURABLE,
            )
            .build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        intrinsics.objects().iterator_prototypes().set()
    }
}

impl SetIterator {
    /// Abstract operation `CreateSetIterator( set, kind )`
    ///
    /// Creates a new iterator over the given set.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createsetiterator
    pub(crate) fn create_set_iterator(
        set: JsObject<OrderedSet>,
        kind: PropertyNameKind,
        context: &mut Context,
    ) -> JsValue {
        let set_iterator = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().objects().iterator_prototypes().set(),
            Self {
                iterated_set: Some(SetIteratorLock::new(set)),
                next_index: 0,
                iteration_kind: kind,
            },
            &mut context.heap,
        );
        set_iterator.into()
    }

    /// %SetIteratorPrototype%.next( )
    ///
    /// Advances the iterator and gets the next result in the set.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-%setiteratorprototype%.next
    pub(crate) fn next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        let object = this
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not an SetIterator"))?;
        let step = Self::advance(&object, context)?;
        Ok(step_to_result_object(step, context))
    }

    /// The body of `next` without the result object: the next item, or `None` once the set is
    /// exhausted.
    pub(crate) fn advance(object: &JsObject, context: &mut Context) -> JsResult<Option<JsValue>> {
        let mut set_iterator = object
            .downcast_mut::<Self>()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not an SetIterator"))?;

        let item_kind = set_iterator.iteration_kind;

        if let Some(obj) = set_iterator.iterated_set.take() {
            let e = {
                let entries = obj.set.as_ref().expect("a taken lock is still held here");
                let mut entries = entries.borrow_mut();
                let entries = entries.data_mut();
                let len = entries.full_len();
                loop {
                    let element = entries.get_index(set_iterator.next_index);
                    set_iterator.next_index += 1;
                    if element.is_some() || set_iterator.next_index >= len {
                        break element;
                    }
                }
            };
            if let Some(element) = e {
                let item = match item_kind {
                    PropertyNameKind::KeyAndValue => {
                        Array::create_array_from_list([element.clone(), element], context).into()
                    }
                    _ => element,
                };
                set_iterator.iterated_set = Some(obj);
                return Ok(Some(item));
            }
            // The end of the set: give the lock back rather than dropping it while it is taken.
            obj.release();
        }

        Ok(None)
    }
}
