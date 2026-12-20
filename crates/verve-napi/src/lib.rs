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
mod uv_shim;
mod uv_sync;
mod v10;
mod values;

pub use errors::set_fatal_report_hook;

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

/// Optional host hooks bridging Node-API async operations and callbacks to `node:async_hooks`
/// and `node:domain`.
#[derive(Clone, Copy)]
pub struct RuntimeHooks {
    /// Fires `async_hooks` `init` for a resource and returns the allocated async ID.
    pub async_init: fn(&mut Context, &JsObject, &str) -> u64,
    /// Pushes `(async_id, resource)` onto the execution stack and fires `before` hooks.
    pub async_before: fn(&mut Context, u64, &JsObject),
    /// Fires `after` hooks and pops `async_id` from the execution stack.
    pub async_after: fn(&mut Context, u64),
    /// Schedules asynchronous `destroy` hook delivery for `async_id`.
    pub async_destroy: fn(&mut Context, u64),
    /// Enters `recv.domain` (if present and active) and returns the entered domain object.
    pub domain_enter: fn(&mut Context, &JsValue) -> Option<JsObject>,
    /// Exits a domain previously entered by `domain_enter`.
    pub domain_exit: fn(&mut Context, &JsObject),
    /// Tags a thrown JS error with the domain that was active in `napi_make_callback`.
    pub domain_attach_thrown: fn(&mut Context, &JsValue, &JsObject),
}

