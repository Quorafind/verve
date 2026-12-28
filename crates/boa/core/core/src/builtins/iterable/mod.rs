//! Boa's implementation of ECMAScript's `IteratorRecord` and iterator prototype objects.

use crate::{
    Context, JsResult, JsValue,
    builtins::{
        Array, BuiltInBuilder, IntrinsicObject, array::array_iterator::ArrayIterator,
        map::map_iterator::MapIterator, object::for_in_iterator::ForInIterator,
        regexp::regexp_string_iterator::RegExpStringIterator, set::set_iterator::SetIterator,
        string::string_iterator::StringIterator,
    },
    context::intrinsics::Intrinsics,
    error::JsNativeError,
    heap::{HeapObj, HeapVal, TracedValue},
    js_string,
    native_function::{
        CoroutineBranch, CoroutineState, NativeFunctionObject, NativeFunctionPointer,
    },
    object::{
        JsObject,
        cell::{cell_array_length, cell_header, cell_shape_ptr},
        elements::Elements,
        protectors::ProtectorKind,
        shape::v2::ShapeCell,
    },
    property::PropertyNameKind,
    realm::Realm,
    symbol::JsSymbol,
    vm::CompletionRecord,
};
use boa_heap::Trace;
use boa_jit_abi::ElementsKind;

mod async_from_sync_iterator;
mod entry_destructuring;

#[doc(hidden)]
pub use entry_destructuring::entry_destructuring_is_unobservable;

#[doc(hidden)]
pub use async_from_sync_iterator::AsyncFromSyncIterator;

/// `IfAbruptCloseIterator ( value, iteratorRecord )`
///
/// `IfAbruptCloseIterator` is a shorthand for a sequence of algorithm steps that use an `Iterator`
/// Record.
///
/// More information:
///  - [ECMA reference][spec]
///
///  [spec]: https://tc39.es/ecma262/#sec-ifabruptcloseiterator
#[macro_export]
#[doc(hidden)]
macro_rules! if_abrupt_close_iterator {
    ($value:expr, $iterator_record:expr, $context:expr) => {
        match $value {
            // 1. If value is an abrupt completion, return ? IteratorClose(iteratorRecord, value).
            Err(err) => return $iterator_record.close(Err(err), $context),
            // 2. Else if value is a Completion Record, set value to value.
            Ok(value) => value,
        }
    };
}

// Export macro to crate level
#[doc(hidden)]
pub use crate::if_abrupt_close_iterator;

use super::OrdinaryObject;

/// The built-in iterator prototypes.
#[derive(Debug, Trace)]
pub struct IteratorPrototypes {
    /// The `IteratorPrototype` object.
    iterator: HeapObj,

    /// The `AsyncIteratorPrototype` object.
    async_iterator: HeapObj,

    /// The `AsyncFromSyncIteratorPrototype` prototype object.
    async_from_sync_iterator: HeapObj,

    /// The `ArrayIteratorPrototype` prototype object.
    array: HeapObj,

    /// The `SetIteratorPrototype` prototype object.
    set: HeapObj,

    /// The `StringIteratorPrototype` prototype object.
    string: HeapObj,

    /// The `RegExpStringIteratorPrototype` prototype object.
    regexp_string: HeapObj,

    /// The `MapIteratorPrototype` prototype object.
    map: HeapObj,

    /// The `%SegmentIteratorPrototype%` prototype object.
    #[cfg(feature = "intl")]
    segment: HeapObj,

    /// The `%IteratorHelperPrototype%` prototype object.
    iterator_helper: HeapObj,

    /// The `%WrapForValidIteratorPrototype%` prototype object.
    wrap_for_valid_iterator: HeapObj,

    /// The original `%ArrayIteratorPrototype%.next` function, saved for lazy materialization.
    array_next: TracedValue,
}

impl IteratorPrototypes {
    /// Creates uninitialized iterator prototype objects in `heap`.
    pub(crate) fn uninit(heap: &mut boa_heap::Heap) -> Self {
        Self {
            iterator: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            async_iterator: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            async_from_sync_iterator: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            array: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            set: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            string: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            regexp_string: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            map: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            #[cfg(feature = "intl")]
            segment: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            iterator_helper: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            wrap_for_valid_iterator: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
            array_next: TracedValue::undefined(),
        }
    }

    /// Collects all intrinsic iterator prototype objects (and `%ArrayIteratorPrototype%.next`)
    /// in canonical order for [`crate::context::snapshot::RealmSnapshot`].
    pub(crate) fn collect_slots(&self, out: &mut Vec<JsObject>) {
        out.push(self.iterator.to_js_object());
        out.push(self.async_iterator.to_js_object());
        out.push(self.async_from_sync_iterator.to_js_object());
        out.push(self.array.to_js_object());
        out.push(self.set.to_js_object());
        out.push(self.string.to_js_object());
        out.push(self.regexp_string.to_js_object());
        out.push(self.map.to_js_object());
        #[cfg(feature = "intl")]
        out.push(self.segment.to_js_object());
        out.push(self.iterator_helper.to_js_object());
        out.push(self.wrap_for_valid_iterator.to_js_object());
        let array_next = self
            .array_next
            .to_js_value()
            .as_object()
            .expect("array iterator next intrinsic must be initialized");
        out.push(array_next);
    }

