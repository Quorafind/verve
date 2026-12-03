//! Node-API (N-API v10) native addon runtime for Verve on Boa.
//!
//! Each `(addon, isolate)` pair gets its own [`NapiEnv`], while each `.node` dynamic library is
//! opened once per process and initialized per isolate. All C ABI entry points catch panics,
//! validate the owner isolate thread, and never enter JavaScript during GC sweeps.

mod async_work;
mod buffers;
mod env;
mod errors;
mod functions;
mod loader;
mod objects;
mod objects_ext;
pub mod sys;
mod tsfn;
mod v10;
mod values;

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boa_engine::object::builtins::JsArrayBuffer;
use boa_engine::{Context, JsError, JsNativeError, JsObject, JsResult, JsValue, js_string};

use crate::env::NapiEnv;

/// Callbacks supplied by the host runtime (`verve`) so `verve-napi` stays decoupled from `verve`
/// and avoids cyclic crate dependencies.
pub struct HostCallbacks {
    /// Wakes the isolate's event loop when background async work or a TSFN posts work.
    pub wake: Arc<dyn Fn() + Send + Sync>,
    /// Reports an unhandled fatal exception on the isolate thread.
    pub report_exception: fn(&mut Context, JsValue),
    /// Creates a Node `Buffer` instance from owned bytes.
    pub make_buffer: fn(&mut Context, Vec<u8>) -> JsResult<JsValue>,
    /// Wraps an existing `JsArrayBuffer` (including zero-copy external buffers) as a Node `Buffer`.
    pub make_buffer_from_ab: fn(&mut Context, JsArrayBuffer) -> JsResult<JsValue>,
    /// Checks whether a JS value is a Node `Buffer`.
    pub is_buffer: fn(&JsValue, &mut Context) -> bool,
}

/// Per-isolate N-API manager owning every loaded addon's [`NapiEnv`] and tracking active ref'd
/// async handles that keep the process alive.
pub struct NapiState {
    host: Arc<HostCallbacks>,
    envs: RefCell<Vec<Pin<Box<NapiEnv>>>>,
    active_refs: Arc<AtomicUsize>,
}

impl NapiState {
    /// Creates a new per-isolate N-API state bound to `host`.
    #[must_use]
    pub fn new(host: Arc<HostCallbacks>) -> Self {
        force_link_symbols();
        Self {
            host,
            envs: RefCell::new(Vec::new()),
            active_refs: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Loads `path` (`.node` native addon) into `module` / `exports` for this isolate.
    ///
    /// # Errors
    /// Returns a `JsError` if opening the dynamic library fails, no N-API registration entry point
    /// is found, or the addon throws while initializing.
    pub fn load_addon(
        &self,
        context: &mut Context,
        path: &Path,
        module: &JsObject,
        exports: &JsObject,
        flags: c_int,
    ) -> JsResult<()> {
        let addon = loader::load_library(path, flags).map_err(|msg| {
            let err = JsNativeError::error()
                .with_message(msg)
                .into_opaque(context);
            let _ = err.set(
                js_string!("code"),
                js_string!("ERR_DLOPEN_FAILED"),
                false,
                context,
            );
            JsError::from_opaque(err.into())
        })?;
        let Some(register) = addon.register else {
            let err = JsNativeError::error()
                .with_message(format!(
                    "Module '{}' has no N-API register function",
                    path.display()
                ))
                .into_opaque(context);
            let _ = err.set(
                js_string!("code"),
                js_string!("ERR_DLOPEN_FAILED"),
                false,
                context,
            );
            return Err(JsError::from_opaque(err.into()));
        };
        let filename = path.to_string_lossy().into_owned();
        let env_box = Box::pin(NapiEnv::new(
            filename,
            Arc::clone(&self.host),
            Arc::clone(&self.active_refs),
        ));
        let env_ptr: *mut NapiEnv = std::ptr::from_ref(env_box.as_ref().get_ref()).cast_mut();
        self.envs.borrow_mut().push(env_box);

        // SAFETY: `env_ptr` points to the heap-allocated `Box<NapiEnv>` stored in `self.envs`,
        // which is only cleared on isolate shutdown. Dropping the `RefMut` above keeps nested
        // `require()` / `process.dlopen()` re-entrant without borrow conflicts.
        let env_ref = unsafe { &*env_ptr };
        let result = env_ref.enter_context(context, |e| {
            let exports_handle = e.alloc_value(JsValue::from(exports.clone()));
            let ret = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: invoking the addon's N-API registration entry point on the isolate thread.
                unsafe { register(env_ptr, exports_handle) }
            }));
            if let Some(exc) = e.take_pending_exception() {
                return Err(JsError::from_opaque(exc));
            }
            match ret {
                Ok(new_exports) => Ok(e.read_value(new_exports)),
                Err(_) => Err(JsNativeError::error()
                    .with_message("Native addon panicked during module initialization")
                    .into()),
            }
        })?;

