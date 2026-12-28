//! Data structures that contain intrinsic objects and constructors.

use boa_heap::Trace;

#[cfg(feature = "intl")]
use crate::builtins::intl::Intl;
use crate::{
    JsSymbol,
    builtins::{Array, iterable::IteratorPrototypes, uri::UriFunctions},
    heap::HeapObj,
    js_string,
    object::{
        CONSTRUCTOR, JsFunction, JsObject, PROTOTYPE,
        protectors::Protectors,
        shape::{
            RootShape, Shape, shared_shape::template::ObjectTemplate, slot::SlotAttributes,
            v2::ShapeCell,
        },
    },
    property::{Attribute, PropertyKey},
};

/// The intrinsic objects and constructors.
///
/// `Intrinsics` is internally stored using a `Gc`, which makes it cheapily cloneable
/// for multiple references to the same set of intrinsic objects.
#[derive(Debug, Trace)]
pub struct Intrinsics {
    /// Cached standard constructors
    pub(super) constructors: StandardConstructors,
    /// Cached intrinsic objects
    pub(super) objects: IntrinsicObjects,
    /// Cached object templates.
    pub(super) templates: ObjectTemplates,
    /// Per-realm global protector cells.
    pub(super) protectors: Protectors,
}

impl Intrinsics {
    /// Creates a new set of uninitialized intrinsics.
    ///
    /// Creates all the required empty objects for every intrinsic in this realm.
    ///
    /// To initialize all the intrinsics with their spec properties, see [`Realm::initialize`].
    ///
    /// [`Realm::initialize`]: crate::realm::Realm::initialize
    pub(crate) fn uninit(root_shape: &RootShape, heap: &mut boa_heap::Heap) -> Option<Self> {
        let constructors = StandardConstructors::uninit(heap);
        let templates = ObjectTemplates::new(root_shape, &constructors, heap);
        let objects = IntrinsicObjects::uninit(heap)?;
        let protectors = Protectors::new_in(heap);

        Some(Self {
            constructors,
            objects,
            templates,
            protectors,
        })
    }

    /// Feature bitmask identifying which optional intrinsic groups are enabled in this build.
    #[must_use]
    pub(crate) const fn feature_mask() -> u32 {
        #[allow(unused_mut)]
        let mut mask = 0u32;
        #[cfg(feature = "float16")]
        {
            mask |= 1 << 0;
        }
        #[cfg(feature = "annex-b")]
        {
            mask |= 1 << 1;
        }
        #[cfg(feature = "intl")]
        {
            mask |= 1 << 2;
        }
        #[cfg(feature = "temporal")]
        {
            mask |= 1 << 3;
        }
        mask
    }

    /// Collects every intrinsic constructor, prototype, and object in deterministic slot order.
    pub(crate) fn collect_slots(&self) -> Vec<JsObject> {
        let mut out = Vec::with_capacity(144);
        self.constructors.collect_slots(&mut out);
        self.objects.collect_slots(&mut out);
        out
    }

    /// Reconstructs [`Intrinsics`] (including fresh [`ObjectTemplates`] and [`Protectors`])
    /// from the canonical slot slice produced by [`Self::collect_slots`].
    pub(crate) fn from_slots(
        slots: &[JsObject],
        root_shape: &RootShape,
        heap: &mut boa_heap::Heap,
    ) -> Option<Self> {
        let mut iter = slots.iter().cloned();
        let constructors = StandardConstructors::from_slots(&mut iter)?;
        let objects = IntrinsicObjects::from_slots(&mut iter)?;
        if iter.next().is_some() {
            return None;
        }
        let templates = ObjectTemplates::new(root_shape, &constructors, heap);
        let protectors = Protectors::new_in(heap);
        Some(Self {
            constructors,
            objects,
            templates,
            protectors,
        })
    }

    /// Return the cached intrinsic objects.
    #[inline]
    #[must_use]
    pub const fn objects(&self) -> &IntrinsicObjects {
        &self.objects
    }

    /// Return the cached standard constructors.
    #[inline]
    #[must_use]
    pub const fn constructors(&self) -> &StandardConstructors {
        &self.constructors
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn templates(&self) -> &ObjectTemplates {
        &self.templates
    }

    /// Returns this realm's global protector cells.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn protectors(&self) -> &Protectors {
        &self.protectors
    }
}

/// Stores a constructor (such as `Object`) and its corresponding prototype.
#[derive(Debug, Trace, Clone)]
pub struct StandardConstructor {
    constructor: HeapObj,
    prototype: HeapObj,
}

impl StandardConstructor {
    /// Creates an uninitialized `StandardConstructor` in `heap`.
    pub(crate) fn uninit(heap: &mut boa_heap::Heap) -> Self {
        Self {
            constructor: HeapObj::from_js_object(
                JsFunction::empty_intrinsic_function_in(true, heap).into(),
            ),
            prototype: HeapObj::from_js_object(JsObject::with_null_proto_in(heap)),
        }
    }

    /// Creates a new `StandardConstructor` from the constructor and the prototype.
    pub(crate) fn new(constructor: JsFunction, prototype: JsObject) -> Self {
        Self {
            constructor: HeapObj::from_js_object(constructor.into()),
            prototype: HeapObj::from_js_object(prototype),
        }
    }

    /// Build a constructor with a defined prototype in `heap`.
    fn with_prototype(prototype: JsObject, heap: &mut boa_heap::Heap) -> Self {
        Self {
            constructor: HeapObj::from_js_object(
                JsFunction::empty_intrinsic_function_in(true, heap).into(),
            ),
            prototype: HeapObj::from_js_object(prototype),
        }
    }

    /// Return the prototype of the constructor object.
    ///
    /// This is the same as `Object.prototype`, `Array.prototype`, etc.
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsObject {
        self.prototype.to_js_object()
    }

    /// Return the constructor object.
    ///
    /// This is the same as `Object`, `Array`, etc.
    #[inline]
    #[must_use]
    pub fn constructor(&self) -> JsObject {
        self.constructor.to_js_object()
    }
}

/// Cached core standard constructors.
#[derive(Debug, Trace)]
pub struct StandardConstructors {
    object: StandardConstructor,
    proxy: StandardConstructor,
    date: StandardConstructor,
    function: StandardConstructor,
    async_function: StandardConstructor,
    generator_function: StandardConstructor,
    async_generator_function: StandardConstructor,
    array: StandardConstructor,
    bigint: StandardConstructor,
    number: StandardConstructor,
    boolean: StandardConstructor,
    string: StandardConstructor,
    regexp: StandardConstructor,
    symbol: StandardConstructor,
    error: StandardConstructor,
    type_error: StandardConstructor,
    reference_error: StandardConstructor,
    range_error: StandardConstructor,
    syntax_error: StandardConstructor,
    eval_error: StandardConstructor,
    uri_error: StandardConstructor,
    aggregate_error: StandardConstructor,
    map: StandardConstructor,
    set: StandardConstructor,
    typed_array: StandardConstructor,
    typed_int8_array: StandardConstructor,
    typed_uint8_array: StandardConstructor,
    typed_uint8clamped_array: StandardConstructor,
    typed_int16_array: StandardConstructor,
    typed_uint16_array: StandardConstructor,
    typed_int32_array: StandardConstructor,
    typed_uint32_array: StandardConstructor,
    typed_bigint64_array: StandardConstructor,
    typed_biguint64_array: StandardConstructor,
    #[cfg(feature = "float16")]
    typed_float16_array: StandardConstructor,
    typed_float32_array: StandardConstructor,
    typed_float64_array: StandardConstructor,
    array_buffer: StandardConstructor,
    shared_array_buffer: StandardConstructor,
    data_view: StandardConstructor,
    date_time_format: StandardConstructor,
    promise: StandardConstructor,
    weak_ref: StandardConstructor,
    weak_map: StandardConstructor,
    weak_set: StandardConstructor,
    iterator: StandardConstructor,
    finalization_registry: StandardConstructor,
    #[cfg(feature = "intl")]
    collator: StandardConstructor,
    #[cfg(feature = "intl")]
    list_format: StandardConstructor,
    #[cfg(feature = "intl")]
    locale: StandardConstructor,
    #[cfg(feature = "intl")]
    segmenter: StandardConstructor,
    #[cfg(feature = "intl")]
    plural_rules: StandardConstructor,
    #[cfg(feature = "intl")]
    number_format: StandardConstructor,
    #[cfg(feature = "temporal")]
    instant: StandardConstructor,
    #[cfg(feature = "temporal")]
    plain_date_time: StandardConstructor,
    #[cfg(feature = "temporal")]
    plain_date: StandardConstructor,
    #[cfg(feature = "temporal")]
    plain_time: StandardConstructor,
    #[cfg(feature = "temporal")]
    plain_year_month: StandardConstructor,
    #[cfg(feature = "temporal")]
    plain_month_day: StandardConstructor,
    #[cfg(feature = "temporal")]
    time_zone: StandardConstructor,
    #[cfg(feature = "temporal")]
    duration: StandardConstructor,
    #[cfg(feature = "temporal")]
    zoned_date_time: StandardConstructor,
    #[cfg(feature = "temporal")]
    calendar: StandardConstructor,
}