    /// Reconstructs [`IteratorPrototypes`] from canonical snapshot slots.
    pub(crate) fn from_slots(slots: &mut impl Iterator<Item = JsObject>) -> Option<Self> {
        let iterator = HeapObj::from_js_object(slots.next()?);
        let async_iterator = HeapObj::from_js_object(slots.next()?);
        let async_from_sync_iterator = HeapObj::from_js_object(slots.next()?);
        let array = HeapObj::from_js_object(slots.next()?);
        let set = HeapObj::from_js_object(slots.next()?);
        let string = HeapObj::from_js_object(slots.next()?);
        let regexp_string = HeapObj::from_js_object(slots.next()?);
        let map = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "intl")]
        let segment = HeapObj::from_js_object(slots.next()?);
        let iterator_helper = HeapObj::from_js_object(slots.next()?);
        let wrap_for_valid_iterator = HeapObj::from_js_object(slots.next()?);
        let array_next = TracedValue::from_js_value(slots.next()?.into());
        Some(Self {
            iterator,
            async_iterator,
            async_from_sync_iterator,
            array,
            set,
            string,
            regexp_string,
            map,
            #[cfg(feature = "intl")]
            segment,
            iterator_helper,
            wrap_for_valid_iterator,
            array_next,
        })
    }

    /// Saves the original `%ArrayIteratorPrototype%.next` function during realm init.
    pub(crate) fn set_array_next(&self, next: JsValue) {
        drop(self.array_next.replace(TracedValue::from_js_value(next)));
    }

    /// Returns the original `%ArrayIteratorPrototype%.next` function.
    #[inline]
    #[must_use]
    pub(crate) fn array_next(&self) -> JsValue {
        self.array_next.to_js_value()
    }
    /// Returns the `ArrayIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn array(&self) -> JsObject {
        self.array.to_js_object()
    }

    /// Returns the `AsyncIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn async_iterator(&self) -> JsObject {
        self.async_iterator.to_js_object()
    }

    /// Returns the `AsyncFromSyncIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn async_from_sync_iterator(&self) -> JsObject {
        self.async_from_sync_iterator.to_js_object()
    }

    /// Returns the `SetIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn set(&self) -> JsObject {
        self.set.to_js_object()
    }

    /// Returns the `StringIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn string(&self) -> JsObject {
        self.string.to_js_object()
    }

    /// Returns the `RegExpStringIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn regexp_string(&self) -> JsObject {
        self.regexp_string.to_js_object()
    }

    /// Returns the `MapIteratorPrototype` object.
    #[inline]
    #[must_use]
    pub fn map(&self) -> JsObject {
        self.map.to_js_object()
    }

    /// Returns the `%SegmentIteratorPrototype%` object.
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub fn segment(&self) -> JsObject {
        self.segment.to_js_object()
    }

    /// Returns the `%IteratorHelperPrototype%` object.
    #[inline]
    #[must_use]
    pub fn iterator_helper(&self) -> JsObject {
        self.iterator_helper.to_js_object()
    }

    /// Returns the `%WrapForValidIteratorPrototype%` object.
    #[inline]
    #[must_use]
    pub fn wrap_for_valid_iterator(&self) -> JsObject {
        self.wrap_for_valid_iterator.to_js_object()
    }
}

/// `%AsyncIteratorPrototype%` object
///
/// More information:
///  - [ECMA reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-asynciteratorprototype
pub(crate) struct AsyncIterator;

impl IntrinsicObject for AsyncIterator {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        BuiltInBuilder::with_intrinsic::<Self>(realm, heap)
            .static_method(|v, _, _| Ok(v.clone()), JsSymbol::async_iterator(), 0)
            .build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        intrinsics.objects().iterator_prototypes().async_iterator()
    }
}

/// `CreateIterResultObject( value, done )`
///
/// Generates an object supporting the `IteratorResult` interface.
pub fn create_iter_result_object(value: JsValue, done: bool, context: &mut Context) -> JsValue {
    // 1. Assert: Type(done) is Boolean.
    // 2. Let obj be ! OrdinaryObjectCreate(%Object.prototype%).
    // 3. Perform ! CreateDataPropertyOrThrow(obj, "value", value).
    // 4. Perform ! CreateDataPropertyOrThrow(obj, "done", done).
    let obj = context
        .vm
        .realm()
        .intrinsics()
        .templates()
        .iterator_result()
        .create_in(OrdinaryObject, vec![value, done.into()], &mut context.heap);

    // 5. Return obj.
    obj.into()
}

/// The result object of a built-in iterator's `next` for one step: `None` is the final
/// `{ value: undefined, done: true }`.
pub(crate) fn step_to_result_object(step: Option<JsValue>, context: &mut Context) -> JsValue {
    match step {
        Some(value) => create_iter_result_object(value, false, context),
        None => create_iter_result_object(JsValue::undefined(), true, context),
    }
}

/// What one step of a built-in iterator produced.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    /// The value of the step.
    Value(JsValue),

    /// A `[key, value]` entry that the array it stands for has not been made for. Nothing can
    /// reach that array before it is made, so it is made only when something asks for it.
    Entry(JsValue, JsValue),
}

/// The value of a step that [`Stepper::advance`] answered as `first` and `second`, making the
/// entry array if it was an entry.
pub(crate) fn join_step(first: JsValue, second: Option<JsValue>, context: &mut Context) -> JsValue {
    match second {
        None => first,
        Some(second) => Array::create_array_from_list([first, second], context).into(),
    }
}

impl Step {
    /// The value the step stands for, making the entry array if it is an entry.
    pub(crate) fn into_value(self, context: &mut Context) -> JsValue {
        match self {
            Self::Value(value) => value,
            Self::Entry(key, value) => Array::create_array_from_list([key, value], context).into(),
        }
    }
}

/// The built-in iterators whose `next` can be run without making its result object.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum Stepper {
    Array,
    Map,
    Set,
    String,
    RegExpString,
    ForIn,
}

impl Stepper {
    /// The stepper for `next_method`, if it is the untouched `next` of one of the built-in
    /// iterators of the running realm.
    ///
    /// Such a `next` makes a fresh result object that only `IteratorStep` ever reads, and reading
    /// the `done` and `value` of a fresh ordinary object runs no user code, so the object can be
    /// skipped. A function from another realm is left alone: `next` would run there, creating its
    /// arrays with that realm's prototypes.
    pub(super) fn of(next_method: &JsValue, context: &Context) -> Option<Self> {
        next_method.with_object(|function| {
            let native = function.downcast_ref::<NativeFunctionObject>()?;
            Self::of_native(&native, context)
        })?
    }

