//! Boa's ECMAScript standard-library built-in object implementations.
//!
//! Exports the static `__boa_builtins_hooks` symbol consumed by `boa_core` when compiled with
//! `feature = "builtins-extern"`, enabling parallel compilation alongside `boa_jit` and faster
//! `opt-level = 1` development builds.

#![cfg_attr(test, allow(clippy::needless_raw_string_hashes))]
#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(
    unused_crate_dependencies,
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub,
    clippy::module_name_repetitions,
    clippy::redundant_pub_crate,
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    clippy::missing_errors_doc,
    clippy::let_unit_value,
    clippy::option_if_let_else,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::missing_panics_doc
)]

extern crate boa_core as boa_engine;

pub mod array;
pub mod array_buffer;
pub mod atomics;
pub mod bigint;
pub mod boolean;
pub mod dataview;
pub mod date;
#[cfg(feature = "annex-b")]
pub mod escape;
#[cfg(feature = "intl")]
pub mod intl;
pub mod iterable;
pub mod json;
pub mod map;
pub mod math;
pub mod number;
pub mod object;
#[cfg(any(feature = "intl", feature = "temporal"))]
pub(crate) mod options;
pub mod reflect;
pub mod regexp;
pub mod set;
pub mod string;
pub mod symbol;
#[cfg(feature = "temporal")]
pub mod temporal;
pub mod typed_array;
pub mod uri;
pub mod weak;
pub mod weak_map;
pub mod weak_set;
pub mod wrappers;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests_j3d;
#[cfg(test)]
pub(crate) use test_support::{TestAction, run_test_actions};

use boa_core::{
    Context, JsResult,
    builtins::{
        IntrinsicObject, global_binding,
        hooks::{BuiltinsHooks, FastBuiltinFns},
    },
    realm::Realm,
};

fn init_realm(realm: &Realm, heap: &mut boa_heap::Heap) {
    object::ObjectBuiltin::init(realm, heap);
    iterable::Iterator::init(realm, heap);
    iterable::IteratorConstructor::init(realm, heap);
    iterable::WrapForValidIterator::init(realm, heap);
    iterable::IteratorHelper::init(realm, heap);
    array::ArrayBuiltin::init(realm, heap);
    array_buffer::ArrayBufferBuiltin::init(realm, heap);
    array_buffer::SharedArrayBufferBuiltin::init(realm, heap);
    bigint::BigInt::init(realm, heap);
    boolean::Boolean::init(realm, heap);
    dataview::DataViewBuiltin::init(realm, heap);
    map::MapBuiltin::init(realm, heap);
    number::IsFinite::init(realm, heap);
    number::IsNaN::init(realm, heap);
    number::ParseInt::init(realm, heap);
    number::ParseFloat::init(realm, heap);
    number::Number::init(realm, heap);
    set::SetBuiltin::init(realm, heap);
    string::String::init(realm, heap);
    regexp::RegExpBuiltin::init(realm, heap);
    symbol::Symbol::init(realm, heap);
    typed_array::BuiltinTypedArray::init(realm, heap);
    typed_array::Int8Array::init(realm, heap);
    typed_array::Uint8Array::init(realm, heap);
    typed_array::Uint8ClampedArray::init(realm, heap);
    typed_array::Int16Array::init(realm, heap);
    typed_array::Uint16Array::init(realm, heap);
    typed_array::Int32Array::init(realm, heap);
    typed_array::Uint32Array::init(realm, heap);
    typed_array::BigInt64Array::init(realm, heap);
    typed_array::BigUint64Array::init(realm, heap);
    #[cfg(feature = "float16")]
    typed_array::Float16Array::init(realm, heap);
    typed_array::Float32Array::init(realm, heap);
    typed_array::Float64Array::init(realm, heap);
    math::Math::init(realm, heap);
    json::Json::init(realm, heap);
    date::DateBuiltin::init(realm, heap);
    reflect::Reflect::init(realm, heap);
    uri::EncodeUri::init(realm, heap);
    uri::EncodeUriComponent::init(realm, heap);
    uri::DecodeUri::init(realm, heap);
    uri::DecodeUriComponent::init(realm, heap);
    weak::WeakRef::init(realm, heap);
    weak_map::WeakMap::init(realm, heap);
    weak_set::WeakSet::init(realm, heap);
    atomics::Atomics::init(realm, heap);

    #[cfg(feature = "annex-b")]
    {
        escape::Escape::init(realm, heap);
        escape::Unescape::init(realm, heap);
    }

    #[cfg(feature = "intl")]
    {
        intl::IntlBuiltin::init(realm, heap);
        intl::Collator::init(realm, heap);
        intl::ListFormat::init(realm, heap);
        intl::Locale::init(realm, heap);
        intl::DateTimeFormat::init(realm, heap);
        intl::Segmenter::init(realm, heap);
        intl::segmenter::Segments::init(realm, heap);
        intl::segmenter::SegmentIterator::init(realm, heap);
        intl::PluralRules::init(realm, heap);
        intl::NumberFormat::init(realm, heap);
    }

    #[cfg(feature = "temporal")]
    {
        temporal::Temporal::init(realm, heap);
        temporal::Now::init(realm, heap);
        temporal::Instant::init(realm, heap);
        temporal::Duration::init(realm, heap);
        temporal::PlainDate::init(realm, heap);
        temporal::PlainTime::init(realm, heap);
        temporal::PlainDateTime::init(realm, heap);
        temporal::PlainMonthDay::init(realm, heap);
        temporal::PlainYearMonth::init(realm, heap);
        temporal::ZonedDateTime::init(realm, heap);
    }
}

