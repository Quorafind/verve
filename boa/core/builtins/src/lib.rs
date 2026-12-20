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

pub mod atomics;
pub mod date;
#[cfg(feature = "annex-b")]
pub mod escape;
pub mod json;
pub mod math;
#[cfg(any(feature = "intl", feature = "temporal"))]
pub(crate) mod options;
pub mod reflect;
#[cfg(feature = "temporal")]
pub mod temporal;
pub mod uri;
pub mod weak;
pub mod weak_map;
pub mod weak_set;
pub mod wrappers;

#[cfg(test)]
mod test_support;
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
            array_push: None,
            array_pop: None,
            array_is_array: None,
            map_get: None,
            map_set: None,
            map_has: None,
            map_delete: None,
            set_add: None,
            set_has: None,
            set_delete: None,
            string_char_code_at: None,
            regexp_exec: None,
        },
    }
}
