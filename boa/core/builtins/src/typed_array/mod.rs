//! Boa's ECMAScript `%TypedArray%` and typed-array constructor/prototype implementations.

use boa_core::{
    Context, JsArgs, JsResult, JsString,
    builtins::{
        BuiltInBuilder, BuiltInConstructor, BuiltInObject, IntrinsicObject,
        typed_array::{ClampedU8, Element, TypedArray, TypedArrayKind},
    },
    context::intrinsics::{Intrinsics, StandardConstructor, StandardConstructors},
    error::JsNativeError,
    js_string,
    object::{JsObject, internal_methods::get_prototype_from_constructor},
    property::Attribute,
    realm::Realm,
    symbol::JsSymbol,
    value::JsValue,
};

#[cfg(feature = "float16")]
use boa_core::builtins::typed_array::Float16;

mod builtin;
#[cfg(test)]
mod tests;

pub(crate) use builtin::BuiltinTypedArray;

pub(crate) trait TypedArrayMarker: BuiltInConstructor {
    type Element: Element;
    const ERASED: TypedArrayKind;
}

fn init_typed_array<T: TypedArrayMarker>(realm: &Realm, heap: &mut boa_heap::Heap) {
    let get_species = BuiltInBuilder::callable(realm, heap, BuiltinTypedArray::get_species)
        .name(js_string!("get [Symbol.species]"))
        .build();

    BuiltInBuilder::from_standard_constructor::<T>(realm, heap)
        .prototype(
            realm
                .intrinsics()
                .constructors()
                .typed_array()
                .constructor(),
        )
        .inherits(Some(
            realm.intrinsics().constructors().typed_array().prototype(),
        ))
        .static_accessor(
            JsSymbol::species(),
            Some(get_species),
            None,
            Attribute::CONFIGURABLE,
        )
        .property(
            js_string!("BYTES_PER_ELEMENT"),
            size_of::<T::Element>(),
            Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::PERMANENT,
        )
        .static_property(
            js_string!("BYTES_PER_ELEMENT"),
            size_of::<T::Element>(),
            Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::PERMANENT,
        )
        .build();
}

/// `23.2.5.1 TypedArray ( ...args )`
fn construct_typed_array<T: TypedArrayMarker>(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(JsNativeError::typ()
            .with_message(format!(
                "new target was undefined when constructing an {}",
                T::ERASED.name()
            ))
            .into());
    }

    let number_of_args = args.len();
    if number_of_args == 0 {
        return Ok(BuiltinTypedArray::allocate::<T>(new_target, 0, context)?.into());
    }

    let first_argument = &args[0];
    let Some(first_argument) = first_argument.as_object() else {
        let element_length = first_argument.to_index(context)?;
        return BuiltinTypedArray::allocate::<T>(new_target, element_length, context)
            .map(JsValue::from);
    };

    let first_argument = first_argument.clone();
    let proto = get_prototype_from_constructor(new_target, T::STANDARD_CONSTRUCTOR, context)?;

    let first_argument = match first_argument.downcast::<TypedArray>() {
        Ok(arr) => {
            return BuiltinTypedArray::initialize_from_typed_array::<T>(proto, &arr, context)
                .map(JsValue::from);
        }
        Err(obj) => obj,
    };

    let first_argument = match first_argument.into_buffer_object() {
        Ok(buf) => {
            let byte_offset = args.get_or_undefined(1);
            let length = args.get_or_undefined(2);
            return BuiltinTypedArray::initialize_from_array_buffer::<T>(
                proto,
                buf,
                byte_offset,
                length,
                context,
            )
            .map(JsValue::from);
        }
        Err(obj) => obj,
    };

    let using_iterator = first_argument.get_method(JsSymbol::iterator(), context)?;
    if let Some(using_iterator) = using_iterator {
        let values = JsValue::from(first_argument.clone())
            .get_iterator_from_method(&using_iterator, context)?
            .into_list(context)?;
        BuiltinTypedArray::initialize_from_list::<T>(proto, values, context)
    } else {
        BuiltinTypedArray::initialize_from_array_like::<T>(proto, &first_argument, context)
    }
    .map(JsValue::from)
}

macro_rules! define_typed_array {
    ($( $(#[$attr:meta])* $name:ident => ($elem:ty, $kind:expr) ),* $(,)?) => {
        $(
            $(#[$attr])*
            #[derive(Debug, Copy, Clone)]
            pub struct $name;

            $(#[$attr])*
            impl TypedArrayMarker for $name {
                type Element = $elem;
                const ERASED: TypedArrayKind = $kind;
            }

            $(#[$attr])*
            impl IntrinsicObject for $name {
                fn get(intrinsics: &Intrinsics) -> JsObject {
                    Self::STANDARD_CONSTRUCTOR(intrinsics.constructors()).constructor()
                }

                fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
                    init_typed_array::<Self>(realm, heap);
                }
            }

            $(#[$attr])*
            impl BuiltInObject for $name {
                const NAME: JsString = $kind.js_name();
                const ATTRIBUTE: Attribute = Attribute::WRITABLE
                    .union(Attribute::NON_ENUMERABLE)
                    .union(Attribute::CONFIGURABLE);
            }

            $(#[$attr])*
            impl BuiltInConstructor for $name {
                const CONSTRUCTOR_ARGUMENTS: usize = 3;
                const PROTOTYPE_STORAGE_SLOTS: usize = 1;
                const CONSTRUCTOR_STORAGE_SLOTS: usize = 3;

                const STANDARD_CONSTRUCTOR: fn(&StandardConstructors) -> &StandardConstructor =
                    $kind.standard_constructor();

                fn constructor(
                    new_target: &JsValue,
                    args: &[JsValue],
                    context: &mut Context,
                ) -> JsResult<JsValue> {
                    construct_typed_array::<Self>(new_target, args, context)
                }
            }
        )*
    };
}

define_typed_array! {
    Int8Array => (i8, TypedArrayKind::Int8),
    Uint8Array => (u8, TypedArrayKind::Uint8),
    Uint8ClampedArray => (ClampedU8, TypedArrayKind::Uint8Clamped),
    Int16Array => (i16, TypedArrayKind::Int16),
    Uint16Array => (u16, TypedArrayKind::Uint16),
    Int32Array => (i32, TypedArrayKind::Int32),
    Uint32Array => (u32, TypedArrayKind::Uint32),
    BigInt64Array => (i64, TypedArrayKind::BigInt64),
    BigUint64Array => (u64, TypedArrayKind::BigUint64),
    #[cfg(feature = "float16")]
    Float16Array => (Float16, TypedArrayKind::Float16),
    Float32Array => (f32, TypedArrayKind::Float32),
    Float64Array => (f64, TypedArrayKind::Float64),
}