    fn of_native(native: &NativeFunctionObject, context: &Context) -> Option<Self> {
        if native.realm.as_ref() != Some(context.realm()) {
            return None;
        }
        let pointer = native.f.as_fn_ptr()?;
        let is = |next: NativeFunctionPointer| pointer as usize == next as usize;
        if is(ArrayIterator::next) {
            Some(Self::Array)
        } else if is(MapIterator::next) {
            Some(Self::Map)
        } else if is(SetIterator::next) {
            Some(Self::Set)
        } else if is(StringIterator::next) {
            Some(Self::String)
        } else if is(RegExpStringIterator::next) {
            Some(Self::RegExpString)
        } else {
            None
        }
    }

    /// The body of the iterator's `next` on `iterator`: the next value, or `None` once the
    /// iterator is exhausted. An entry is answered as its key, with its value in `second`
    /// (which the caller sets to `None` first), so that a step of the other kinds, the common
    /// ones, stays one value wide.
    pub(crate) fn advance(
        self,
        iterator: &JsObject,
        context: &mut Context,
        second: &mut Option<JsValue>,
    ) -> JsResult<Option<JsValue>> {
        match self {
            Self::Array => ArrayIterator::advance(iterator, context, second),
            Self::Map => MapIterator::advance(iterator, second),
            Self::Set => SetIterator::advance(iterator, context),
            Self::String => StringIterator::advance(iterator, context),
            Self::RegExpString => RegExpStringIterator::advance(iterator, context),
            Self::ForIn => ForInIterator::advance(iterator, context),
        }
    }
}

/// Iterator hint for `GetIterator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IteratorHint {
    /// Hints that the iterator should be sync.
    Sync,

    /// Hints that the iterator should be async.
    Async,
}

impl JsValue {
    /// `GetIteratorFromMethod ( obj, method )`
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-getiteratorfrommethod
    pub fn get_iterator_from_method(
        &self,
        method: &JsObject,
        context: &mut Context,
    ) -> JsResult<IteratorRecord> {
        // 1. Let iterator be ? Call(method, obj).
        let iterator = method.call(self, &[], context)?;
        // 2. If iterator is not an Object, throw a TypeError exception.
        let iterator_obj = iterator.as_object().ok_or_else(|| {
            JsNativeError::typ().with_message("returned iterator is not an object")
        })?;
        // 3. Let nextMethod be ? Get(iterator, "next").
        let next_method = iterator_obj.get(js_string!("next"), context)?;
        // 4. Let iteratorRecord be the Iterator Record { [[Iterator]]: iterator, [[NextMethod]]: nextMethod, [[Done]]: false }.
        // 5. Return iteratorRecord.
        let mut record = IteratorRecord::new(iterator_obj.clone(), next_method);
        record.stepper = Stepper::of(&record.next_method, context);
        Ok(record)
    }

    /// `GetIterator ( obj, kind )`
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-getiterator
    pub fn get_iterator(
        &self,
        hint: IteratorHint,
        context: &mut Context,
    ) -> JsResult<IteratorRecord> {
        let method = match hint {
            // 1. If kind is async, then
            IteratorHint::Async => {
                // a. Let method be ? GetMethod(obj, %Symbol.asyncIterator%).
                let Some(method) = self.get_method(JsSymbol::async_iterator(), context)? else {
                    // b. If method is undefined, then
                    //     i. Let syncMethod be ? GetMethod(obj, %Symbol.iterator%).
                    let sync_method =
                        self.get_method(JsSymbol::iterator(), context)?
                            .ok_or_else(|| {
                                // ii. If syncMethod is undefined, throw a TypeError exception.
                                JsNativeError::typ().with_message(format!(
                                    "value with type `{}` is not iterable",
                                    self.type_of()
                                ))
                            })?;
                    // iii. Let syncIteratorRecord be ? GetIteratorFromMethod(obj, syncMethod).
                    let sync_iterator_record =
                        self.get_iterator_from_method(&sync_method, context)?;
                    // iv. Return CreateAsyncFromSyncIterator(syncIteratorRecord).
                    return Ok(AsyncFromSyncIterator::create(sync_iterator_record, context));
                };

                Some(method)
            }
            // 2. Else,
            IteratorHint::Sync => {
                // a. Let method be ? GetMethod(obj, %Symbol.iterator%).
                self.get_method(JsSymbol::iterator(), context)?
            }
        };

        let method = method.ok_or_else(|| {
            // 3. If method is undefined, throw a TypeError exception.
            JsNativeError::typ().with_message(format!(
                "value with type `{}` is not iterable",
                self.type_of()
            ))
        })?;

        // 4. Return ? GetIteratorFromMethod(obj, method).
        self.get_iterator_from_method(&method, context)
    }
}

/// The result of the iteration process.
#[derive(Debug, Clone)]
pub struct IteratorResult {
    object: JsObject,
}

impl IteratorResult {
    /// Gets a new `IteratorResult` from a value. Returns `Err` if
    /// the value is not a [`JsObject`]
    pub(crate) fn from_value(value: JsValue) -> JsResult<Self> {
        if let Some(object) = value.into_object() {
            Ok(Self { object })
        } else {
            Err(JsNativeError::typ()
                .with_message("next value should be an object")
                .into())
        }
    }

    /// Gets the inner object of this `IteratorResult`.
    pub(crate) fn object(&self) -> JsObject {
        self.object.clone()
    }

    /// Converts this rooted result into its unrooted in-heap mirror.
    #[inline]
    #[must_use]
    pub(crate) fn to_stored(&self) -> StoredIteratorResult {
        StoredIteratorResult {
            object: HeapObj::from_js_object(self.object.clone()),
        }
    }

    /// Consumes this rooted result into its unrooted in-heap mirror.
    #[inline]
    #[must_use]
    pub(crate) fn into_stored(self) -> StoredIteratorResult {
        StoredIteratorResult {
            object: HeapObj::from_js_object(self.object),
        }
    }

    /// `IteratorComplete ( iterResult )`
    ///
    /// The abstract operation `IteratorComplete` takes argument `iterResult` (an `Object`) and
    /// returns either a normal completion containing a `Boolean` or a throw completion.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iteratorcomplete
    #[inline]
    pub fn complete(&self, context: &mut Context) -> JsResult<bool> {
        // 1. Return ToBoolean(? Get(iterResult, "done")).
        Ok(self.object.get(js_string!("done"), context)?.to_boolean())
    }