impl StandardConstructors {
    /// Creates an uninitialized set of standard constructors in `heap`.
    pub(crate) fn uninit(heap: &mut boa_heap::Heap) -> Self {
        let obj_proto = JsObject::with_immutable_proto_in(heap);
        let arr_proto = JsObject::from_proto_and_data_in(None, Array, heap);
        let num_proto = JsObject::from_proto_and_data_in(None, 0.0, heap);
        let bool_proto = JsObject::from_proto_and_data_in(None, false, heap);
        let str_proto = JsObject::from_proto_and_data_in(None, js_string!(), heap);
        Self {
            object: StandardConstructor::with_prototype(obj_proto, heap),
            async_generator_function: StandardConstructor::uninit(heap),
            proxy: StandardConstructor::uninit(heap),
            date: StandardConstructor::uninit(heap),
            function: StandardConstructor::with_prototype(
                JsFunction::empty_intrinsic_function_in(false, heap).into(),
                heap,
            ),
            async_function: StandardConstructor::uninit(heap),
            generator_function: StandardConstructor::uninit(heap),
            array: StandardConstructor::with_prototype(arr_proto, heap),
            bigint: StandardConstructor::uninit(heap),
            number: StandardConstructor::with_prototype(num_proto, heap),
            boolean: StandardConstructor::with_prototype(bool_proto, heap),
            string: StandardConstructor::with_prototype(str_proto, heap),
            regexp: StandardConstructor::uninit(heap),
            symbol: StandardConstructor::uninit(heap),
            error: StandardConstructor::uninit(heap),
            type_error: StandardConstructor::uninit(heap),
            reference_error: StandardConstructor::uninit(heap),
            range_error: StandardConstructor::uninit(heap),
            syntax_error: StandardConstructor::uninit(heap),
            eval_error: StandardConstructor::uninit(heap),
            uri_error: StandardConstructor::uninit(heap),
            aggregate_error: StandardConstructor::uninit(heap),
            map: StandardConstructor::uninit(heap),
            set: StandardConstructor::uninit(heap),
            typed_array: StandardConstructor::uninit(heap),
            typed_int8_array: StandardConstructor::uninit(heap),
            typed_uint8_array: StandardConstructor::uninit(heap),
            typed_uint8clamped_array: StandardConstructor::uninit(heap),
            typed_int16_array: StandardConstructor::uninit(heap),
            typed_uint16_array: StandardConstructor::uninit(heap),
            typed_int32_array: StandardConstructor::uninit(heap),
            typed_uint32_array: StandardConstructor::uninit(heap),
            typed_bigint64_array: StandardConstructor::uninit(heap),
            typed_biguint64_array: StandardConstructor::uninit(heap),
            #[cfg(feature = "float16")]
            typed_float16_array: StandardConstructor::uninit(heap),
            typed_float32_array: StandardConstructor::uninit(heap),
            typed_float64_array: StandardConstructor::uninit(heap),
            array_buffer: StandardConstructor::uninit(heap),
            shared_array_buffer: StandardConstructor::uninit(heap),
            data_view: StandardConstructor::uninit(heap),
            date_time_format: StandardConstructor::uninit(heap),
            promise: StandardConstructor::uninit(heap),
            weak_ref: StandardConstructor::uninit(heap),
            weak_map: StandardConstructor::uninit(heap),
            weak_set: StandardConstructor::uninit(heap),
            iterator: StandardConstructor::uninit(heap),
            finalization_registry: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            collator: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            list_format: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            locale: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            segmenter: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            plural_rules: StandardConstructor::uninit(heap),
            #[cfg(feature = "intl")]
            number_format: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            instant: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            plain_date_time: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            plain_date: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            plain_time: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            plain_year_month: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            plain_month_day: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            time_zone: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            duration: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            zoned_date_time: StandardConstructor::uninit(heap),
            #[cfg(feature = "temporal")]
            calendar: StandardConstructor::uninit(heap),
        }
    }
    /// Collects all `(constructor, prototype)` pairs in canonical field order.
    pub(crate) fn collect_slots(&self, out: &mut Vec<JsObject>) {
        macro_rules! push_ctor {
            ($($(#[$cfg:meta])* $field:ident),* $(,)?) => {
                $(
                    $(#[$cfg])*
                    {
                        out.push(self.$field.constructor());
                        out.push(self.$field.prototype());
                    }
                )*
            };
        }
        push_ctor!(
            object,
            proxy,
            date,
            function,
            async_function,
            generator_function,
            async_generator_function,
            array,
            bigint,
            number,
            boolean,
            string,
            regexp,
            symbol,
            error,
            type_error,
            reference_error,
            range_error,
            syntax_error,
            eval_error,
            uri_error,
            aggregate_error,
            map,
            set,
            typed_array,
            typed_int8_array,
            typed_uint8_array,
            typed_uint8clamped_array,
            typed_int16_array,
            typed_uint16_array,
            typed_int32_array,
            typed_uint32_array,
            typed_bigint64_array,
            typed_biguint64_array,
            #[cfg(feature = "float16")]
            typed_float16_array,
            typed_float32_array,
            typed_float64_array,
            array_buffer,
            shared_array_buffer,
            data_view,
            date_time_format,
            promise,
            weak_ref,
            weak_map,
            weak_set,
            iterator,
            finalization_registry,
            #[cfg(feature = "intl")]
            collator,
            #[cfg(feature = "intl")]
            list_format,
            #[cfg(feature = "intl")]
            locale,
            #[cfg(feature = "intl")]
            segmenter,
            #[cfg(feature = "intl")]
            plural_rules,
            #[cfg(feature = "intl")]
            number_format,
            #[cfg(feature = "temporal")]
            instant,
            #[cfg(feature = "temporal")]
            plain_date_time,
            #[cfg(feature = "temporal")]
            plain_date,
            #[cfg(feature = "temporal")]
            plain_time,
            #[cfg(feature = "temporal")]
            plain_year_month,
            #[cfg(feature = "temporal")]
            plain_month_day,
            #[cfg(feature = "temporal")]
            time_zone,
            #[cfg(feature = "temporal")]
            duration,
            #[cfg(feature = "temporal")]
            zoned_date_time,
            #[cfg(feature = "temporal")]
            calendar,
        );
    }

    /// Reconstructs [`StandardConstructors`] from canonical `(constructor, prototype)` slots.
    pub(crate) fn from_slots(slots: &mut impl Iterator<Item = JsObject>) -> Option<Self> {
        let mut take_ctor = || -> Option<StandardConstructor> {
            let constructor = HeapObj::from_js_object(slots.next()?);
            let prototype = HeapObj::from_js_object(slots.next()?);
            Some(StandardConstructor {
                constructor,
                prototype,
            })
        };
        Some(Self {
            object: take_ctor()?,
            proxy: take_ctor()?,
            date: take_ctor()?,
            function: take_ctor()?,
            async_function: take_ctor()?,
            generator_function: take_ctor()?,
            async_generator_function: take_ctor()?,
            array: take_ctor()?,
            bigint: take_ctor()?,
            number: take_ctor()?,
            boolean: take_ctor()?,
            string: take_ctor()?,
            regexp: take_ctor()?,
            symbol: take_ctor()?,
            error: take_ctor()?,
            type_error: take_ctor()?,
            reference_error: take_ctor()?,
            range_error: take_ctor()?,
            syntax_error: take_ctor()?,
            eval_error: take_ctor()?,
            uri_error: take_ctor()?,
            aggregate_error: take_ctor()?,
            map: take_ctor()?,
            set: take_ctor()?,
            typed_array: take_ctor()?,
            typed_int8_array: take_ctor()?,
            typed_uint8_array: take_ctor()?,
            typed_uint8clamped_array: take_ctor()?,
            typed_int16_array: take_ctor()?,
            typed_uint16_array: take_ctor()?,
            typed_int32_array: take_ctor()?,
            typed_uint32_array: take_ctor()?,
            typed_bigint64_array: take_ctor()?,
            typed_biguint64_array: take_ctor()?,
            #[cfg(feature = "float16")]
            typed_float16_array: take_ctor()?,
            typed_float32_array: take_ctor()?,
            typed_float64_array: take_ctor()?,
            array_buffer: take_ctor()?,
            shared_array_buffer: take_ctor()?,
            data_view: take_ctor()?,
            date_time_format: take_ctor()?,
            promise: take_ctor()?,
            weak_ref: take_ctor()?,
            weak_map: take_ctor()?,
            weak_set: take_ctor()?,
            iterator: take_ctor()?,
            finalization_registry: take_ctor()?,
            #[cfg(feature = "intl")]
            collator: take_ctor()?,
            #[cfg(feature = "intl")]
            list_format: take_ctor()?,
            #[cfg(feature = "intl")]
            locale: take_ctor()?,
            #[cfg(feature = "intl")]
            segmenter: take_ctor()?,
            #[cfg(feature = "intl")]
            plural_rules: take_ctor()?,
            #[cfg(feature = "intl")]
            number_format: take_ctor()?,
            #[cfg(feature = "temporal")]
            instant: take_ctor()?,
            #[cfg(feature = "temporal")]
            plain_date_time: take_ctor()?,
            #[cfg(feature = "temporal")]
            plain_date: take_ctor()?,
            #[cfg(feature = "temporal")]
            plain_time: take_ctor()?,
            #[cfg(feature = "temporal")]
            plain_year_month: take_ctor()?,
            #[cfg(feature = "temporal")]
            plain_month_day: take_ctor()?,
            #[cfg(feature = "temporal")]
            time_zone: take_ctor()?,
            #[cfg(feature = "temporal")]
            duration: take_ctor()?,
            #[cfg(feature = "temporal")]
            zoned_date_time: take_ctor()?,
            #[cfg(feature = "temporal")]
            calendar: take_ctor()?,
        })
    }
}

impl StandardConstructors {
    /// Returns the `AsyncGeneratorFunction` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-asyncgeneratorfunction-constructor
    #[inline]
    #[must_use]
    pub const fn async_generator_function(&self) -> &StandardConstructor {
        &self.async_generator_function
    }

    /// Returns the `Object` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-object-constructor
    #[inline]
    #[must_use]
    pub const fn object(&self) -> &StandardConstructor {
        &self.object
    }

    /// Returns the `Proxy` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-proxy-constructor
    #[inline]
    #[must_use]
    pub const fn proxy(&self) -> &StandardConstructor {
        &self.proxy
    }

    /// Returns the `Date` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-date-constructor
    #[inline]
    #[must_use]
    pub const fn date(&self) -> &StandardConstructor {
        &self.date
    }

    /// Returns the `Function` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-function-constructor
    #[inline]
    #[must_use]
    pub const fn function(&self) -> &StandardConstructor {
        &self.function
    }

    /// Returns the `AsyncFunction` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-async-function-constructor
    #[inline]
    #[must_use]
    pub const fn async_function(&self) -> &StandardConstructor {
        &self.async_function
    }

    /// Returns the `GeneratorFunction` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-generatorfunction-constructor
    #[inline]
    #[must_use]
    pub const fn generator_function(&self) -> &StandardConstructor {
        &self.generator_function
    }

    /// Returns the `Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-array-constructor
    #[inline]
    #[must_use]
    pub const fn array(&self) -> &StandardConstructor {
        &self.array
    }

    /// Returns the `BigInt` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-bigint-constructor
    #[inline]
    #[must_use]
    pub const fn bigint(&self) -> &StandardConstructor {
        &self.bigint
    }

    /// Returns the `Number` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-number-constructor
    #[inline]
    #[must_use]
    pub const fn number(&self) -> &StandardConstructor {
        &self.number
    }

    /// Returns the `Boolean` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-boolean-constructor
    #[inline]
    #[must_use]
    pub const fn boolean(&self) -> &StandardConstructor {
        &self.boolean
    }

    /// Returns the `String` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-string-constructor
    #[inline]
    #[must_use]
    pub const fn string(&self) -> &StandardConstructor {
        &self.string
    }

    /// Returns the `RegExp` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-regexp-constructor
    #[inline]
    #[must_use]
    pub const fn regexp(&self) -> &StandardConstructor {
        &self.regexp
    }

    /// Returns the `Symbol` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-symbol-constructor
    #[inline]
    #[must_use]
    pub const fn symbol(&self) -> &StandardConstructor {
        &self.symbol
    }

    /// Returns the `Error` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-error-constructor
    #[inline]
    #[must_use]
    pub const fn error(&self) -> &StandardConstructor {
        &self.error
    }

    /// Returns the `ReferenceError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-referenceerror
    #[inline]
    #[must_use]
    pub const fn reference_error(&self) -> &StandardConstructor {
        &self.reference_error
    }

    /// Returns the `TypeError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-typeerror
    #[inline]
    #[must_use]
    pub const fn type_error(&self) -> &StandardConstructor {
        &self.type_error
    }

    /// Returns the `RangeError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-rangeerror
    #[inline]
    #[must_use]
    pub const fn range_error(&self) -> &StandardConstructor {
        &self.range_error
    }

    /// Returns the `SyntaxError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-syntaxerror
    #[inline]
    #[must_use]
    pub const fn syntax_error(&self) -> &StandardConstructor {
        &self.syntax_error
    }

    /// Returns the `EvalError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-evalerror
    #[inline]
    #[must_use]
    pub const fn eval_error(&self) -> &StandardConstructor {
        &self.eval_error
    }

    /// Returns the `URIError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-native-error-types-used-in-this-standard-urierror
    #[inline]
    #[must_use]
    pub const fn uri_error(&self) -> &StandardConstructor {
        &self.uri_error
    }

    /// Returns the `AggregateError` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-aggregate-error-constructor
    #[inline]
    #[must_use]
    pub const fn aggregate_error(&self) -> &StandardConstructor {
        &self.aggregate_error
    }

    /// Returns the `Map` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-map-constructor
    #[inline]
    #[must_use]
    pub const fn map(&self) -> &StandardConstructor {
        &self.map
    }

    /// Returns the `Set` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-set-constructor
    #[inline]
    #[must_use]
    pub const fn set(&self) -> &StandardConstructor {
        &self.set
    }

    /// Returns the `TypedArray` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_array(&self) -> &StandardConstructor {
        &self.typed_array
    }

    /// Returns the `Int8Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_int8_array(&self) -> &StandardConstructor {
        &self.typed_int8_array
    }

    /// Returns the `Uint8Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_uint8_array(&self) -> &StandardConstructor {
        &self.typed_uint8_array
    }