        if let Some(new_val) = result
            && !new_val.is_undefined()
        {
            module.set(js_string!("exports"), new_val, false, context)?;
        }
        Ok(())
    }

    /// Runs queued finalizers and completed async callbacks on the isolate thread.
    pub fn poll(&self, context: &mut Context) -> bool {
        let mut did_work = false;
        let ptrs: Vec<*mut NapiEnv> = self
            .envs
            .borrow()
            .iter()
            .map(|e| std::ptr::from_ref(e.as_ref().get_ref()).cast_mut())
            .collect();
        for ptr in ptrs {
            // SAFETY: each env stays alive in `self.envs` throughout `poll`.
            let env_ref = unsafe { &*ptr };
            if env_ref.poll(context) {
                did_work = true;
            }
        }
        did_work
    }

    /// Returns `true` while any ref'd async work or threadsafe function keeps the isolate alive.
    #[must_use]
    pub fn has_active(&self) -> bool {
        self.active_refs.load(Ordering::SeqCst) > 0
    }

    /// Runs LIFO cleanup hooks and remaining finalizers when the isolate shuts down.
    pub fn shutdown(&self, context: &mut Context) {
        let ptrs: Vec<*mut NapiEnv> = self
            .envs
            .borrow()
            .iter()
            .map(|e| std::ptr::from_ref(e.as_ref().get_ref()).cast_mut())
            .collect();
        for ptr in ptrs.into_iter().rev() {
            // SAFETY: each env is still owned by `self.envs` until cleared below.
            let env_ref = unsafe { &*ptr };
            env_ref.shutdown(context);
        }
        self.envs.borrow_mut().clear();
    }
}

/// Keeps all exported `napi_*` / `node_api_*` symbols referenced so linkers pulling from the
/// static `rlib` never omit an object file before applying the export list.
pub fn force_link_symbols() {
    force_link_p0();
    force_link_p1();
    force_link_p2();
    force_link_p3();
}