    /// `IteratorValue ( iterResult )`
    ///
    /// The abstract operation `IteratorValue` takes argument `iterResult` (an `Object`) and
    /// returns either a normal completion containing an ECMAScript language value or a throw
    /// completion.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iteratorvalue
    #[inline]
    pub fn value(&self, context: &mut Context) -> JsResult<JsValue> {
        // 1. Return ? Get(iterResult, "value").
        self.object.get(js_string!("value"), context)
    }
}

/// Unrooted in-heap mirror of [`IteratorResult`] for storage inside traced GC objects.
#[derive(Debug, Clone, Trace)]
pub(crate) struct StoredIteratorResult {
    object: HeapObj,
}

impl StoredIteratorResult {
    /// Upgrades this in-heap result into a stack-safe rooted [`IteratorResult`].
    #[inline]
    #[must_use]
    pub(crate) fn to_rooted(&self) -> IteratorResult {
        IteratorResult {
            object: self.object.to_js_object(),
        }
    }

    /// Consumes this in-heap result into a stack-safe rooted [`IteratorResult`].
    #[inline]
    #[must_use]
    pub(crate) fn into_rooted(self) -> IteratorResult {
        IteratorResult {
            object: self.object.into_js_object(),
        }
    }
}

/// Iterator Record
///
/// An Iterator Record is a Record value used to encapsulate an
/// `Iterator` or `AsyncIterator` along with the `next` method.
///
/// More information:
///  - [ECMA reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-iterator-records
#[derive(Clone, Debug)]
pub struct IteratorRecord {
    /// `[[Iterator]]`
    ///
    /// An object that conforms to the `Iterator` or `AsyncIterator` interface.
    iterator: JsObject,

    /// `[[NextMethod]]`
    ///
    /// The `next` method of the `[[Iterator]]` object.
    next_method: JsValue,

    /// `[[Done]]`
    ///
    /// Whether the iterator has been closed.
    done: bool,

    /// The result of the last call to `next`.
    last_result: LastResult,

    /// How to step this record without making result objects, when `next_method` is a built-in
    /// iterator's own `next`. Decided once, when the record is made by `GetIterator`.
    stepper: Option<Stepper>,
}

/// The result of the last step of an [`IteratorRecord`].
#[derive(Clone, Debug)]
enum LastResult {
    /// The object a `next` call returned.
    Object(IteratorResult),

    /// The value of a step made without a result object. After the last step it is `undefined`,
    /// as in the object the built-in `next` would have made.
    Value(JsValue),

    /// The `[key, value]` entry of a step made without a result object or the entry array.
    Entry(JsValue, JsValue),
}

impl LastResult {
    #[inline]
    #[must_use]
    fn to_stored(&self) -> StoredLastResult {
        match self {
            Self::Object(result) => StoredLastResult::Object(result.to_stored()),
            Self::Value(value) => StoredLastResult::Value(HeapVal::from_js_value(value.clone())),
            Self::Entry(key, value) => StoredLastResult::Entry(
                HeapVal::from_js_value(key.clone()),
                HeapVal::from_js_value(value.clone()),
            ),
        }
    }

    #[inline]
    #[must_use]
    fn into_stored(self) -> StoredLastResult {
        match self {
            Self::Object(result) => StoredLastResult::Object(result.into_stored()),
            Self::Value(value) => StoredLastResult::Value(HeapVal::from_js_value(value)),
            Self::Entry(key, value) => {
                StoredLastResult::Entry(HeapVal::from_js_value(key), HeapVal::from_js_value(value))
            }
        }
    }
}

/// Unrooted in-heap mirror of [`LastResult`] for storage inside [`StoredIteratorRecord`].
#[derive(Clone, Debug, Trace)]
enum StoredLastResult {
    Object(StoredIteratorResult),
    Value(HeapVal),
    Entry(HeapVal, HeapVal),
}

impl StoredLastResult {
    #[inline]
    #[must_use]
    fn to_rooted(&self) -> LastResult {
        match self {
            Self::Object(result) => LastResult::Object(result.to_rooted()),
            Self::Value(value) => LastResult::Value(value.to_js_value()),
            Self::Entry(key, value) => LastResult::Entry(key.to_js_value(), value.to_js_value()),
        }
    }

    #[inline]
    #[must_use]
    fn into_rooted(self) -> LastResult {
        match self {
            Self::Object(result) => LastResult::Object(result.into_rooted()),
            Self::Value(value) => LastResult::Value(value.into_js_value()),
            Self::Entry(key, value) => {
                LastResult::Entry(key.into_js_value(), value.into_js_value())
            }
        }
    }
}

/// Unrooted in-heap mirror of [`IteratorRecord`] for storage inside GC-traced structures.
#[derive(Clone, Debug, Trace)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct StoredIteratorRecord {
    iterator: HeapObj,
    next_method: HeapVal,
    done: bool,
    last_result: StoredLastResult,
    #[boa_heap(ignore)]
    stepper: Option<Stepper>,
    /// When `Some(idx)`, this record iterates a plain `Array` stored directly in `iterator`
    /// without allocating an `ArrayIterator` object unless materialized.
    #[boa_heap(ignore)]
    inline_array_index: Option<u64>,
}

impl StoredIteratorRecord {
    /// Creates an allocation-free inline iterator record if `value` is a plain `Array` of the
    /// current realm with intact `ArrayIterator` protector and no own named/symbol properties.
    #[inline]
    pub(crate) fn try_new_inline_array(value: &JsValue, context: &Context) -> Option<Self> {
        if !context.protectors().is_intact(ProtectorKind::ArrayIterator) {
            return None;
        }
        let obj = value.as_object()?;
        if !obj.is_array() {
            return None;
        }
        let expected_proto = context.intrinsics().constructors().array().prototype();
        let ptr = obj.cell_ptr();
        // SAFETY: `ptr` is a live `ArrayObjectCell` and no GC runs during this check.
        let shape = unsafe { ShapeCell::from_cell(cell_shape_ptr(ptr)) };
        if shape.prototype_ptr() != Some(expected_proto.cell_ptr()) || shape.property_count() != 0 {
            return None;
        }
        Some(Self {
            iterator: HeapObj::from_js_object(obj),
            next_method: HeapVal::from_js_value(JsValue::undefined()),
            done: false,
            last_result: StoredLastResult::Value(HeapVal::from_js_value(JsValue::undefined())),
            stepper: None,
            inline_array_index: Some(0),
        })
    }