    /// Returns the `Uint8ClampedArray` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_uint8clamped_array(&self) -> &StandardConstructor {
        &self.typed_uint8clamped_array
    }

    /// Returns the `Int16Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_int16_array(&self) -> &StandardConstructor {
        &self.typed_int16_array
    }

    /// Returns the `Uint16Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_uint16_array(&self) -> &StandardConstructor {
        &self.typed_uint16_array
    }

    /// Returns the `Uint32Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_uint32_array(&self) -> &StandardConstructor {
        &self.typed_uint32_array
    }

    /// Returns the `Int32Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_int32_array(&self) -> &StandardConstructor {
        &self.typed_int32_array
    }

    /// Returns the `BigInt64Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_bigint64_array(&self) -> &StandardConstructor {
        &self.typed_bigint64_array
    }

    /// Returns the `BigUint64Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_biguint64_array(&self) -> &StandardConstructor {
        &self.typed_biguint64_array
    }

    /// Returns the `Float16Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[cfg(feature = "float16")]
    #[inline]
    #[must_use]
    pub const fn typed_float16_array(&self) -> &StandardConstructor {
        &self.typed_float16_array
    }

    /// Returns the `Float32Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_float32_array(&self) -> &StandardConstructor {
        &self.typed_float32_array
    }

    /// Returns the `Float64Array` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-typedarray-constructors
    #[inline]
    #[must_use]
    pub const fn typed_float64_array(&self) -> &StandardConstructor {
        &self.typed_float64_array
    }

    /// Returns the `ArrayBuffer` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraybuffer-constructor
    #[inline]
    #[must_use]
    pub const fn array_buffer(&self) -> &StandardConstructor {
        &self.array_buffer
    }

    /// Returns the `SharedArrayBuffer` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-sharedarraybuffer-constructor
    #[inline]
    #[must_use]
    pub const fn shared_array_buffer(&self) -> &StandardConstructor {
        &self.shared_array_buffer
    }

    /// Returns the `DataView` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-dataview-constructor
    #[inline]
    #[must_use]
    pub const fn data_view(&self) -> &StandardConstructor {
        &self.data_view
    }

    /// Returns the `Intl.DateTimeFormat` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-intl-datetimeformat-constructor
    #[inline]
    #[must_use]
    pub const fn date_time_format(&self) -> &StandardConstructor {
        &self.date_time_format
    }

    /// Returns the `Promise` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-promise-constructor
    #[inline]
    #[must_use]
    pub const fn promise(&self) -> &StandardConstructor {
        &self.promise
    }

    /// Returns the `WeakRef` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-weak-ref-constructor
    #[inline]
    #[must_use]
    pub const fn weak_ref(&self) -> &StandardConstructor {
        &self.weak_ref
    }

    /// Returns the `WeakMap` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-weakmap-constructor
    #[inline]
    #[must_use]
    pub const fn weak_map(&self) -> &StandardConstructor {
        &self.weak_map
    }

    /// Returns the `WeakSet` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-weakset-constructor
    #[inline]
    #[must_use]
    pub const fn weak_set(&self) -> &StandardConstructor {
        &self.weak_set
    }

    /// Returns the `Iterator` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-iterator-helpers/#sec-iterator-constructor
    #[inline]
    #[must_use]
    pub const fn iterator(&self) -> &StandardConstructor {
        &self.iterator
    }

    /// Returns the `FinalizationRegistry` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-finalization-registry-constructor
    #[inline]
    #[must_use]
    pub const fn finalization_registry(&self) -> &StandardConstructor {
        &self.finalization_registry
    }

    /// Returns the `Intl.Collator` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-intl.collator
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn collator(&self) -> &StandardConstructor {
        &self.collator
    }

    /// Returns the `Intl.ListFormat` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-Intl.ListFormat
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn list_format(&self) -> &StandardConstructor {
        &self.list_format
    }

    /// Returns the `Intl.Locale` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-Intl.Locale
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn locale(&self) -> &StandardConstructor {
        &self.locale
    }

    /// Returns the `Intl.Segmenter` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-intl.segmenter
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn segmenter(&self) -> &StandardConstructor {
        &self.segmenter
    }

    /// Returns the `Intl.PluralRules` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-intl.pluralrules
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn plural_rules(&self) -> &StandardConstructor {
        &self.plural_rules
    }

    /// Returns the `Intl.NumberFormat` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-intl.numberformat
    #[inline]
    #[must_use]
    #[cfg(feature = "intl")]
    pub const fn number_format(&self) -> &StandardConstructor {
        &self.number_format
    }

    /// Returns the `Temporal.Instant` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-instant-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn instant(&self) -> &StandardConstructor {
        &self.instant
    }

    /// Returns the `Temporal.PlainDateTime` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-plaindatetime-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn plain_date_time(&self) -> &StandardConstructor {
        &self.plain_date_time
    }

    /// Returns the `Temporal.PlainDate` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-plaindate-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn plain_date(&self) -> &StandardConstructor {
        &self.plain_date
    }

    /// Returns the `Temporal.PlainTime` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-plaintime-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn plain_time(&self) -> &StandardConstructor {
        &self.plain_time
    }

    /// Returns the `Temporal.PlainYearMonth` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-plainyearmonth-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn plain_year_month(&self) -> &StandardConstructor {
        &self.plain_year_month
    }

    /// Returns the `Temporal.PlainMonthDay` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-plainmonthday-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn plain_month_day(&self) -> &StandardConstructor {
        &self.plain_month_day
    }

    /// Returns the `Temporal.TimeZone` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-timezone-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn time_zone(&self) -> &StandardConstructor {
        &self.time_zone
    }

    /// Returns the `Temporal.Duration` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-duration-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn duration(&self) -> &StandardConstructor {
        &self.duration
    }

    /// Returns the `Temporal.ZonedDateTime` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-zoneddatetime-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn zoned_date_time(&self) -> &StandardConstructor {
        &self.zoned_date_time
    }

    /// Returns the `Temporal.Calendar` constructor.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-calendar-constructor
    #[inline]
    #[must_use]
    #[cfg(feature = "temporal")]
    pub const fn calendar(&self) -> &StandardConstructor {
        &self.calendar
    }
}