fn install_globals(context: &mut Context) -> JsResult<()> {
    global_binding::<object::ObjectBuiltin>(context)?;
    global_binding::<iterable::IteratorConstructor>(context)?;
    global_binding::<array::ArrayBuiltin>(context)?;
    global_binding::<array_buffer::ArrayBufferBuiltin>(context)?;
    global_binding::<array_buffer::SharedArrayBufferBuiltin>(context)?;
    global_binding::<bigint::BigInt>(context)?;
    global_binding::<boolean::Boolean>(context)?;
    global_binding::<dataview::DataViewBuiltin>(context)?;
    global_binding::<map::MapBuiltin>(context)?;
    global_binding::<number::IsFinite>(context)?;
    global_binding::<number::IsNaN>(context)?;
    global_binding::<number::ParseInt>(context)?;
    global_binding::<number::ParseFloat>(context)?;
    global_binding::<number::Number>(context)?;
    global_binding::<set::SetBuiltin>(context)?;
    global_binding::<string::String>(context)?;
    global_binding::<regexp::RegExpBuiltin>(context)?;
    global_binding::<symbol::Symbol>(context)?;
    global_binding::<typed_array::BuiltinTypedArray>(context)?;
    global_binding::<typed_array::Int8Array>(context)?;
    global_binding::<typed_array::Uint8Array>(context)?;
    global_binding::<typed_array::Uint8ClampedArray>(context)?;
    global_binding::<typed_array::Int16Array>(context)?;
    global_binding::<typed_array::Uint16Array>(context)?;
    global_binding::<typed_array::Int32Array>(context)?;
    global_binding::<typed_array::Uint32Array>(context)?;
    global_binding::<typed_array::BigInt64Array>(context)?;
    global_binding::<typed_array::BigUint64Array>(context)?;
    #[cfg(feature = "float16")]
    global_binding::<typed_array::Float16Array>(context)?;
    global_binding::<typed_array::Float32Array>(context)?;
    global_binding::<typed_array::Float64Array>(context)?;
    global_binding::<math::Math>(context)?;
    global_binding::<json::Json>(context)?;
    global_binding::<date::DateBuiltin>(context)?;
    global_binding::<reflect::Reflect>(context)?;
    global_binding::<uri::EncodeUri>(context)?;
    global_binding::<uri::EncodeUriComponent>(context)?;
    global_binding::<uri::DecodeUri>(context)?;
    global_binding::<uri::DecodeUriComponent>(context)?;
    global_binding::<weak::WeakRef>(context)?;
    global_binding::<weak_map::WeakMap>(context)?;
    global_binding::<weak_set::WeakSet>(context)?;
    global_binding::<atomics::Atomics>(context)?;

    #[cfg(feature = "annex-b")]
    {
        global_binding::<escape::Escape>(context)?;
        global_binding::<escape::Unescape>(context)?;
    }

    #[cfg(feature = "intl")]
    global_binding::<intl::IntlBuiltin>(context)?;

    #[cfg(feature = "temporal")]
    global_binding::<temporal::Temporal>(context)?;

    Ok(())
}

/// Static link-time hook entry point resolved by `boa_core::builtins::hooks`.
#[doc(hidden)]
#[unsafe(no_mangle)]
#[allow(improper_ctypes_definitions)]
pub extern "Rust" fn __boa_builtins_hooks() -> BuiltinsHooks {
    BuiltinsHooks {
        init_realm,
        install_globals,
        json_parse: json::Json::parse,
        json_stringify: json::Json::stringify,
        date_to_iso_display: date::date_to_iso_display,
        call_array_method: array::ArrayBuiltin::dispatch,
        call_map_method: map::MapBuiltin::dispatch,
        call_set_method: set::SetBuiltin::dispatch,
        call_regexp_method: regexp::RegExpBuiltin::dispatch,
        fast_builtin_fns: FastBuiltinFns {
            math_abs: Some(math::Math::abs),
            math_sqrt: Some(math::Math::sqrt),
            math_floor: Some(math::Math::floor),
            math_ceil: Some(math::Math::ceil),
            math_trunc: Some(math::Math::trunc),
            math_imul: Some(math::Math::imul),
            math_clz32: Some(math::Math::clz32),
            reflect_get: Some(reflect::Reflect::get),
            weak_map_get: Some(weak_map::WeakMap::get),
            weak_map_set: Some(weak_map::WeakMap::set),
            weak_map_has: Some(weak_map::WeakMap::has),
            weak_map_delete: Some(weak_map::WeakMap::delete),
            array_push: Some(array::ArrayBuiltin::push),
            array_pop: Some(array::ArrayBuiltin::pop),
            array_is_array: Some(array::ArrayBuiltin::is_array),
            map_get: Some(map::MapBuiltin::get),
            map_set: Some(map::MapBuiltin::set),
            map_has: Some(map::MapBuiltin::has),
            map_delete: Some(map::MapBuiltin::delete),
            set_add: Some(set::SetBuiltin::add),
            set_has: Some(set::SetBuiltin::has),
            set_delete: Some(set::SetBuiltin::delete),
            string_char_code_at: Some(string::String::char_code_at),
            string_starts_with: Some(string::String::starts_with),
            string_ends_with: Some(string::String::ends_with),
            string_slice: Some(string::String::slice),
            string_index_of: Some(string::String::index_of),
            string_includes: Some(string::String::includes),
            regexp_exec: Some(regexp::RegExpBuiltin::exec),
            regexp_test: Some(regexp::RegExpBuiltin::test),
            object_has_own_property: Some(object::ObjectBuiltin::has_own_property),
            object_has_own: Some(object::ObjectBuiltin::has_own),
        },
    }
}