    /// Restores an inline array iterator at `next_index` during T2 deoptimization.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn new_inline_array_at(array: JsObject, next_index: u64) -> Self {
        Self {
            iterator: HeapObj::from_js_object(array),
            next_method: HeapVal::from_js_value(JsValue::undefined()),
            done: false,
            last_result: StoredLastResult::Value(HeapVal::from_js_value(JsValue::undefined())),
            stepper: None,
            inline_array_index: Some(next_index),
        }
    }

    /// Returns `true` if this record uses the allocation-free inline array iteration fast path.
    #[inline]
    #[must_use]
    pub(crate) const fn is_inline_array(&self) -> bool {
        self.inline_array_index.is_some()
    }

    /// Advances an inline array iterator in place on the dense/empty fast path.
    ///
    /// Returns `None` if the step completed (including exhaustion), or `Some((array, index))`
    /// if the caller must perform `array.get(index, context)` outside the frame borrow.
    #[inline]
    pub(crate) fn try_advance_inline_array_fast(
        &mut self,
        expected_proto_ptr: boa_heap::CellPtr,
        no_elements_intact: bool,
    ) -> Option<(JsObject, u64)> {
        let Some(idx) = self.inline_array_index else {
            unreachable!("try_advance_inline_array_fast called on non-inline iterator");
        };
        if self.done {
            self.last_result =
                StoredLastResult::Value(HeapVal::from_js_value(JsValue::undefined()));
            return None;
        }
        let ptr = self.iterator.cell_ptr();
        let len = u64::from(cell_array_length(ptr));
        if idx >= len {
            self.done = true;
            self.last_result =
                StoredLastResult::Value(HeapVal::from_js_value(JsValue::undefined()));
            return None;
        }
        self.inline_array_index = Some(idx + 1);
        // SAFETY: `ptr` is a live `ArrayObjectCell` and no GC runs during this read.
        let shape = unsafe { ShapeCell::from_cell(cell_shape_ptr(ptr)) };
        if shape.elements_kind != ElementsKind::Dictionary {
            if let Some(elems) = Elements::from_raw_value(cell_header(ptr).elements_raw())
                && idx < u64::from(elems.capacity())
                && let Some(val) = elems.get_js_value(idx as u32)
            {
                self.last_result = StoredLastResult::Value(HeapVal::from_js_value(val));
                return None;
            }
            if no_elements_intact && shape.prototype_ptr() == Some(expected_proto_ptr) {
                self.last_result =
                    StoredLastResult::Value(HeapVal::from_js_value(JsValue::undefined()));
                return None;
            }
        }
        Some((self.iterator.to_js_object(), idx))
    }

    /// Upgrades this in-heap record into a stack-safe rooted [`IteratorRecord`].
    #[inline]
    #[must_use]
    pub(crate) fn to_rooted(&self) -> IteratorRecord {
        debug_assert!(
            self.inline_array_index.is_none(),
            "inline array record must be materialized with Context"
        );
        IteratorRecord {
            iterator: self.iterator.to_js_object(),
            next_method: self.next_method.to_js_value(),
            done: self.done,
            last_result: self.last_result.to_rooted(),
            stepper: self.stepper,
        }
    }

    /// Consumes this in-heap record into a stack-safe rooted [`IteratorRecord`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_rooted(self) -> IteratorRecord {
        debug_assert!(
            self.inline_array_index.is_none(),
            "inline array record must be materialized with Context"
        );
        IteratorRecord {
            iterator: self.iterator.into_js_object(),
            next_method: self.next_method.into_js_value(),
            done: self.done,
            last_result: self.last_result.into_rooted(),
            stepper: self.stepper,
        }
    }

    /// Consumes this in-heap record into a rooted [`IteratorRecord`], lazily materializing an
    /// `ArrayIterator` if this record used the inline array fast path.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_rooted_with_context(self, context: &mut Context) -> IteratorRecord {
        if let Some(idx) = self.inline_array_index {
            let iter_obj = ArrayIterator::create_array_iterator_at(
                self.iterator.into_js_object(),
                PropertyNameKind::Value,
                idx,
                self.done,
                context,
            );
            let next_method = context
                .intrinsics()
                .objects()
                .iterator_prototypes()
                .array_next();
            return IteratorRecord {
                iterator: iter_obj,
                next_method,
                done: self.done,
                last_result: self.last_result.into_rooted(),
                stepper: Some(Stepper::Array),
            };
        }
        self.into_rooted()
    }

    /// Returns a rooted handle to `[[Iterator]]`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn iterator(&self) -> JsObject {
        self.iterator.to_js_object()
    }

    /// Returns a rooted handle to `[[NextMethod]]`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn next_method(&self) -> JsValue {
        self.next_method.to_js_value()
    }

    /// Returns the `[[Done]]` flag.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn done(&self) -> bool {
        self.done
    }

    /// Returns the built-in stepper if `next_method` is an untouched built-in `next`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn stepper(&self) -> Option<Stepper> {
        self.stepper
    }

    /// Returns the rooted value of the last unboxed non-entry step without touching JS.
    #[inline]
    #[must_use]
    pub(crate) fn unboxed_value(&self) -> Option<JsValue> {
        match &self.last_result {
            StoredLastResult::Value(value) => Some(value.to_js_value()),
            _ => None,
        }
    }

    /// Returns the raw `(key, value)` pair of the last unboxed entry step without materializing
    /// `StringCell`s into external `JsString`s.
    #[inline]
    #[must_use]
    pub(crate) fn unboxed_raw_entry(&self) -> Option<(boa_heap::RawValue, boa_heap::RawValue)> {
        match &self.last_result {
            StoredLastResult::Entry(key, value) => Some((key.raw(), value.raw())),
            _ => None,
        }
    }

    /// Returns the rooted last step if it was made without a result object.
    #[inline]
    #[must_use]
    pub(crate) fn unboxed_step(&self) -> Option<Step> {
        match &self.last_result {
            StoredLastResult::Value(value) => Some(Step::Value(value.to_js_value())),
            StoredLastResult::Entry(key, value) => {
                Some(Step::Entry(key.to_js_value(), value.to_js_value()))
            }
            StoredLastResult::Object(_) => None,
        }
    }

    /// Returns the raw `CellPtr` of the underlying iterator object without allocating a `GlobalSlot`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn iterator_cell_ptr(&self) -> boa_heap::CellPtr {
        self.iterator.cell_ptr()
    }

    /// Records the outcome of a zero-`GlobalSlot` built-in cell stepper advance in place.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn finish_unboxed_cell_step(&mut self, cell: Option<boa_heap::CellPtr>) {
        self.done = cell.is_none();
        self.last_result = StoredLastResult::Value(match cell {
            Some(ptr) => HeapVal::from_cell_ptr(ptr),
            None => HeapVal::undefined(),
        });
    }

    /// Records the outcome of a zero-materialization raw stepper advance in place.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn finish_unboxed_raw_step(
        &mut self,
        step: Option<(boa_heap::RawValue, Option<boa_heap::RawValue>)>,
    ) {
        self.done = step.is_none();
        self.last_result = match step {
            Some((key, Some(value))) => StoredLastResult::Entry(
                HeapVal::clone_from_raw(key),
                HeapVal::clone_from_raw(value),
            ),
            Some((val, None)) => StoredLastResult::Value(HeapVal::clone_from_raw(val)),
            None => StoredLastResult::Value(HeapVal::undefined()),
        };
    }

    /// Records the outcome of a built-in stepper advance in place without invoking JS.
    pub(crate) fn finish_unboxed_step(
        &mut self,
        step: JsResult<Option<JsValue>>,
        second: Option<JsValue>,
    ) -> JsResult<bool> {
        let Ok(step) = step else {
            self.done = true;
            return step.map(|_| true);
        };
        self.done = step.is_none();
        self.last_result = match (step, second) {
            (Some(key), Some(value)) => {
                StoredLastResult::Entry(HeapVal::from_js_value(key), HeapVal::from_js_value(value))
            }
            (step, _) => StoredLastResult::Value(HeapVal::from_js_value(step.unwrap_or_default())),
        };
        Ok(self.done)
    }
}