/// Cached intrinsic objects
#[derive(Debug, Trace)]
pub struct IntrinsicObjects {
    /// [`%Reflect%`](https://tc39.es/ecma262/#sec-reflect)
    reflect: HeapObj,

    /// [`%Math%`](https://tc39.es/ecma262/#sec-math)
    math: HeapObj,

    /// [`%JSON%`](https://tc39.es/ecma262/#sec-json)
    json: HeapObj,

    /// [`%ThrowTypeError%`](https://tc39.es/ecma262/#sec-%throwtypeerror%)
    throw_type_error: HeapObj,

    /// [`%Array.prototype.values%`](https://tc39.es/ecma262/#sec-array.prototype.values)
    array_prototype_values: HeapObj,

    /// [`%Array.prototype.toString%`](https://tc39.es/ecma262/#sec-array.prototype.tostring)
    array_prototype_to_string: HeapObj,

    /// Cached iterator prototypes.
    iterator_prototypes: IteratorPrototypes,

    /// [`%GeneratorFunction.prototype.prototype%`](https://tc39.es/ecma262/#sec-properties-of-generator-prototype)
    generator: HeapObj,

    /// [`%AsyncGeneratorFunction.prototype.prototype%`](https://tc39.es/ecma262/#sec-properties-of-asyncgenerator-prototype)
    async_generator: HeapObj,

