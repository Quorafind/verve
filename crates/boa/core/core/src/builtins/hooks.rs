//! Static hook surface bridging `boa_core` to `boa_builtins`.
//!
//! Keeps `Realm::initialize`, `set_default_global_bindings`, JSON module parsing, `Date` display
//! formatting, and T2 JIT builtin-function identification decoupled from the builtin method
//! implementations living in `boa_builtins`.

use std::fmt;

use crate::{
    Context, JsNativeError, JsResult, JsValue, native_function::NativeFunctionPointer, realm::Realm,
};

/// Native function pointers of hot ECMAScript builtins recognized by the T2 optimizing JIT.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Clone, Copy, Default)]
pub struct FastBuiltinFns {
    pub math_abs: Option<NativeFunctionPointer>,
    pub math_sqrt: Option<NativeFunctionPointer>,
    pub math_floor: Option<NativeFunctionPointer>,
    pub math_ceil: Option<NativeFunctionPointer>,
    pub math_trunc: Option<NativeFunctionPointer>,
    pub math_imul: Option<NativeFunctionPointer>,
    pub math_clz32: Option<NativeFunctionPointer>,
    pub reflect_get: Option<NativeFunctionPointer>,
    pub weak_map_get: Option<NativeFunctionPointer>,
    pub weak_map_set: Option<NativeFunctionPointer>,
    pub weak_map_has: Option<NativeFunctionPointer>,
    pub weak_map_delete: Option<NativeFunctionPointer>,
    pub array_push: Option<NativeFunctionPointer>,
    pub array_pop: Option<NativeFunctionPointer>,
    pub array_is_array: Option<NativeFunctionPointer>,
    pub map_get: Option<NativeFunctionPointer>,
    pub map_set: Option<NativeFunctionPointer>,
    pub map_has: Option<NativeFunctionPointer>,
    pub map_delete: Option<NativeFunctionPointer>,
    pub set_add: Option<NativeFunctionPointer>,
    pub set_has: Option<NativeFunctionPointer>,
    pub set_delete: Option<NativeFunctionPointer>,
    pub string_char_code_at: Option<NativeFunctionPointer>,
    pub string_starts_with: Option<NativeFunctionPointer>,
    pub string_ends_with: Option<NativeFunctionPointer>,
    pub string_slice: Option<NativeFunctionPointer>,
    pub string_index_of: Option<NativeFunctionPointer>,
    pub string_includes: Option<NativeFunctionPointer>,
    pub regexp_exec: Option<NativeFunctionPointer>,
    pub regexp_test: Option<NativeFunctionPointer>,
    pub object_has_own_property: Option<NativeFunctionPointer>,
    pub object_has_own: Option<NativeFunctionPointer>,
}

impl fmt::Debug for FastBuiltinFns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastBuiltinFns").finish_non_exhaustive()
    }
}

/// Dispatch tag for `JsArray` prototype method forwarding into `boa_builtins::array`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy)]
pub enum ArrayOp {
    Push,
    Pop,
    At,
    Shift,
    Unshift,
    Reverse,
    Concat,
    Join,
    Fill,
    IndexOf,
    LastIndexOf,
    Find,
    Filter,
    Map,
    Every,
    Some,
    Sort,
    Slice,
    Values,
    Splice {
        start: u32,
        delete_count: Option<u32>,
    },
    Reduce,
    ReduceRight,
    ToReversed,
    ToSorted,
    With,
}

/// Dispatch tag for `JsMap` prototype method forwarding into `boa_builtins::map`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy)]
pub enum MapOp {
    Entries,
    Keys,
    Set,
    GetSize,
    Delete,
    Get,
    Clear,
    Has,
    ForEach,
    Values,
}

/// Dispatch tag for `JsSet` prototype method forwarding into `boa_builtins::set`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy)]
pub enum SetOp {
    Add,
    Values,
    ForEach,
}