impl IteratorRecord {
    /// Creates a new `IteratorRecord` with the given iterator object, next method and `done` flag.
    #[inline]
    #[must_use]
    pub fn new(iterator: JsObject, next_method: JsValue) -> Self {
        Self {
            iterator,
            next_method,
            done: false,
            last_result: LastResult::Value(JsValue::undefined()),
            stepper: None,
        }
    }

    /// Creates a new `IteratorRecord` pre-bound to a built-in [`Stepper`].
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn with_stepper(iterator: JsObject, next_method: JsValue, stepper: Stepper) -> Self {
        Self {
            iterator,
            next_method,
            done: false,
            last_result: LastResult::Value(JsValue::undefined()),
            stepper: Some(stepper),
        }
    }

    /// Converts this rooted record into its unrooted in-heap mirror.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn to_stored(&self) -> StoredIteratorRecord {
        StoredIteratorRecord {
            iterator: HeapObj::from_js_object(self.iterator.clone()),
            next_method: HeapVal::from_js_value(self.next_method.clone()),
            done: self.done,
            last_result: self.last_result.to_stored(),
            stepper: self.stepper,
            inline_array_index: None,
        }
    }

    /// Consumes this rooted record into its unrooted in-heap mirror.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_stored(self) -> StoredIteratorRecord {
        StoredIteratorRecord {
            iterator: HeapObj::from_js_object(self.iterator),
            next_method: HeapVal::from_js_value(self.next_method),
            done: self.done,
            last_result: self.last_result.into_stored(),
            stepper: self.stepper,
            inline_array_index: None,
        }
    }

    /// Get the `[[Iterator]]` field of the `IteratorRecord`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn iterator(&self) -> JsObject {
        self.iterator.clone()
    }

    /// Gets the `[[NextMethod]]` field of the `IteratorRecord`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn next_method(&self) -> JsValue {
        self.next_method.clone()
    }

    /// Gets the last result object of the iterator record, making it if the last step was made
    /// without one.
    pub(crate) fn last_result_object(&self, context: &mut Context) -> JsObject {
        match &self.last_result {
            LastResult::Object(result) => result.object(),
            LastResult::Value(_) | LastResult::Entry(..) => {
                let value = self.unboxed_step_value(context);
                create_iter_result_object(value, self.done, context)
                    .into_object()
                    .expect("an iterator result is an object")
            }
        }
    }

    /// Runs `f`, setting the `done` field of this `IteratorRecord` to `true` if `f` returns
    /// an error.
    fn set_done_on_err<R, F>(&mut self, f: F) -> JsResult<R>
    where
        F: FnOnce(&mut Self) -> JsResult<R>,
    {
        let result = f(self);
        if result.is_err() {
            self.done = true;
        }
        result
    }

    /// Gets the current value of the `IteratorRecord`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn value(&mut self, context: &mut Context) -> JsResult<JsValue> {
        self.set_done_on_err(|iter| match &iter.last_result {
            LastResult::Object(result) => result.value(context),
            LastResult::Value(_) | LastResult::Entry(..) => Ok(iter.unboxed_step_value(context)),
        })
    }

    /// The value of the last step, which was made without a result object, making the entry
    /// array if the step was an entry.
    fn unboxed_step_value(&self, context: &mut Context) -> JsValue {
        self.unboxed_step()
            .expect("the last step had no result object")
            .into_value(context)
    }

    /// Get the `[[Done]]` field of the `IteratorRecord`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn done(&self) -> bool {
        self.done
    }

    /// Updates the current result value of this iterator record.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn update_result(&mut self, result: JsValue, context: &mut Context) -> JsResult<()> {
        self.set_done_on_err(|iter| {
            // 3. If Type(result) is not Object, throw a TypeError exception.
            // 4. Return result.
            // `IteratorResult::from_value` does this for us.

            // `IteratorStep(iteratorRecord)`
            // https://tc39.es/ecma262/#sec-iteratorstep

            // 1. Let result be ? IteratorNext(iteratorRecord).
            let result = IteratorResult::from_value(result)?;
            // 2. Let done be ? IteratorComplete(result).
            // 3. If done is true, return false.
            iter.done = result.complete(context)?;

            iter.last_result = LastResult::Object(result);

            Ok(())
        })
    }

    /// `IteratorNext ( iteratorRecord [ , value ] )`
    ///
    /// The abstract operation `IteratorNext` takes argument `iteratorRecord` (an `Iterator`
    /// Record) and optional argument `value` (an ECMAScript language value) and returns either a
    /// normal completion containing an `Object` or a throw completion.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iteratornext
    pub(crate) fn next(
        &mut self,
        value: Option<&JsValue>,
        context: &mut Context,
    ) -> JsResult<IteratorResult> {
        // 1. If value is not present, then
        //     a. Let result be Completion(Call(iteratorRecord.[[NextMethod]], iteratorRecord.[[Iterator]])).
        // 2. Else,
        //     a. Let result be Completion(Call(iteratorRecord.[[NextMethod]], iteratorRecord.[[Iterator]], « value »)).
        // 3. If result is a throw completion, then
        //     a. Set iteratorRecord.[[Done]] to true.
        //     b. Return ? result.
        // 4. Set result to ! result.
        // 5. If result is not an Object, then
        //     a. Set iteratorRecord.[[Done]] to true.
        //     b. Throw a TypeError exception.
        // 6. Return result.
        // NOTE: In this case, `set_done_on_err` does all the heavylifting for us, which
        // simplifies the instructions below.
        self.set_done_on_err(|iter| {
            iter.next_method
                .call(
                    &iter.iterator.clone().into(),
                    value.map_or(&[], std::slice::from_ref),
                    context,
                )
                .and_then(IteratorResult::from_value)
        })
    }

    /// How to step this record without a result object, when its `next` is a built-in
    /// iterator's own.
    #[allow(dead_code)]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn stepper(&self) -> Option<Stepper> {
        self.stepper
    }

    /// The value of the last step if it was made without a result object and is not an entry,
    /// the common case that needs neither a [`Step`] nor a [`Context`].
    #[allow(dead_code)]
    pub(crate) fn unboxed_value(&self) -> Option<JsValue> {
        match &self.last_result {
            LastResult::Value(value) => Some(value.clone()),
            _ => None,
        }
    }

    /// The last step if it was made without a result object.
    pub(crate) fn unboxed_step(&self) -> Option<Step> {
        match &self.last_result {
            LastResult::Value(value) => Some(Step::Value(value.clone())),
            LastResult::Entry(key, value) => Some(Step::Entry(key.clone(), value.clone())),
            LastResult::Object(_) => None,
        }
    }

    /// Records the outcome of `advance` (the next value, `None` at the end, or an error) as the
    /// last step, and returns whether the iterator is done. The built-in `next` has no result
    /// object here for anyone to read, so the value is all there is.
    pub(crate) fn finish_unboxed_step(
        &mut self,
        step: JsResult<Option<JsValue>>,
        second: Option<JsValue>,
    ) -> JsResult<bool> {
        self.set_done_on_err(|iter| {
            let step = step?;
            iter.done = step.is_none();
            iter.last_result = match (step, second) {
                (Some(key), Some(value)) => LastResult::Entry(key, value),
                (step, _) => LastResult::Value(step.unwrap_or_default()),
            };
            Ok(iter.done)
        })
    }

    /// `IteratorStep ( iteratorRecord )`
    ///
    /// Updates the `IteratorRecord` and returns `true` if the next result record returned
    /// `done: true`, otherwise returns `false`. This differs slightly from the spec, but also
    /// simplifies some logic around iterators.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iteratorstep
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn step(&mut self, context: &mut Context) -> JsResult<bool> {
        self.set_done_on_err(|iter| {
            if let Some(stepper) = iter.stepper {
                let mut second = None;
                let step = stepper.advance(&iter.iterator, context, &mut second);
                return iter.finish_unboxed_step(step, second);
            }

            // 1. Let result be ? IteratorNext(iteratorRecord).
            let result = iter.next(None, context)?;

            // 2. Let done be Completion(IteratorComplete(result)).
            // 3. If done is a throw completion, then
            //     a. Set iteratorRecord.[[Done]] to true.
            //     b. Return ? done.
            // 4. Set done to ! done.
            // 5. If done is true, then
            //     a. Set iteratorRecord.[[Done]] to true.
            //     b. Return done.
            iter.done = result.complete(context)?;

            iter.last_result = LastResult::Object(result);

            // 6. Return result.
            Ok(iter.done)
        })
    }

    /// `IteratorStepValue ( iteratorRecord )`
    ///
    /// Updates the `IteratorRecord` and returns `Some(value)` if the next result record returned
    /// `done: true`, otherwise returns `None`.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iteratorstepvalue
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn step_value(&mut self, context: &mut Context) -> JsResult<Option<JsValue>> {
        // 1. Let result be ? IteratorStep(iteratorRecord).
        if self.step(context)? {
            // 2. If result is done, then
            //     a. Return done.
            Ok(None)
        } else {
            // 3. Let value be Completion(IteratorValue(result)).
            // 4. If value is a throw completion, then
            //     a. Set iteratorRecord.[[Done]] to true.
            // 5. Return ? value.
            self.value(context).map(Some)
        }
    }

    /// [`IfAbruptCloseIterator( value, iteratorRecord )`][spec], but
    /// adapted to be used inside `NativeCoroutine`.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-ifabruptcloseiterator
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn if_abrupt_close_iterator(
        &self,
        completion: CompletionRecord,
        context: &mut Context,
    ) -> CoroutineState {
        // 1. Assert: value is a Completion Record.
        // 2. If value is an abrupt completion, return ? IteratorClose(iteratorRecord, value).
        // 3. Set value to ! value.
        match completion {
            CompletionRecord::Return(value) => {
                self.close(Ok(value), context).branch()?;
                CoroutineState::Break(Ok(()))
            }
            CompletionRecord::Throw(err) => self.close(Err(err), context).branch(),
            CompletionRecord::Normal(value) => CoroutineState::Continue(value),
        }
    }

    /// `IteratorClose ( iteratorRecord, completion )`
    ///
    /// The abstract operation `IteratorClose` takes arguments `iteratorRecord` (an
    /// [Iterator Record][Self]) and `completion` (a `Completion` Record) and returns a
    /// `Completion` Record. It is used to notify an iterator that it should perform any actions it
    /// would normally perform when it has reached its completed state.
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    ///  [spec]: https://tc39.es/ecma262/#sec-iteratorclose
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn close(&self, completion: JsResult<JsValue>, context: &mut Context) -> JsResult<JsValue> {
        // 1. Assert: Type(iteratorRecord.[[Iterator]]) is Object.

        // 2. Let iterator be iteratorRecord.[[Iterator]].
        let iterator = &self.iterator;

        // 3. Let innerResult be Completion(GetMethod(iterator, "return")).
        let inner_result = iterator.get_method(js_string!("return"), context);

        // 4. If innerResult.[[Type]] is normal, then
        let inner_result = match inner_result {
            Ok(inner_result) => {
                // a. Let return be innerResult.[[Value]].
                let r#return = inner_result;

                if let Some(r#return) = r#return {
                    // c. Set innerResult to Completion(Call(return, iterator)).
                    r#return.call(&iterator.clone().into(), &[], context)
                } else {
                    // b. If return is undefined, return ? completion.
                    return completion;
                }
            }
            Err(inner_result) => {
                // 5. If completion.[[Type]] is throw, return ? completion.
                completion?;

                // 6. If innerResult.[[Type]] is throw, return ? innerResult.
                return Err(inner_result);
            }
        };

        // 5. If completion.[[Type]] is throw, return ? completion.
        let completion = completion?;

        // 6. If innerResult.[[Type]] is throw, return ? innerResult.
        let inner_result = inner_result?;

        if inner_result.is_object() {
            // 8. Return ? completion.
            Ok(completion)
        } else {
            // 7. If Type(innerResult.[[Value]]) is not Object, throw a TypeError exception.
            Err(JsNativeError::typ()
                .with_message("inner result was not an object")
                .into())
        }
    }

    /// `IteratorToList ( iteratorRecord )`
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    ///  [spec]: https://tc39.es/ecma262/#sec-iteratortolist
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_list(mut self, context: &mut Context) -> JsResult<Vec<JsValue>> {
        // 1. Let values be a new empty List.
        let mut values = Vec::new();

        // 2. Repeat,
        //     a. Let next be ? IteratorStepValue(iteratorRecord).
        while let Some(value) = self.step_value(context)? {
            // c. Append next to values.
            values.push(value);
        }

        //     b. If next is done, then
        //         i. Return values.
        Ok(values)
    }
}