    /// [`%Atomics%`](https://tc39.es/ecma262/#sec-atomics)
    atomics: HeapObj,

    /// [`%eval%`](https://tc39.es/ecma262/#sec-eval-x)
    eval: HeapObj,

    /// URI related functions
    uri_functions: UriFunctions,

    /// [`%isFinite%`](https://tc39.es/ecma262/#sec-isfinite-number)
    is_finite: HeapObj,

    /// [`%isNaN%`](https://tc39.es/ecma262/#sec-isnan-number)
    is_nan: HeapObj,

    /// [`%parseFloat%`](https://tc39.es/ecma262/#sec-parsefloat-string)
    parse_float: HeapObj,

    /// [`%parseInt%`](https://tc39.es/ecma262/#sec-parseint-string-radix)
    parse_int: HeapObj,

    /// [`%escape%`](https://tc39.es/ecma262/#sec-escape-string)
    #[cfg(feature = "annex-b")]
    escape: HeapObj,

    /// [`%unescape%`](https://tc39.es/ecma262/#sec-unescape-string)
    #[cfg(feature = "annex-b")]
    unescape: HeapObj,

    /// [`%Intl%`](https://tc39.es/ecma402/#intl-object)
    #[cfg(feature = "intl")]
    intl: HeapObj<Intl>,

    /// [`%SegmentsPrototype%`](https://tc39.es/ecma402/#sec-%segmentsprototype%-object)
    #[cfg(feature = "intl")]
    segments_prototype: HeapObj,

    /// [`%Temporal%`](https://tc39.es/proposal-temporal/#sec-temporal-objects)
    #[cfg(feature = "temporal")]
    temporal: HeapObj,

    /// [`%Temporal.Now%`](https://tc39.es/proposal-temporal/#sec-temporal-now-object)
    #[cfg(feature = "temporal")]
    now: HeapObj,
}

impl IntrinsicObjects {
    /// Creates a new set of uninitialized intrinsic objects.
    ///
    /// Creates all the required empty objects for every intrinsic object in this realm.
    ///
    /// To initialize all the intrinsic objects with their spec properties, see [`Realm::initialize`].
    ///
    /// [`Realm::initialize`]: crate::realm::Realm::initialize
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn uninit(heap: &mut boa_heap::Heap) -> Option<Self> {
        let empty_fn = |heap: &mut boa_heap::Heap| {
            HeapObj::from_js_object(JsFunction::empty_intrinsic_function_in(false, heap).into())
        };
        let empty_obj =
            |heap: &mut boa_heap::Heap| HeapObj::from_js_object(JsObject::with_null_proto_in(heap));
        Some(Self {
            reflect: empty_obj(heap),
            math: empty_obj(heap),
            json: empty_obj(heap),
            throw_type_error: empty_fn(heap),
            array_prototype_values: empty_fn(heap),
            array_prototype_to_string: empty_fn(heap),
            iterator_prototypes: IteratorPrototypes::uninit(heap),
            generator: empty_obj(heap),
            async_generator: empty_obj(heap),
            atomics: empty_obj(heap),
            eval: empty_fn(heap),
            uri_functions: UriFunctions::uninit(heap),
            is_finite: empty_fn(heap),
            is_nan: empty_fn(heap),
            parse_float: empty_fn(heap),
            parse_int: empty_fn(heap),
            #[cfg(feature = "annex-b")]
            escape: empty_fn(heap),
            #[cfg(feature = "annex-b")]
            unescape: empty_fn(heap),
            #[cfg(feature = "intl")]
            intl: HeapObj::from_js_object(JsObject::new_unique_in(None, Intl::new()?, heap)),
            #[cfg(feature = "intl")]
            segments_prototype: empty_obj(heap),
            #[cfg(feature = "temporal")]
            temporal: empty_obj(heap),
            #[cfg(feature = "temporal")]
            now: empty_obj(heap),
        })
    }

    /// Collects all intrinsic objects in canonical field order.
    pub(crate) fn collect_slots(&self, out: &mut Vec<JsObject>) {
        out.push(self.reflect.to_js_object());
        out.push(self.math.to_js_object());
        out.push(self.json.to_js_object());
        out.push(self.throw_type_error.to_js_object());
        out.push(self.array_prototype_values.to_js_object());
        out.push(self.array_prototype_to_string.to_js_object());
        self.iterator_prototypes.collect_slots(out);
        out.push(self.generator.to_js_object());
        out.push(self.async_generator.to_js_object());
        out.push(self.atomics.to_js_object());
        out.push(self.eval.to_js_object());
        self.uri_functions.collect_slots(out);
        out.push(self.is_finite.to_js_object());
        out.push(self.is_nan.to_js_object());
        out.push(self.parse_float.to_js_object());
        out.push(self.parse_int.to_js_object());
        #[cfg(feature = "annex-b")]
        {
            out.push(self.escape.to_js_object());
            out.push(self.unescape.to_js_object());
        }
        #[cfg(feature = "intl")]
        {
            out.push(self.intl.to_js_object().upcast());
            out.push(self.segments_prototype.to_js_object());
        }
        #[cfg(feature = "temporal")]
        {
            out.push(self.temporal.to_js_object());
            out.push(self.now.to_js_object());
        }
    }