/// Dispatch tag for `JsRegExp` prototype method forwarding into `boa_builtins::regexp`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy)]
pub enum RegExpOp {
    GetHasIndices,
    GetGlobal,
    GetIgnoreCase,
    GetMultiline,
    GetDotAll,
    GetUnicode,
    GetSticky,
    GetFlags,
    GetSource,
    Test,
    Exec,
    ToString,
}

/// Static hook table linking `boa_core` to `boa_builtins`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Clone, Copy)]
pub struct BuiltinsHooks {
    pub init_realm: fn(&Realm, &mut boa_heap::Heap),
    pub install_globals: fn(&mut Context) -> JsResult<()>,
    pub json_parse: fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub json_stringify: fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub date_to_iso_display: fn(f64) -> Option<String>,
    pub call_array_method: fn(ArrayOp, &JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub call_map_method: fn(MapOp, &JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub call_set_method: fn(SetOp, &JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub call_regexp_method: fn(RegExpOp, &JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
    pub fast_builtin_fns: FastBuiltinFns,
}

impl fmt::Debug for BuiltinsHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltinsHooks").finish_non_exhaustive()
    }
}

/// Default no-op hooks used when `boa_core` runs standalone without `boa_builtins` linked.
#[doc(hidden)]
#[allow(dead_code)]
#[must_use]
pub const fn noop_hooks() -> BuiltinsHooks {
    fn init_realm(_: &Realm, _: &mut boa_heap::Heap) {}
    fn install_globals(_: &mut Context) -> JsResult<()> {
        Ok(())
    }
    fn json_parse(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: JSON.parse unavailable")
            .into())
    }
    fn json_stringify(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: JSON.stringify unavailable")
            .into())
    }
    fn date_to_iso_display(_: f64) -> Option<String> {
        None
    }
    fn call_array_method(
        _: ArrayOp,
        _: &JsValue,
        _: &[JsValue],
        _: &mut Context,
    ) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: Array prototype methods unavailable")
            .into())
    }
    fn call_map_method(_: MapOp, _: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: Map prototype methods unavailable")
            .into())
    }
    fn call_set_method(_: SetOp, _: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: Set prototype methods unavailable")
            .into())
    }
    fn call_regexp_method(
        _: RegExpOp,
        _: &JsValue,
        _: &[JsValue],
        _: &mut Context,
    ) -> JsResult<JsValue> {
        Err(JsNativeError::error()
            .with_message("boa_builtins not linked: RegExp prototype methods unavailable")
            .into())
    }
    BuiltinsHooks {
        init_realm,
        install_globals,
        json_parse,
        json_stringify,
        date_to_iso_display,
        call_array_method,
        call_map_method,
        call_set_method,
        call_regexp_method,
        fast_builtin_fns: FastBuiltinFns {
            math_abs: None,
            math_sqrt: None,
            math_floor: None,
            math_ceil: None,
            math_trunc: None,
            math_imul: None,
            math_clz32: None,
            reflect_get: None,
            weak_map_get: None,
            weak_map_set: None,
            weak_map_has: None,
            weak_map_delete: None,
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
            string_starts_with: None,
            string_ends_with: None,
            string_slice: None,
            string_index_of: None,
            string_includes: None,
            regexp_exec: None,
            regexp_test: None,
            object_has_own_property: None,
            object_has_own: None,
        },
    }
}

/// Returns the active [`BuiltinsHooks`] table.
#[doc(hidden)]
#[inline]
#[must_use]
pub fn hooks() -> BuiltinsHooks {
    #[cfg(feature = "builtins-extern")]
    {
        unsafe extern "Rust" {
            #[allow(improper_ctypes)]
            fn __boa_builtins_hooks() -> BuiltinsHooks;
        }
        // SAFETY: Linked by `boa_builtins` whenever the `builtins-extern` feature is enabled.
        unsafe { __boa_builtins_hooks() }
    }
    #[cfg(not(feature = "builtins-extern"))]
    {
        noop_hooks()
    }
}