/// `GetIteratorDirect ( obj )`
///
/// The abstract operation `GetIteratorDirect` takes argument `obj` (an Object)
/// and returns either a normal completion containing an Iterator Record or a
/// throw completion.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-getiteratordirect
#[doc(hidden)]
#[allow(missing_docs)]
pub fn get_iterator_direct(obj: &JsObject, context: &mut Context) -> JsResult<IteratorRecord> {
    // 1. Let nextMethod be ? Get(obj, "next").
    let next_method = obj.get(js_string!("next"), context)?;
    // 2. Let iteratorRecord be the Iterator Record { [[Iterator]]: obj, [[NextMethod]]: nextMethod, [[Done]]: false }.
    // 3. Return iteratorRecord.
    Ok(IteratorRecord::new(obj.clone(), next_method))
}

/// `GetIteratorFlattenable ( obj, stringHandling )`
///
/// The abstract operation `GetIteratorFlattenable` takes arguments `obj` (an ECMAScript
/// language value) and `stringHandling` (iterate-strings or reject-strings) and returns
/// either a normal completion containing an Iterator Record or a throw completion.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-getiteratorflattenable
#[doc(hidden)]
#[allow(missing_docs)]
pub fn get_iterator_flattenable(
    obj: &JsValue,
    iterate_strings: bool,
    context: &mut Context,
) -> JsResult<IteratorRecord> {
    // 1. If obj is not an Object, then
    if !obj.is_object() {
        // a. If stringHandling is reject-strings or obj is not a String, throw a TypeError exception.
        if !iterate_strings || !obj.is_string() {
            return Err(JsNativeError::typ()
                .with_message("GetIteratorFlattenable: value is not an object")
                .into());
        }
    }

    // 2. Let method be ? GetMethod(obj, @@iterator).
    let method = obj.get_method(JsSymbol::iterator(), context)?;

    match method {
        // 3. If method is undefined, then
        None => {
            // a. Let iterator be obj.
            let iterator = obj.as_object().ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("GetIteratorFlattenable: value is not iterable and not an object")
            })?;

            // b. Return ? GetIteratorDirect(iterator).
            get_iterator_direct(&iterator, context)
        }
        // 4. Else,
        Some(method) => {
            // a. Let iterator be ? Call(method, obj).
            let iterator = method.call(obj, &[], context)?;

            // b. If iterator is not an Object, throw a TypeError exception.
            let iterator_obj = iterator.as_object().ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("GetIteratorFlattenable: iterator result is not an object")
            })?;

            // c. Return ? GetIteratorDirect(iterator).
            get_iterator_direct(&iterator_obj, context)
        }
    }
}