    /// Reconstructs [`IntrinsicObjects`] from canonical snapshot slots.
    pub(crate) fn from_slots(slots: &mut impl Iterator<Item = JsObject>) -> Option<Self> {
        let reflect = HeapObj::from_js_object(slots.next()?);
        let math = HeapObj::from_js_object(slots.next()?);
        let json = HeapObj::from_js_object(slots.next()?);
        let throw_type_error = HeapObj::from_js_object(slots.next()?);
        let array_prototype_values = HeapObj::from_js_object(slots.next()?);
        let array_prototype_to_string = HeapObj::from_js_object(slots.next()?);
        let iterator_prototypes = IteratorPrototypes::from_slots(slots)?;
        let generator = HeapObj::from_js_object(slots.next()?);
        let async_generator = HeapObj::from_js_object(slots.next()?);
        let atomics = HeapObj::from_js_object(slots.next()?);
        let eval = HeapObj::from_js_object(slots.next()?);
        let uri_functions = UriFunctions::from_slots(slots)?;
        let is_finite = HeapObj::from_js_object(slots.next()?);
        let is_nan = HeapObj::from_js_object(slots.next()?);
        let parse_float = HeapObj::from_js_object(slots.next()?);
        let parse_int = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "annex-b")]
        let escape = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "annex-b")]
        let unescape = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "intl")]
        let intl = HeapObj::from_js_object(slots.next()?.downcast::<Intl>().ok()?);
        #[cfg(feature = "intl")]
        let segments_prototype = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "temporal")]
        let temporal = HeapObj::from_js_object(slots.next()?);
        #[cfg(feature = "temporal")]
        let now = HeapObj::from_js_object(slots.next()?);

        Some(Self {
            reflect,
            math,
            json,
            throw_type_error,
            array_prototype_values,
            array_prototype_to_string,
            iterator_prototypes,
            generator,
            async_generator,
            atomics,
            eval,
            uri_functions,
            is_finite,
            is_nan,
            parse_float,
            parse_int,
            #[cfg(feature = "annex-b")]
            escape,
            #[cfg(feature = "annex-b")]
            unescape,
            #[cfg(feature = "intl")]
            intl,
            #[cfg(feature = "intl")]
            segments_prototype,
            #[cfg(feature = "temporal")]
            temporal,
            #[cfg(feature = "temporal")]
            now,
        })
    }

    /// Gets the [`%ThrowTypeError%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-%throwtypeerror%
    #[inline]
    #[must_use]
    pub fn throw_type_error(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.throw_type_error.to_js_object())
    }

    /// Gets the [`%Array.prototype.values%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-array.prototype.values
    #[inline]
    #[must_use]
    pub fn array_prototype_values(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.array_prototype_values.to_js_object())
    }

    /// Gets the [`%Array.prototype.toString%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-array.prototype.tostring
    #[inline]
    #[must_use]
    pub fn array_prototype_to_string(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.array_prototype_to_string.to_js_object())
    }

    /// Gets the cached iterator prototypes.
    #[inline]
    #[must_use]
    pub const fn iterator_prototypes(&self) -> &IteratorPrototypes {
        &self.iterator_prototypes
    }

    /// Gets the [`%GeneratorFunction.prototype.prototype%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-generator-objects
    #[inline]
    #[must_use]
    pub fn generator(&self) -> JsObject {
        self.generator.to_js_object()
    }

    /// Gets the [`%AsyncGeneratorFunction.prototype.prototype%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-asyncgenerator-objects
    #[inline]
    #[must_use]
    pub fn async_generator(&self) -> JsObject {
        self.async_generator.to_js_object()
    }

    /// Gets the [`%Atomics%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-atomics
    #[inline]
    #[must_use]
    pub fn atomics(&self) -> JsObject {
        self.atomics.to_js_object()
    }

    /// Gets the [`%eval%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-eval-x
    #[inline]
    #[must_use]
    pub fn eval(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.eval.to_js_object())
    }

    /// Gets the URI intrinsic functions.
    #[inline]
    #[must_use]
    pub const fn uri_functions(&self) -> &UriFunctions {
        &self.uri_functions
    }

    /// Gets the [`%Reflect%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-reflect
    #[inline]
    #[must_use]
    pub fn reflect(&self) -> JsObject {
        self.reflect.to_js_object()
    }

    /// Gets the [`%Math%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-math
    #[inline]
    #[must_use]
    pub fn math(&self) -> JsObject {
        self.math.to_js_object()
    }

    /// Gets the [`%JSON%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-json
    #[inline]
    #[must_use]
    pub fn json(&self) -> JsObject {
        self.json.to_js_object()
    }

    /// Gets the [`%isFinite%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isfinite-number
    #[inline]
    #[must_use]
    pub fn is_finite(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.is_finite.to_js_object())
    }

    /// Gets the [`%isNaN%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isnan-number
    #[inline]
    #[must_use]
    pub fn is_nan(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.is_nan.to_js_object())
    }

    /// Gets the [`%parseFloat%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-parsefloat-string
    #[inline]
    #[must_use]
    pub fn parse_float(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.parse_float.to_js_object())
    }

    /// Gets the [`%parseInt%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-parseint-string-radix
    #[inline]
    #[must_use]
    pub fn parse_int(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.parse_int.to_js_object())
    }

    /// Gets the [`%escape%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-escape-string
    #[must_use]
    #[cfg(feature = "annex-b")]
    #[inline]
    pub fn escape(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.escape.to_js_object())
    }

    /// Gets the [`%unescape%`][spec] intrinsic function.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-unescape-string
    #[must_use]
    #[cfg(feature = "annex-b")]
    #[inline]
    pub fn unescape(&self) -> JsFunction {
        JsFunction::from_object_unchecked(self.unescape.to_js_object())
    }

    /// Gets the [`%Intl%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma402/#intl-object
    #[must_use]
    #[cfg(feature = "intl")]
    #[inline]
    pub fn intl(&self) -> JsObject<Intl> {
        self.intl.to_js_object()
    }

    /// Gets the [`%SegmentsPrototype%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/ecma402/#sec-%segmentsprototype%-object
    #[must_use]
    #[cfg(feature = "intl")]
    pub fn segments_prototype(&self) -> JsObject {
        self.segments_prototype.to_js_object()
    }

    /// Gets the [`%Temporal%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-objects
    #[cfg(feature = "temporal")]
    #[must_use]
    #[inline]
    pub fn temporal(&self) -> JsObject {
        self.temporal.to_js_object()
    }

    /// Gets the [`%Temporal.Now%`][spec] intrinsic object.
    ///
    /// [spec]: https://tc39.es/proposal-temporal/#sec-temporal-now-object
    #[cfg(feature = "temporal")]
    #[must_use]
    #[inline]
    pub fn now(&self) -> JsObject {
        self.now.to_js_object()
    }
}

/// Contains commonly used [`ObjectTemplate`]s.
#[derive(Debug, Trace)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct ObjectTemplates {
    iterator_result: ObjectTemplate,
    data_descriptor: ObjectTemplate,
    ordinary_object: ObjectTemplate,
    array: ObjectTemplate,
    regexp_match_array: ObjectTemplate,
    number: ObjectTemplate,
    string: ObjectTemplate,
    symbol: ObjectTemplate,
    bigint: ObjectTemplate,
    boolean: ObjectTemplate,

    regexp: ObjectTemplate,
    regexp_without_proto: ObjectTemplate,

    unmapped_arguments: ObjectTemplate,
    mapped_arguments: ObjectTemplate,

    function_with_prototype: ObjectTemplate,
    function_prototype: ObjectTemplate,

    function: ObjectTemplate,
    native_function: ObjectTemplate,
    async_function: ObjectTemplate,
    generator_function: ObjectTemplate,
    async_generator_function: ObjectTemplate,

    function_without_proto: ObjectTemplate,
    function_with_prototype_without_proto: ObjectTemplate,

    namespace: ObjectTemplate,

    with_resolvers: ObjectTemplate,

    wait_async: ObjectTemplate,
}

/// Rooted stack helper used while constructing [`ObjectTemplates`] so shapes stay live across GC.
#[derive(Clone)]
struct RootedTemplate(Shape);

impl RootedTemplate {
    fn from_root(root: &crate::object::shape::HeapShape) -> Self {
        Self(Shape::from_cell_ptr(root.cell_ptr()))
    }

    fn with_prototype(
        root: &crate::object::shape::HeapShape,
        prototype: &JsObject,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let mut t = Self::from_root(root);
        t.set_prototype(prototype, heap);
        t
    }

    fn set_prototype(&mut self, prototype: &JsObject, heap: &mut boa_heap::Heap) -> &mut Self {
        let next = ShapeCell::transition_change_prototype_in(
            self.0.cell_ptr(),
            Some(prototype.cell_ptr()),
            heap,
        );
        self.0 = Shape::from_cell_ptr(next);
        self
    }

    fn property(
        &mut self,
        key: PropertyKey,
        attribute: Attribute,
        heap: &mut boa_heap::Heap,
    ) -> &mut Self {
        let attrs = SlotAttributes::from_bits_truncate(attribute.bits());
        let next = ShapeCell::transition_add_property_in(self.0.cell_ptr(), key, attrs, heap);
        self.0 = Shape::from_cell_ptr(next);
        self
    }

    fn accessor(
        &mut self,
        key: PropertyKey,
        get: bool,
        set: bool,
        attribute: Attribute,
        heap: &mut boa_heap::Heap,
    ) -> &mut Self {
        let mut attrs = SlotAttributes::from_bits_truncate(attribute.bits());
        attrs.set(SlotAttributes::GET, get);
        attrs.set(SlotAttributes::SET, set);
        let next = ShapeCell::transition_add_property_in(self.0.cell_ptr(), key, attrs, heap);
        self.0 = Shape::from_cell_ptr(next);
        self
    }

    fn finish(&self) -> ObjectTemplate {
        ObjectTemplate::from_shape(&self.0)
    }
}

struct OrdinaryTemplates {
    ordinary_object: RootedTemplate,
    function_prototype: RootedTemplate,
    iterator_result: RootedTemplate,
    data_descriptor: RootedTemplate,
    with_resolvers: RootedTemplate,
    wait_async: RootedTemplate,
}