/// Per-isolate N-API manager owning every loaded addon's [`NapiEnv`] and tracking active ref'd
/// async handles that keep the process alive.
pub struct NapiState {
    host: Arc<HostCallbacks>,
    runtime_hooks: RefCell<Option<RuntimeHooks>>,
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
            runtime_hooks: RefCell::new(None),
            envs: RefCell::new(Vec::new()),
            active_refs: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Installs optional `async_hooks` and `domain` runtime bridges used by every addon loaded
    /// in this isolate.
    pub fn set_runtime_hooks(&self, hooks: RuntimeHooks) {
        *self.runtime_hooks.borrow_mut() = Some(hooks);
        for env in self.envs.borrow().iter() {
            env.runtime_hooks.set(Some(hooks));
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
            return Err(JsNativeError::error()
                .with_message("Module has no declared entry point.")
                .into());
        };
        let filename = module_file_url(context, module, path);
        // Node's `node_napi_env__::New`: a version below the default is raised to it, one above
        // what this runtime supports (other than the experimental one) refuses the module.
        let api_version = addon
            .api_version
            .max(sys::NODE_API_DEFAULT_MODULE_API_VERSION);
        if api_version > sys::NAPI_VERSION as i32 && api_version != sys::NAPI_VERSION_EXPERIMENTAL {
            return Err(JsNativeError::error()
                .with_message(format!(
                    "{filename} requires Node-API version {api_version}, but this version of \
                     Node.js only supports version {} add-ons.",
                    sys::NAPI_VERSION
                ))
                .into());
        }
        let env_box = Box::pin(NapiEnv::new(
            filename,
            api_version,
            Arc::clone(&self.host),
            *self.runtime_hooks.borrow(),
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
            // SAFETY: invoking the addon's N-API registration entry point on the isolate thread.
            let (ret, exc) = e.call_into_module(|| unsafe { register(env_ptr, exports_handle) });
            if let Some(exc) = exc {
                return Err(JsError::from_opaque(exc));
            }
            match ret {
                Some(new_exports) => Ok(e.read_value(new_exports)),
                None => Err(JsNativeError::error()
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

    /// Runs, right after a collection the script asked for (`gc()` with `--expose-gc`), the
    /// finalizers Node calls from the collector: those of objects of modules built with
    /// `NAPI_EXPERIMENTAL`. Other finalizers wait for [`NapiState::poll`], as in Node.
    pub fn collected(&self, context: &mut Context) {
        let ptrs: Vec<*mut NapiEnv> = self
            .envs
            .borrow()
            .iter()
            .map(|e| std::ptr::from_ref(e.as_ref().get_ref()).cast_mut())
            .collect();
        for ptr in ptrs {
            // SAFETY: each env stays alive in `self.envs` until `shutdown`.
            let env_ref = unsafe { &*ptr };
            env_ref.collected(context);
        }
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

/// Whether `--force-node-api-uncaught-exceptions-policy` is on: process-wide, as Node's option.
static FORCE_UNCAUGHT_EXCEPTIONS_POLICY: AtomicBool = AtomicBool::new(false);

/// Turns Node's `--force-node-api-uncaught-exceptions-policy` on or off: when on, an exception a
/// thread-safe function's call or finalizer leaves is uncaught even for a module built for an
/// API version below 10, which otherwise only gets the DEP0168 warning.
pub fn set_force_uncaught_exceptions_policy(on: bool) {
    FORCE_UNCAUGHT_EXCEPTIONS_POLICY.store(on, Ordering::Relaxed);
}

/// Whether [`set_force_uncaught_exceptions_policy`] turned the policy on.
pub(crate) fn force_uncaught_exceptions_policy() -> bool {
    FORCE_UNCAUGHT_EXCEPTIONS_POLICY.load(Ordering::Relaxed)
}

/// The module's file name as Node gives it to the module (`node_api_get_module_file_name`): the
/// `file://` URL of `module.filename`. Where Node has no `filename` (a bare object given to
/// `process.dlopen`) it gives `""`; the path the module was loaded from is used instead.
fn module_file_url(context: &mut Context, module: &JsObject, path: &Path) -> String {
    let filename = module
        .get(js_string!("filename"), context)
        .ok()
        .and_then(|v| v.as_string().map(|s| s.to_std_string_lossy()))
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    file_url(&filename)
}

/// The `file://` URL of a path as Node's `node::url::FromFilePath` (ada's `href_from_file`)
/// makes it: tabs and newlines dropped, `\` separating segments as `/` does, `.` and `..`
/// segments resolved (a drive letter stays), and bytes outside the URL path set
/// percent-encoded, `%` among them.
pub(crate) fn file_url(path: &str) -> String {
    let cleaned: String = path
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let rest = cleaned.strip_prefix(['/', '\\']).unwrap_or(&cleaned);
    let parts: Vec<&str> = rest.split(['/', '\\']).collect();
    let mut segments: Vec<String> = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match *part {
            "." => {}
            ".." => {
                let drive = segments.len() == 1 && is_drive_letter(&segments[0]);
                if !drive {
                    segments.pop();
                }
            }
            _ => {
                segments.push(percent_encode_path(part));
                continue;
            }
        }
        if last {
            segments.push(String::new());
        }
    }
    format!("file:///{}", segments.join("/"))
}

/// Whether a path segment is a Windows drive letter (`C:`).
fn is_drive_letter(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// A path segment with the bytes of the URL path percent-encode set (C0 controls, space, `"`,
/// `#`, `<`, `>`, `?`, `` ` ``, `{`, `}`, non-ASCII) and `%` itself encoded.
fn percent_encode_path(segment: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if b <= 0x20 || b >= 0x7F || b"\"#<>?`{}%".contains(&b) {
            let _ = write!(out, "%{b:02X}");
        } else {
            out.push(char::from(b));
        }
    }
    out
}

/// Keeps all exported `napi_*` / `node_api_*` symbols referenced so linkers pulling from the
/// static `rlib` never omit an object file before applying the export list.
pub fn force_link_symbols() {
    force_link_p0();
    force_link_p1();
    force_link_p2();
    force_link_p3();
    force_link_uv();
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

fn force_link_uv() {
    let table: &[*const c_void] = &[
        uv_shim::uv_default_loop as *const c_void,
        uv_shim::uv_async_init as *const c_void,
        uv_shim::uv_async_send as *const c_void,
        uv_shim::uv_check_init as *const c_void,
        uv_shim::uv_check_start as *const c_void,
        uv_shim::uv_check_stop as *const c_void,
        uv_shim::uv_idle_init as *const c_void,
        uv_shim::uv_idle_start as *const c_void,
        uv_shim::uv_idle_stop as *const c_void,
        uv_shim::uv_timer_init as *const c_void,
        uv_shim::uv_timer_start as *const c_void,
        uv_shim::uv_timer_stop as *const c_void,
        uv_shim::uv_timer_again as *const c_void,
        uv_shim::uv_timer_set_repeat as *const c_void,
        uv_shim::uv_timer_get_repeat as *const c_void,
        uv_shim::uv_close as *const c_void,
        uv_shim::uv_ref as *const c_void,
        uv_shim::uv_unref as *const c_void,
        uv_shim::uv_is_closing as *const c_void,
        uv_shim::uv_is_active as *const c_void,
        uv_shim::uv_queue_work as *const c_void,
        uv_shim::uv_cancel as *const c_void,
        uv_shim::uv_mutex_init as *const c_void,
        uv_shim::uv_mutex_lock as *const c_void,
        uv_shim::uv_mutex_trylock as *const c_void,
        uv_shim::uv_mutex_unlock as *const c_void,
        uv_shim::uv_mutex_destroy as *const c_void,
        uv_shim::uv_cond_init as *const c_void,
        uv_shim::uv_cond_destroy as *const c_void,
        uv_shim::uv_cond_signal as *const c_void,
        uv_shim::uv_cond_broadcast as *const c_void,
        uv_shim::uv_cond_wait as *const c_void,
        uv_shim::uv_cond_timedwait as *const c_void,
        uv_shim::uv_rwlock_init as *const c_void,
        uv_shim::uv_rwlock_destroy as *const c_void,
        uv_shim::uv_rwlock_rdlock as *const c_void,
        uv_shim::uv_rwlock_tryrdlock as *const c_void,
        uv_shim::uv_rwlock_rdunlock as *const c_void,
        uv_shim::uv_rwlock_wrlock as *const c_void,
        uv_shim::uv_rwlock_trywrlock as *const c_void,
        uv_shim::uv_rwlock_wrunlock as *const c_void,
        uv_shim::uv_sem_init as *const c_void,
        uv_shim::uv_sem_destroy as *const c_void,
        uv_shim::uv_sem_post as *const c_void,
        uv_shim::uv_sem_wait as *const c_void,
        uv_shim::uv_sem_trywait as *const c_void,
        uv_shim::uv_key_create as *const c_void,
        uv_shim::uv_key_delete as *const c_void,
        uv_shim::uv_key_get as *const c_void,
        uv_shim::uv_key_set as *const c_void,
        uv_shim::uv_once as *const c_void,
        uv_shim::uv_thread_create as *const c_void,
        uv_shim::uv_thread_join as *const c_void,
        uv_shim::uv_thread_self as *const c_void,
        uv_shim::uv_sleep as *const c_void,
        uv_shim::uv_hrtime as *const c_void,
        uv_shim::uv_now as *const c_void,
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

    /// A15: the module file name is a `file://` URL as Node's `FromFilePath` makes it.
    #[test]
    fn file_url_matches_node() {
        assert_eq!(file_url(r"E:\a\b c\m.node"), "file:///E:/a/b%20c/m.node");
        assert_eq!(
            file_url("/home/u/100%/x#y.node"),
            "file:///home/u/100%25/x%23y.node"
        );
        assert_eq!(file_url(r"C:\a\.\b\..\m.node"), "file:///C:/a/m.node");
        assert_eq!(file_url("/a/b/.."), "file:///a/");
        assert_eq!(file_url(r"D:\..\m.node"), "file:///D:/m.node");
        assert_eq!(file_url("/tmp/\u{e9}.node"), "file:///tmp/%C3%A9.node");
        assert_eq!(file_url(""), "file:///");
    }
}