fn force_link_p0() {
    let table: &[*const c_void] = &[
        loader::napi_module_register as *const c_void,
        values::napi_get_version as *const c_void,
        values::napi_get_node_version as *const c_void,
        values::napi_open_handle_scope as *const c_void,
        values::napi_close_handle_scope as *const c_void,
        values::napi_open_escapable_handle_scope as *const c_void,
        values::napi_close_escapable_handle_scope as *const c_void,
        values::napi_escape_handle as *const c_void,
        values::napi_get_undefined as *const c_void,
        values::napi_get_null as *const c_void,
        values::napi_get_global as *const c_void,
        values::napi_get_boolean as *const c_void,
        values::napi_get_value_bool as *const c_void,
        values::napi_create_int32 as *const c_void,
        values::napi_create_uint32 as *const c_void,
        values::napi_create_int64 as *const c_void,
        values::napi_create_double as *const c_void,
        values::napi_get_value_double as *const c_void,
        values::napi_get_value_int32 as *const c_void,
        values::napi_get_value_uint32 as *const c_void,
        values::napi_get_value_int64 as *const c_void,
        values::napi_create_string_utf8 as *const c_void,
        values::napi_create_string_latin1 as *const c_void,
        values::napi_create_string_utf16 as *const c_void,
        values::napi_get_value_string_utf8 as *const c_void,
        values::napi_get_value_string_latin1 as *const c_void,
        values::napi_get_value_string_utf16 as *const c_void,
        values::napi_typeof as *const c_void,
        values::napi_coerce_to_bool as *const c_void,
        values::napi_coerce_to_number as *const c_void,
        values::napi_coerce_to_object as *const c_void,
        values::napi_coerce_to_string as *const c_void,
        values::napi_strict_equals as *const c_void,
        values::napi_instanceof as *const c_void,
        errors::napi_create_error as *const c_void,
        errors::napi_create_type_error as *const c_void,
        errors::napi_create_range_error as *const c_void,
        errors::node_api_create_syntax_error as *const c_void,
        errors::napi_throw as *const c_void,
        errors::napi_throw_error as *const c_void,
        errors::napi_throw_type_error as *const c_void,
        errors::napi_throw_range_error as *const c_void,
        errors::node_api_throw_syntax_error as *const c_void,
        errors::napi_is_error as *const c_void,
        errors::napi_is_exception_pending as *const c_void,
        errors::napi_get_and_clear_last_exception as *const c_void,
        errors::napi_get_last_error_info as *const c_void,
        errors::napi_fatal_exception as *const c_void,
        errors::napi_fatal_error as *const c_void,
        objects::napi_create_object as *const c_void,
        objects::napi_set_property as *const c_void,
        objects::napi_get_property as *const c_void,
        objects::napi_has_property as *const c_void,
        objects::napi_delete_property as *const c_void,
        objects::napi_has_own_property as *const c_void,
        objects::napi_set_named_property as *const c_void,
        objects::napi_get_named_property as *const c_void,
        objects::napi_has_named_property as *const c_void,
        objects::napi_set_element as *const c_void,
        objects::napi_get_element as *const c_void,
        objects::napi_has_element as *const c_void,
        objects::napi_delete_element as *const c_void,
        objects::napi_get_property_names as *const c_void,
        objects::napi_get_all_property_names as *const c_void,
        objects::napi_define_properties as *const c_void,
        objects::napi_get_prototype as *const c_void,
        objects::napi_object_freeze as *const c_void,
        objects::napi_object_seal as *const c_void,
        functions::napi_create_function as *const c_void,
        functions::napi_call_function as *const c_void,
        functions::napi_get_cb_info as *const c_void,
        functions::napi_get_new_target as *const c_void,
        functions::napi_new_instance as *const c_void,
        functions::napi_define_class as *const c_void,
        functions::napi_run_script as *const c_void,
    ];
    std::hint::black_box(table);
}