fn build_ordinary_templates(
    root_shape: &RootShape,
    constructors: &StandardConstructors,
    heap: &mut boa_heap::Heap,
) -> OrdinaryTemplates {
    let ordinary_root = root_shape.ordinary();
    let ordinary_object =
        RootedTemplate::with_prototype(ordinary_root, &constructors.object().prototype(), heap);

    let mut function_prototype = ordinary_object.clone();
    function_prototype.property(
        CONSTRUCTOR.into(),
        Attribute::WRITABLE | Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE,
        heap,
    );

    let mut iterator_result = ordinary_object.clone();
    iterator_result
        .property(
            js_string!("value").into(),
            Attribute::WRITABLE | Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
            heap,
        )
        .property(
            js_string!("done").into(),
            Attribute::WRITABLE | Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
            heap,
        );

    let mut data_descriptor = ordinary_object.clone();
    for key in [
        js_string!("value"),
        js_string!("writable"),
        js_string!("enumerable"),
        js_string!("configurable"),
    ] {
        data_descriptor.property(key.into(), Attribute::all(), heap);
    }

    let mut with_resolvers = ordinary_object.clone();
    with_resolvers
        .property(js_string!("promise").into(), Attribute::all(), heap)
        .property(js_string!("resolve").into(), Attribute::all(), heap)
        .property(js_string!("reject").into(), Attribute::all(), heap);

    let mut wait_async = ordinary_object.clone();
    wait_async
        .property(js_string!("async").into(), Attribute::all(), heap)
        .property(js_string!("value").into(), Attribute::all(), heap);

    OrdinaryTemplates {
        ordinary_object,
        function_prototype,
        iterator_result,
        data_descriptor,
        with_resolvers,
        wait_async,
    }
}

struct FunctionTemplates {
    function: RootedTemplate,
    native_function: RootedTemplate,
    function_without_proto: RootedTemplate,
    async_function: RootedTemplate,
    function_with_prototype: RootedTemplate,
    generator_function: RootedTemplate,
    async_generator_function: RootedTemplate,
    function_with_prototype_without_proto: RootedTemplate,
}

fn build_function_templates(
    root_shape: &RootShape,
    constructors: &StandardConstructors,
    length_key: &PropertyKey,
    heap: &mut boa_heap::Heap,
) -> FunctionTemplates {
    let function_root = root_shape.function();
    let mut function = RootedTemplate::from_root(function_root);
    function
        .property(
            length_key.clone(),
            Attribute::READONLY | Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE,
            heap,
        )
        .property(
            js_string!("name").into(),
            Attribute::READONLY | Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE,
            heap,
        );

    let function_without_proto = function.clone();
    let mut async_function = function.clone();
    let mut function_with_prototype = function.clone();
    function_with_prototype.property(
        PROTOTYPE.into(),
        Attribute::WRITABLE | Attribute::PERMANENT | Attribute::NON_ENUMERABLE,
        heap,
    );
    let mut generator_function = function_with_prototype.clone();
    let mut async_generator_function = function_with_prototype.clone();
    let function_with_prototype_without_proto = function_with_prototype.clone();

    function.set_prototype(&constructors.function().prototype(), heap);
    function_with_prototype.set_prototype(&constructors.function().prototype(), heap);
    async_function.set_prototype(&constructors.async_function().prototype(), heap);
    generator_function.set_prototype(&constructors.generator_function().prototype(), heap);
    async_generator_function
        .set_prototype(&constructors.async_generator_function().prototype(), heap);

    // Native/builtin callable objects stay on `NativeObjectCell`, never `FunctionObjectCell`.
    let mut native_function = RootedTemplate::from_root(root_shape.native());
    native_function
        .property(
            length_key.clone(),
            Attribute::READONLY | Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE,
            heap,
        )
        .property(
            js_string!("name").into(),
            Attribute::READONLY | Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE,
            heap,
        )
        .set_prototype(&constructors.function().prototype(), heap);

    FunctionTemplates {
        function,
        native_function,
        function_without_proto,
        async_function,
        function_with_prototype,
        generator_function,
        async_generator_function,
        function_with_prototype_without_proto,
    }
}

struct ArgumentsTemplates {
    unmapped: RootedTemplate,
    mapped: RootedTemplate,
}

fn build_arguments_templates(
    root_shape: &RootShape,
    constructors: &StandardConstructors,
    length_key: PropertyKey,
    heap: &mut boa_heap::Heap,
) -> ArgumentsTemplates {
    // Both UnmappedArguments and MappedArguments are NativeObjectCells, so they must derive
    // from `root_shape.native()` (never `ordinary_object`) to keep instance kinds matching.
    let mut unmapped = RootedTemplate::with_prototype(
        root_shape.native(),
        &constructors.object().prototype(),
        heap,
    );
    unmapped
        .property(
            length_key,
            Attribute::WRITABLE | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
            heap,
        )
        .property(
            JsSymbol::iterator().into(),
            Attribute::WRITABLE | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
            heap,
        );
    let mut mapped = unmapped.clone();
    unmapped.accessor(
        js_string!("callee").into(),
        true,
        true,
        Attribute::NON_ENUMERABLE | Attribute::PERMANENT,
        heap,
    );
    mapped.property(
        js_string!("callee").into(),
        Attribute::WRITABLE | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
        heap,
    );
    ArgumentsTemplates { unmapped, mapped }
}

impl ObjectTemplates {
    pub(crate) fn new(
        root_shape: &RootShape,
        constructors: &StandardConstructors,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let ord = build_ordinary_templates(root_shape, constructors, heap);
        let native_root = root_shape.native();
        let length_key: PropertyKey = js_string!("length").into();

        let array = RootedTemplate::with_prototype(
            root_shape.array(),
            &constructors.array().prototype(),
            heap,
        );
        let mut regexp_match_array = RootedTemplate(Shape::from_cell_ptr(
            ShapeCell::transition_elements_kind_in(
                array.0.cell_ptr(),
                boa_jit_abi::ElementsKind::PackedAny,
                heap,
            ),
        ));
        regexp_match_array
            .property(js_string!("index").into(), Attribute::all(), heap)
            .property(js_string!("input").into(), Attribute::all(), heap)
            .property(js_string!("groups").into(), Attribute::all(), heap);

        let number =
            RootedTemplate::with_prototype(native_root, &constructors.number().prototype(), heap);
        let symbol =
            RootedTemplate::with_prototype(native_root, &constructors.symbol().prototype(), heap);
        let bigint =
            RootedTemplate::with_prototype(native_root, &constructors.bigint().prototype(), heap);
        let boolean =
            RootedTemplate::with_prototype(native_root, &constructors.boolean().prototype(), heap);

        let mut string = RootedTemplate::from_root(native_root);
        string
            .property(
                length_key.clone(),
                Attribute::READONLY | Attribute::PERMANENT | Attribute::NON_ENUMERABLE,
                heap,
            )
            .set_prototype(&constructors.string().prototype(), heap);

        let mut regexp_without_proto = RootedTemplate::from_root(native_root);
        regexp_without_proto.property(js_string!("lastIndex").into(), Attribute::WRITABLE, heap);
        let mut regexp = regexp_without_proto.clone();
        regexp.set_prototype(&constructors.regexp().prototype(), heap);

        let fns = build_function_templates(root_shape, constructors, &length_key, heap);
        let args = build_arguments_templates(root_shape, constructors, length_key, heap);

        let mut namespace = RootedTemplate::from_root(native_root);
        namespace.property(JsSymbol::to_string_tag().into(), Attribute::empty(), heap);

        Self {
            iterator_result: ord.iterator_result.finish(),
            data_descriptor: ord.data_descriptor.finish(),
            ordinary_object: ord.ordinary_object.finish(),
            array: array.finish(),
            regexp_match_array: regexp_match_array.finish(),
            number: number.finish(),
            string: string.finish(),
            symbol: symbol.finish(),
            bigint: bigint.finish(),
            boolean: boolean.finish(),
            regexp: regexp.finish(),
            regexp_without_proto: regexp_without_proto.finish(),
            unmapped_arguments: args.unmapped.finish(),
            mapped_arguments: args.mapped.finish(),
            function_with_prototype: fns.function_with_prototype.finish(),
            function_prototype: ord.function_prototype.finish(),
            function: fns.function.finish(),
            native_function: fns.native_function.finish(),
            async_function: fns.async_function.finish(),
            generator_function: fns.generator_function.finish(),
            async_generator_function: fns.async_generator_function.finish(),
            function_without_proto: fns.function_without_proto.finish(),
            function_with_prototype_without_proto: fns
                .function_with_prototype_without_proto
                .finish(),
            namespace: namespace.finish(),
            with_resolvers: ord.with_resolvers.finish(),
            wait_async: ord.wait_async.finish(),
        }
    }

