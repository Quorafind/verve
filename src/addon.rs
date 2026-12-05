//! Native addon (`.node` / N-API) host bridge for Verve isolates.
//!
//! When the `napi` feature is enabled, each isolate lazily initializes a [`verve_napi::NapiState`]
//! wired to the realm's [`crate::WakeSlot`], exception reporter, and `Buffer` constructor/check.
//! Without the feature, every hook compiles to a zero-size stub and loading `.node` throws
//! `ERR_DLOPEN_DISABLED`.

use std::ffi::c_int;
use std::path::Path;

use boa_engine::{Context, JsObject, JsResult};

#[cfg(feature = "napi")]
use std::cell::RefCell;
#[cfg(feature = "napi")]
use std::rc::Rc;
#[cfg(feature = "napi")]
use std::sync::Arc;

#[cfg(feature = "napi")]
use boa_engine::{JsError, JsValue};

/// Per-isolate native addon manager stored inside [`crate::Shared`].
#[cfg(feature = "napi")]
#[derive(Default)]
pub(crate) struct AddonState {
    inner: RefCell<Option<Rc<verve_napi::NapiState>>>,
}

/// Returns whether this realm currently allows loading native addons.
pub(crate) fn allowed(context: &Context) -> bool {
    cfg!(feature = "napi") && crate::shared(context).network.borrow().permissions.addon
}

/// Loads `path` into `module` / `exports`, enforcing addon and filesystem read permissions and
/// materializing virtual-filesystem (e.g. `app.asar`) addons before passing them to the OS loader.
pub(crate) fn load_addon(
    context: &mut Context,
    path: &Path,
    module: &JsObject,
    exports: &JsObject,
    flags: c_int,
) -> JsResult<()> {
    if !allowed(context) {
        return Err(crate::native::coded_error(
            context,
            "Cannot load native addon because loading addons is disabled.",
            "ERR_DLOPEN_DISABLED",
        ));
    }
    #[cfg(not(feature = "napi"))]
    {
        let _ = (path, module, exports, flags);
        unreachable!()
    }
    #[cfg(feature = "napi")]
    {
        crate::permission::read(context, path)?;
        let load_path = match crate::vfs::View::of(context).materialize(path) {
            Some(Ok(real)) => real,
            Some(Err(err)) => {
                return Err(crate::native::coded_error(
                    context,
                    &format!("Cannot load native addon '{}': {err}", path.display()),
                    "ERR_DLOPEN_FAILED",
                ));
            }
            None => path.to_path_buf(),
        };
        let state = get_or_init(context);
        state.load_addon(context, &load_path, module, exports, flags)
    }
}

/// Runs queued N-API finalizers and completed async callbacks on the isolate thread.
pub(crate) fn poll(context: &mut Context) -> bool {
    #[cfg(feature = "napi")]
    {
        let state = crate::shared(context).addon.inner.borrow().clone();
        if let Some(state) = state {
            return state.poll(context);
        }
    }
    #[cfg(not(feature = "napi"))]
    let _ = context;
    false
}

/// Runs, right after `gc()` collected, the N-API finalizers Node calls from the collector.
pub(crate) fn collected(context: &mut Context) {
    #[cfg(feature = "napi")]
    {
        let state = crate::shared(context).addon.inner.borrow().clone();
        if let Some(state) = state {
            state.collected(context);
        }
    }
    #[cfg(not(feature = "napi"))]
    let _ = context;
}

/// `--force-node-api-uncaught-exceptions-policy`, for every addon this process loads.
pub(crate) fn set_force_uncaught_exceptions_policy(on: bool) {
    #[cfg(feature = "napi")]
    verve_napi::set_force_uncaught_exceptions_policy(on);
    #[cfg(not(feature = "napi"))]
    let _ = on;
}

/// Registers a host hook invoked before `napi_fatal_error` terminates the process.
pub(crate) fn set_fatal_report_hook(hook: Option<fn(Option<&str>, &str)>) {
    #[cfg(feature = "napi")]
    verve_napi::set_fatal_report_hook(hook);
    #[cfg(not(feature = "napi"))]
    let _ = hook;
}

/// Returns whether any ref'd N-API async work or threadsafe function keeps this isolate alive.
pub(crate) fn has_active(context: &Context) -> bool {
    #[cfg(feature = "napi")]
    {
        let state = crate::shared(context).addon.inner.borrow().clone();
        if let Some(state) = state {
            return state.has_active();
        }
    }
    #[cfg(not(feature = "napi"))]
    let _ = context;
    false
}

/// Runs N-API environment cleanup hooks and remaining finalizers as the isolate exits or drops.
pub(crate) fn shutdown(context: &mut Context) {
    #[cfg(feature = "napi")]
    {
        let state = crate::shared(context).addon.inner.borrow_mut().take();
        if let Some(state) = state {
            state.shutdown(context);
        }
    }
    #[cfg(not(feature = "napi"))]
    let _ = context;
}

#[cfg(feature = "napi")]
fn get_or_init(context: &Context) -> Rc<verve_napi::NapiState> {
    let shared = crate::shared(context);
    if let Some(existing) = shared.addon.inner.borrow().clone() {
        return existing;
    }
    let wake_slot = Arc::clone(&shared.wake);
    let host = Arc::new(verve_napi::HostCallbacks {
        wake: Arc::new(move || wake_slot.wake()),
        report_exception: |cx, val: JsValue| {
            crate::report(cx, &JsError::from_opaque(val));
        },
        make_buffer: crate::encoding::make_buffer,
        make_buffer_from_ab: |cx, ab| {
            let arr: JsObject =
                boa_engine::object::builtins::JsUint8Array::from_array_buffer(ab, cx)?.into();
            crate::buffer::as_buffer(cx, &arr)?;
            Ok(arr.into())
        },
        is_buffer: |val, cx| crate::buffer::is_buffer(val, cx).unwrap_or(false),
    });
    let state = Rc::new(verve_napi::NapiState::new(host));
    state.set_runtime_hooks(verve_napi::RuntimeHooks {
        async_init: |cx, resource, kind| crate::hooks::emit_init(cx, resource, kind, None),
        async_before: crate::hooks::emit_before,
        async_after: crate::hooks::emit_after,
        async_destroy: crate::hooks::schedule_destroy,
        domain_enter: crate::domain::enter_from_receiver,
        domain_exit: crate::domain::exit,
        domain_attach_thrown: crate::domain::attach_thrown,
    });
    *shared.addon.inner.borrow_mut() = Some(Rc::clone(&state));
    state
}
