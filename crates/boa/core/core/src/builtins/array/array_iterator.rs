//! This module implements the `ArrayIterator` object.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-array-iterator-objects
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
    object::{JsObject, RefMut},
    property::{Attribute, PropertyKey, PropertyNameKind},
    realm::Realm,
    symbol::JsSymbol,
};
use boa_heap::Trace;

/// The Array Iterator object represents an iteration over an array. It implements the iterator protocol.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-array-iterator-objects
#[derive(Debug, Clone, Trace, JsData)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct ArrayIterator {
    array: HeapObj,
    next_index: u64,
    #[boa_heap(ignore)]
    kind: PropertyNameKind,
    done: bool,
}

impl IntrinsicObject for ArrayIterator {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        BuiltInBuilder::with_intrinsic::<Self>(realm, heap)
            .prototype(realm.intrinsics().constructors().iterator().prototype())
            .static_method(Self::next, js_string!("next"), 0)
            .static_property(
                JsSymbol::to_string_tag(),
                js_string!("Array Iterator"),
                Attribute::CONFIGURABLE,
            )
            .build();
        let proto = realm.intrinsics().objects().iterator_prototypes().array();
        if let Some(next_fn) = proto
            .borrow()
            .properties()
            .get(&PropertyKey::from(js_string!("next")))
            .and_then(|d| d.value().cloned())
        {
            realm
                .intrinsics()
                .objects()
                .iterator_prototypes()
                .set_array_next(next_fn);
        }
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        intrinsics.objects().iterator_prototypes().array()
    }
}

impl ArrayIterator {
    fn new(array: JsObject, kind: PropertyNameKind) -> Self {
        Self {
            array: HeapObj::from_js_object(array),
            kind,
            next_index: 0,
            done: false,
        }
    }

    /// `CreateArrayIterator( array, kind )`
    ///
    /// Creates a new iterator over the given array.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createarrayiterator
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn create_array_iterator(
        array: JsObject,
        kind: PropertyNameKind,
        context: &mut Context,
    ) -> JsValue {
        let array_iterator = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().objects().iterator_prototypes().array(),
            Self::new(array, kind),
            &mut context.heap,
        );
        array_iterator.into()
    }

    /// Materializes an `ArrayIterator` at a given `(next_index, done)` state.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn create_array_iterator_at(
        array: JsObject,
        kind: PropertyNameKind,
        next_index: u64,
        done: bool,
        context: &mut Context,
    ) -> JsObject {
        JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().objects().iterator_prototypes().array(),
            Self {
                array: HeapObj::from_js_object(array),
                next_index,
                kind,
                done,
            },
            &mut context.heap,
        )
        .upcast()
    }

    /// %ArrayIteratorPrototype%.next( )
    ///
    /// Gets the next result in the array.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-%arrayiteratorprototype%.next
    pub(crate) fn next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        let object = this
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not an ArrayIterator"))?;
        let mut second = None;
        let step = Self::advance(&object, context, &mut second)?
            .map(|first| join_step(first, second, context));
        Ok(step_to_result_object(step, context))
    }

    /// The body of `next` without the result object: the next value, or `None` once the
    /// iterator is exhausted. Every read `next` makes of the array happens here. An entry
    /// iterator answers the index and the element, not the array of them.
    ///
    /// The iterator is not borrowed while the array is read, since reading `length` or an
    /// element may run user code (a Proxy trap, a getter) that calls `next` on this same
    /// iterator, or that iterates the iterator itself. As in V8, the index is read first, the
    /// step stores `index + 1` once `length` is known and before the element is read, and what a
    /// re-entrant call stored in between is overwritten.
    pub(crate) fn advance(
        object: &JsObject,
        context: &mut Context,
        second: &mut Option<JsValue>,
    ) -> JsResult<Option<JsValue>> {
        let (array, index, kind) = {
            let iterator = Self::borrow_mut(object)?;
            if iterator.done {
                return Ok(None);
            }
            (
                iterator.array.to_js_object(),
                iterator.next_index,
                iterator.kind,
            )
        };

        let len = if let Some(f) = crate::object::cell::cell_typed_array_snapshot(array.cell_ptr())
        {
            let buf = f.viewed_array_buffer().as_buffer();
            let Some(buf) = buf
                .bytes(std::sync::atomic::Ordering::SeqCst)
                .filter(|buf| !f.is_out_of_bounds(buf.len()))
            else {
                return Err(JsNativeError::typ()
                    .with_message("Cannot get value from out of bounds typed array")
                    .into());
            };

            f.array_length(buf.len())
        } else {
            array.length_of_array_like(context)?
        };

        {
            let mut iterator = Self::borrow_mut(object)?;
            if index >= len {
                iterator.done = true;
                return Ok(None);
            }
            iterator.next_index = index + 1;
            iterator.done = false;
        }
        match kind {
            PropertyNameKind::Key => Ok(Some(index.into())),
            PropertyNameKind::Value => array.get(index, context).map(Some),
            PropertyNameKind::KeyAndValue => {
                let element_value = array.get(index, context)?;
                *second = Some(element_value);
                Ok(Some(index.into()))
            }
        }
    }

    fn borrow_mut(object: &JsObject) -> JsResult<RefMut<'_, Self>> {
        object.downcast_mut::<Self>().ok_or_else(|| {
            JsNativeError::typ()
                .with_message("`this` is not an ArrayIterator")
                .into()
        })
    }
}