    /// Cached iterator result template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"done"`: (`WRITABLE`, `CONFIGURABLE`, `ENUMERABLE`)
    /// 3. `"value"`: (`WRITABLE`, `CONFIGURABLE`, `ENUMERABLE`)
    pub(crate) const fn iterator_result(&self) -> &ObjectTemplate {
        &self.iterator_result
    }

    pub(crate) const fn data_descriptor(&self) -> &ObjectTemplate {
        &self.data_descriptor
    }

    /// Cached ordinary object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn ordinary_object(&self) -> &ObjectTemplate {
        &self.ordinary_object
    }

    /// Cached array object template (`ArrayObjectCell`, inline `"length"`).
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Array.prototype`
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn array(&self) -> &ObjectTemplate {
        &self.array
    }

    /// Cached `RegExp.prototype.exec` match array template (`PackedAny` + `index`/`input`/`groups`).
    pub(crate) const fn regexp_match_array(&self) -> &ObjectTemplate {
        &self.regexp_match_array
    }

    /// Cached number object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Number.prototype`
    pub(crate) const fn number(&self) -> &ObjectTemplate {
        &self.number
    }

    /// Cached string object template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `PERMANENT`,`NON_ENUMERABLE`)
    /// 2. `__proto__`: `String.prototype`
    pub(crate) const fn string(&self) -> &ObjectTemplate {
        &self.string
    }

    /// Cached symbol object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Symbol.prototype`
    pub(crate) const fn symbol(&self) -> &ObjectTemplate {
        &self.symbol
    }

    /// Cached bigint object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `BigInt.prototype`
    pub(crate) const fn bigint(&self) -> &ObjectTemplate {
        &self.bigint
    }

    /// Cached boolean object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Boolean.prototype`
    pub(crate) const fn boolean(&self) -> &ObjectTemplate {
        &self.boolean
    }

    /// Cached regexp object template.
    ///
    /// Transitions:
    ///
    /// 1. `"lastIndex"`: (`WRITABLE` , `PERMANENT`,`NON_ENUMERABLE`)
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn regexp(&self) -> &ObjectTemplate {
        &self.regexp
    }

    /// Cached regexp object template without `__proto__` template.
    ///
    /// Transitions:
    ///
    /// 1. `"lastIndex"`: (`WRITABLE` , `PERMANENT`,`NON_ENUMERABLE`)
    /// 2. `__proto__`: `RegExp.prototype`
    pub(crate) const fn regexp_without_proto(&self) -> &ObjectTemplate {
        &self.regexp_without_proto
    }

    /// Cached unmapped arguments object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"length"`: (`WRITABLE`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `@@iterator`: (`WRITABLE`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 4. `get/set` `"callee"`: (`NON_ENUMERABLE`, `PERMANENT`)
    pub(crate) const fn unmapped_arguments(&self) -> &ObjectTemplate {
        &self.unmapped_arguments
    }

    /// Cached mapped arguments object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"length"`: (`WRITABLE`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `@@iterator`: (`WRITABLE`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 4. `"callee"`: (`WRITABLE`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    pub(crate) const fn mapped_arguments(&self) -> &ObjectTemplate {
        &self.mapped_arguments
    }

    /// Cached function object with `"prototype"` property template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"prototype"`: (`WRITABLE`, `PERMANENT`, `NON_ENUMERABLE`)
    /// 4. `__proto__`: `Function.prototype`
    #[doc(hidden)]
    pub const fn function_with_prototype(&self) -> &ObjectTemplate {
        &self.function_with_prototype
    }

    /// Cached constructor function object template.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"constructor"`: (`WRITABLE`, `CONFIGURABLE`, `NON_ENUMERABLE`)
    pub(crate) const fn function_prototype(&self) -> &ObjectTemplate {
        &self.function_prototype
    }

    /// Cached function object property template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `__proto__`: `Function.prototype`
    #[doc(hidden)]
    pub const fn function(&self) -> &ObjectTemplate {
        &self.function
    }

    /// Cached native/builtin function object property template (`NativeObjectCell`).
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `__proto__`: `Function.prototype`
    #[doc(hidden)]
    pub const fn native_function(&self) -> &ObjectTemplate {
        &self.native_function
    }

    /// Cached function object property template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `__proto__`: `AsyncFunction.prototype`
    pub(crate) const fn async_function(&self) -> &ObjectTemplate {
        &self.async_function
    }

    /// Cached function object property template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"prototype"`: (`WRITABLE`, `PERMANENT`, `NON_ENUMERABLE`)
    /// 4. `__proto__`: `GeneratorFunction.prototype`
    pub(crate) const fn generator_function(&self) -> &ObjectTemplate {
        &self.generator_function
    }

    /// Cached function object property template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"prototype"`: (`WRITABLE`, `PERMANENT`, `NON_ENUMERABLE`)
    /// 4. `__proto__`: `AsyncGeneratorFunction.prototype`
    pub(crate) const fn async_generator_function(&self) -> &ObjectTemplate {
        &self.async_generator_function
    }

    /// Cached function object without `__proto__` template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    pub(crate) const fn function_without_proto(&self) -> &ObjectTemplate {
        &self.function_without_proto
    }

    /// Cached function object with `"prototype"` and without `__proto__` template.
    ///
    /// Transitions:
    ///
    /// 1. `"length"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 2. `"name"`: (`READONLY`, `NON_ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"prototype"`: (`WRITABLE`, `PERMANENT`, `NON_ENUMERABLE`)
    pub(crate) const fn function_with_prototype_without_proto(&self) -> &ObjectTemplate {
        &self.function_with_prototype_without_proto
    }

    /// Cached namespace object template.
    ///
    /// Transitions:
    ///
    /// 1. `@@toStringTag`: (`READONLY`, `NON_ENUMERABLE`, `PERMANENT`)
    pub(crate) const fn namespace(&self) -> &ObjectTemplate {
        &self.namespace
    }

    /// Cached object from the `Promise.withResolvers` method.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"promise"`: (`WRITABLE`, `ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"resolve"`: (`WRITABLE`, `ENUMERABLE`, `CONFIGURABLE`)
    /// 4. `"reject"`: (`WRITABLE`, `ENUMERABLE`, `CONFIGURABLE`)
    pub(crate) const fn with_resolvers(&self) -> &ObjectTemplate {
        &self.with_resolvers
    }

    /// Cached object from the `Atomics.waitAsync` method.
    ///
    /// Transitions:
    ///
    /// 1. `__proto__`: `Object.prototype`
    /// 2. `"async"`: (`WRITABLE`, `ENUMERABLE`, `CONFIGURABLE`)
    /// 3. `"value"`: (`WRITABLE`, `ENUMERABLE`, `CONFIGURABLE`)
    #[doc(hidden)]
    pub const fn wait_async(&self) -> &ObjectTemplate {
        &self.wait_async
    }
}