fn force_link_p1() {
    let table: &[*const c_void] = &[
        buffers::napi_create_array as *const c_void,
        buffers::napi_create_array_with_length as *const c_void,
        buffers::napi_is_array as *const c_void,
        buffers::napi_get_array_length as *const c_void,
        buffers::napi_create_arraybuffer as *const c_void,
        buffers::napi_create_external_arraybuffer as *const c_void,
        buffers::napi_is_arraybuffer as *const c_void,
        buffers::napi_get_arraybuffer_info as *const c_void,
        buffers::napi_detach_arraybuffer as *const c_void,
        buffers::napi_is_detached_arraybuffer as *const c_void,
        buffers::napi_create_typedarray as *const c_void,
        buffers::napi_is_typedarray as *const c_void,
        buffers::napi_get_typedarray_info as *const c_void,
        buffers::napi_create_dataview as *const c_void,
        buffers::napi_is_dataview as *const c_void,
        buffers::napi_get_dataview_info as *const c_void,
        buffers::napi_create_buffer as *const c_void,
        buffers::napi_create_buffer_copy as *const c_void,
        buffers::napi_create_external_buffer as *const c_void,
        buffers::node_api_create_buffer_from_arraybuffer as *const c_void,
        buffers::napi_is_buffer as *const c_void,
        buffers::napi_get_buffer_info as *const c_void,
        objects_ext::napi_wrap as *const c_void,
        objects_ext::napi_unwrap as *const c_void,
        objects_ext::napi_remove_wrap as *const c_void,
        objects_ext::napi_create_reference as *const c_void,
        objects_ext::napi_delete_reference as *const c_void,
        objects_ext::napi_reference_ref as *const c_void,
        objects_ext::napi_reference_unref as *const c_void,
        objects_ext::napi_get_reference_value as *const c_void,
        objects_ext::napi_create_external as *const c_void,
        objects_ext::napi_get_value_external as *const c_void,
        objects_ext::napi_add_finalizer as *const c_void,
        objects_ext::napi_set_instance_data as *const c_void,
        objects_ext::napi_get_instance_data as *const c_void,
        objects_ext::napi_type_tag_object as *const c_void,
        objects_ext::napi_check_object_type_tag as *const c_void,
        objects_ext::napi_create_promise as *const c_void,
        objects_ext::napi_resolve_deferred as *const c_void,
        objects_ext::napi_reject_deferred as *const c_void,
        objects_ext::napi_is_promise as *const c_void,
        objects_ext::napi_create_date as *const c_void,
        objects_ext::napi_is_date as *const c_void,
        objects_ext::napi_get_date_value as *const c_void,
        objects_ext::napi_create_symbol as *const c_void,
        objects_ext::napi_create_bigint_int64 as *const c_void,
        objects_ext::napi_create_bigint_uint64 as *const c_void,
        objects_ext::napi_create_bigint_words as *const c_void,
        objects_ext::napi_get_value_bigint_int64 as *const c_void,
        objects_ext::napi_get_value_bigint_uint64 as *const c_void,
        objects_ext::napi_get_value_bigint_words as *const c_void,
    ];
    std::hint::black_box(table);
}

fn force_link_p2() {
    let table: &[*const c_void] = &[
        async_work::napi_create_async_work as *const c_void,
        async_work::napi_delete_async_work as *const c_void,
        async_work::napi_queue_async_work as *const c_void,
        async_work::napi_cancel_async_work as *const c_void,
        async_work::napi_async_init as *const c_void,
        async_work::napi_async_destroy as *const c_void,
        async_work::napi_make_callback as *const c_void,
        async_work::napi_open_callback_scope as *const c_void,
        async_work::napi_close_callback_scope as *const c_void,
        async_work::napi_add_env_cleanup_hook as *const c_void,
        async_work::napi_remove_env_cleanup_hook as *const c_void,
        async_work::napi_add_async_cleanup_hook as *const c_void,
        async_work::napi_remove_async_cleanup_hook as *const c_void,
        async_work::napi_adjust_external_memory as *const c_void,
        async_work::napi_get_uv_event_loop as *const c_void,
        tsfn::napi_create_threadsafe_function as *const c_void,
        tsfn::napi_get_threadsafe_function_context as *const c_void,
        tsfn::napi_call_threadsafe_function as *const c_void,
        tsfn::napi_acquire_threadsafe_function as *const c_void,
        tsfn::napi_release_threadsafe_function as *const c_void,
        tsfn::napi_ref_threadsafe_function as *const c_void,
        tsfn::napi_unref_threadsafe_function as *const c_void,
    ];
    std::hint::black_box(table);
}

fn force_link_p3() {
    let table: &[*const c_void] = &[
        v10::node_api_symbol_for as *const c_void,
        v10::node_api_create_property_key_utf8 as *const c_void,
        v10::node_api_create_property_key_latin1 as *const c_void,
        v10::node_api_create_property_key_utf16 as *const c_void,
        v10::node_api_post_finalizer as *const c_void,
        v10::node_api_create_external_string_latin1 as *const c_void,
        v10::node_api_create_external_string_utf16 as *const c_void,
        v10::node_api_get_module_file_name as *const c_void,
    ];
    std::hint::black_box(table);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_link_exports_table_is_intact() {
        force_link_symbols();
    }
}
