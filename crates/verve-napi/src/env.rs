//! Per-(addon, isolate) `NapiEnv`: handle scopes, active `Context` re-entrancy guard, thread
//! ownership validation, pending exception state, `napi_extended_error_info`, and panic-safe FFI
//! entry wrappers.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::WeakJsObject;
use boa_engine::{Context, JsError, JsObject, JsValue};

use crate::HostCallbacks;
use crate::async_work::{AsyncWorkInner, CompletedWork};
use crate::sys::{
    napi_async_cleanup_hook, napi_cleanup_hook, napi_env, napi_extended_error_info, napi_finalize,
    napi_generic_failure, napi_handle_scope_mismatch, napi_invalid_arg, napi_ok,
    napi_pending_exception, napi_ref, napi_status, napi_type_tag, napi_value,
};

/// A handle-scope frame recording where its slots begin in `NapiEnv::handles`.
pub(crate) struct ScopeFrame {
    pub(crate) base: usize,
    pub(crate) escape_slot: Option<usize>,
    pub(crate) escaped: bool,
}

/// Active callback invocation info stored on a stack so nested JS <-> C calls stay isolated.
pub(crate) struct CallbackFrame {
    pub(crate) this: JsValue,
    pub(crate) args: Vec<JsValue>,
    pub(crate) new_target: JsValue,
    pub(crate) data: *mut c_void,
}

/// Entry in `NapiEnv::refs`: strong while `count > 0`, weak (`WeakJsObject`) when `count == 0`.
pub(crate) enum RefSlot {
    Strong { value: JsValue, count: u32 },
    WeakObject { weak: WeakJsObject },
    Dead,
}

/// Native pointer attached to a JS object via `napi_wrap`.
pub(crate) struct WrapEntry {
    pub(crate) weak: WeakJsObject,
    pub(crate) data: *mut c_void,
    pub(crate) finalizer_id: Option<u64>,
}

/// 128-bit type tag attached to a JS object via `napi_type_tag_object`.
pub(crate) struct TypeTagEntry {
    pub(crate) weak: WeakJsObject,
    pub(crate) tag: napi_type_tag,
}

/// Queued finalizer waiting for the event loop turn after GC (never invoked inside GC).
pub(crate) struct PendingFinalizer {
    pub(crate) id: u64,
    pub(crate) weak: WeakJsObject,
    pub(crate) data: *mut c_void,
    pub(crate) hint: *mut c_void,
    pub(crate) cb: napi_finalize,
}

/// Deferred cleanup hook registered by `napi_add_env_cleanup_hook`.
pub(crate) struct CleanupHook {
    pub(crate) fun: napi_cleanup_hook,
    pub(crate) arg: *mut c_void,
}

/// Asynchronous cleanup hook registered by `napi_add_async_cleanup_hook`.
pub(crate) struct AsyncCleanupHook {
    pub(crate) id: u64,
    pub(crate) fun: napi_async_cleanup_hook,
    pub(crate) arg: *mut c_void,
}

/// Cross-thread bridge owned jointly by `NapiEnv`, the async-work pool, and TSFN producers.
///
/// Background threads never dereference raw `*mut NapiEnv`; they push completion notices into this
/// `Arc` and invoke `wake`, checking `alive` so teardown races can never cause use-after-free.
pub(crate) struct EnvAsyncBridge {
    pub(crate) wake: Arc<dyn Fn() + Send + Sync>,
    pub(crate) alive: AtomicBool,
    pub(crate) completed_work: Mutex<VecDeque<CompletedWork>>,
    pub(crate) tsfn_ready: Mutex<VecDeque<usize>>,
}

impl EnvAsyncBridge {
    pub(crate) fn wake(&self) {
        (self.wake)();
    }

    pub(crate) fn notify_tsfn(&self, tsfn_id: usize) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut ready) = self.tsfn_ready.lock() {
            ready.push_back(tsfn_id);
        }
        self.wake();
    }
}

/// Per-(addon, isolate) N-API environment.
///
/// All mutable fields use interior mutability (`Cell` / `RefCell`) held only for brief,
/// non-reentrant critical sections so C -> JS -> C re-entrancy never panics on overlapping
/// borrows.
pub struct NapiEnv {
    pub(crate) thread_id: ThreadId,
    pub(crate) module_filename: CString,
    pub(crate) host: Arc<HostCallbacks>,
    pub(crate) active_ref_count: Arc<AtomicUsize>,
    pub(crate) async_bridge: Arc<EnvAsyncBridge>,
    pub(crate) cx: Cell<*mut Context>,
    pub(crate) handles: RefCell<Vec<JsValue>>,
    /// How many of `handles` belong to open scopes. A closed scope only lowers it, as V8 does:
    /// its slots stay readable until a later value takes them or the callback returns, because
    /// node-addon-api code commonly returns a value made inside a `Napi::HandleScope` it opened.
    pub(crate) top: Cell<usize>,
    pub(crate) scopes: RefCell<Vec<ScopeFrame>>,
    pub(crate) callbacks: RefCell<Vec<CallbackFrame>>,
    pub(crate) refs: RefCell<HashMap<usize, RefSlot>>,
    pub(crate) next_ref_id: Cell<usize>,
    pub(crate) wraps: RefCell<HashMap<usize, WrapEntry>>,
    pub(crate) type_tags: RefCell<HashMap<usize, TypeTagEntry>>,
    pub(crate) deferreds: RefCell<HashMap<usize, ResolvingFunctions>>,
    pub(crate) next_deferred_id: Cell<usize>,
    pub(crate) async_works: RefCell<HashMap<usize, Arc<AsyncWorkInner>>>,
    pub(crate) next_async_work_id: Cell<usize>,
    pub(crate) async_contexts: RefCell<HashMap<usize, Option<JsValue>>>,
    pub(crate) next_async_context_id: Cell<usize>,
    pub(crate) callback_scope_depth: Cell<usize>,
    pub(crate) tsfn_js: RefCell<HashMap<usize, Option<JsValue>>>,
    pub(crate) finalizers: RefCell<Vec<PendingFinalizer>>,
    /// The collector's count of collections when the weak tables were last swept: an object can
    /// only have died in a collection since, so a turn with none skips the sweep.
    pub(crate) swept_at: Cell<usize>,
    pub(crate) next_finalizer_id: Cell<u64>,
    pub(crate) posted_finalizers: RefCell<Vec<(*mut c_void, *mut c_void, napi_finalize)>>,
    pub(crate) pending_exception: RefCell<Option<JsValue>>,
    pub(crate) last_error: RefCell<napi_extended_error_info>,
    pub(crate) instance_data: Cell<(*mut c_void, *mut c_void, napi_finalize)>,
    pub(crate) cleanup_hooks: RefCell<Vec<CleanupHook>>,
    pub(crate) async_cleanup_hooks: RefCell<Vec<AsyncCleanupHook>>,
    pub(crate) next_async_cleanup_id: Cell<u64>,
    pub(crate) external_memory: Cell<i64>,
    pub(crate) shutting_down: Cell<bool>,
}

impl NapiEnv {
    pub(crate) fn new(
        module_filename: String,
        host: Arc<HostCallbacks>,
        active_ref_count: Arc<AtomicUsize>,
    ) -> Self {
        let async_bridge = Arc::new(EnvAsyncBridge {
            wake: Arc::clone(&host.wake),
            alive: AtomicBool::new(true),
            completed_work: Mutex::new(VecDeque::new()),
            tsfn_ready: Mutex::new(VecDeque::new()),
        });
        let module_filename = CString::new(module_filename.replace('\0', "")).unwrap_or_default();
        Self {
            thread_id: std::thread::current().id(),
            module_filename,
            host,
            active_ref_count,
            async_bridge,
            cx: Cell::new(null_mut()),
            handles: RefCell::new(Vec::with_capacity(64)),
            top: Cell::new(0),
            scopes: RefCell::new(Vec::with_capacity(16)),
            callbacks: RefCell::new(Vec::with_capacity(8)),
            refs: RefCell::new(HashMap::new()),
            next_ref_id: Cell::new(1),
            wraps: RefCell::new(HashMap::new()),
            type_tags: RefCell::new(HashMap::new()),
            deferreds: RefCell::new(HashMap::new()),
            next_deferred_id: Cell::new(1),
            async_works: RefCell::new(HashMap::new()),
            next_async_work_id: Cell::new(1),
            async_contexts: RefCell::new(HashMap::new()),
            next_async_context_id: Cell::new(1),
            callback_scope_depth: Cell::new(0),
            tsfn_js: RefCell::new(HashMap::new()),
            finalizers: RefCell::new(Vec::new()),
            swept_at: Cell::new(boa_gc::stats().collections),
            next_finalizer_id: Cell::new(1),
            posted_finalizers: RefCell::new(Vec::new()),
            pending_exception: RefCell::new(None),
            last_error: RefCell::new(napi_extended_error_info {
                error_message: null(),
                engine_reserved: null_mut(),
                engine_error_code: 0,
                error_code: napi_ok,
            }),
            instance_data: Cell::new((null_mut(), null_mut(), None)),
            cleanup_hooks: RefCell::new(Vec::new()),
            async_cleanup_hooks: RefCell::new(Vec::new()),
            next_async_cleanup_id: Cell::new(1),
            external_memory: Cell::new(0),
            shutting_down: Cell::new(false),
        }
    }

    pub(crate) fn add_active_ref(&self) {
        self.active_ref_count.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn sub_active_ref(&self) {
        self.active_ref_count.fetch_sub(1, Ordering::SeqCst);
    }

    /// Returns a stable GC-heap address key for `obj` (always paired with `WeakJsObject::upgrade`
    /// + `JsObject::equals` to prevent ABA reuse after collection).
    pub(crate) fn object_id(obj: &JsObject) -> usize {
        std::ptr::from_ref(obj.as_ref()).cast::<()>() as usize
    }

    /// Registers a weak object finalizer to run on the isolate event loop after GC.
    pub(crate) fn register_finalizer(
        &self,
        obj: &JsObject,
        data: *mut c_void,
        hint: *mut c_void,
        cb: napi_finalize,
    ) -> u64 {
        let id = self.next_finalizer_id.get();
        self.next_finalizer_id.set(id.wrapping_add(1));
        self.finalizers.borrow_mut().push(PendingFinalizer {
            id,
            weak: obj.downgrade(),
            data,
            hint,
            cb,
        });
        id
    }

    /// Cancels a previously registered finalizer by its unique ID (used by `napi_remove_wrap`).
    pub(crate) fn cancel_finalizer(&self, id: u64) {
        self.finalizers.borrow_mut().retain(|item| item.id != id);
    }

    /// Allocates a new `napi_ref` slot for `value` with the given `initial_refcount`.
    pub(crate) fn create_ref(&self, value: JsValue, initial_refcount: u32) -> napi_ref {
        let id = self.next_ref_id.get();
        self.next_ref_id.set(id.wrapping_add(1).max(1));
        let slot = if initial_refcount > 0 {
            RefSlot::Strong {
                value,
                count: initial_refcount,
            }
        } else if let Some(obj) = value.as_object() {
            RefSlot::WeakObject {
                weak: obj.downgrade(),
            }
        } else {
            RefSlot::Dead
        };
        self.refs.borrow_mut().insert(id, slot);
        id as napi_ref
    }

    pub(crate) fn is_owner_thread(&self) -> bool {
        std::thread::current().id() == self.thread_id
    }

    /// Runs `f` with `context` temporarily bound to this env and a fresh handle scope open.
    pub(crate) fn enter_context<R>(&self, context: &mut Context, f: impl FnOnce(&Self) -> R) -> R {
        let prev = self.cx.replace(std::ptr::from_mut(context));
        let scope_base = self.top.get();
        self.scopes.borrow_mut().push(ScopeFrame {
            base: scope_base,
            escape_slot: None,
            escaped: false,
        });
        struct Guard<'a> {
            env: &'a NapiEnv,
            prev: *mut Context,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Some(frame) = self.env.scopes.borrow_mut().pop() {
                    self.env.handles.borrow_mut().truncate(frame.base);
                    self.env.top.set(frame.base);
                }
                self.env.cx.set(self.prev);
            }
        }
        let _guard = Guard { env: self, prev };
        f(self)
    }

    /// Borrows the currently active Boa `Context` mutably.
    ///
    /// # Safety
    /// Caller must be on the isolate's owner thread inside an active `enter_context` frame, and
    /// must not hold another `&mut Context` simultaneously.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn context(&self) -> Option<&mut Context> {
        let ptr = self.cx.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: pointer is set by `enter_context` for the duration of the synchronous FFI call.
            Some(unsafe { &mut *ptr })
        }
    }

    /// Interns `value` in the current handle scope and returns its 1-based opaque `napi_value`.
    pub(crate) fn alloc_value(&self, value: JsValue) -> napi_value {
        (self.push_slot(value) + 1) as napi_value
    }

    /// Puts `value` in the first slot above the open scopes, reusing a closed scope's, and
    /// answers its index.
    fn push_slot(&self, value: JsValue) -> usize {
        let mut handles = self.handles.borrow_mut();
        let top = self.top.get();
        if top < handles.len() {
            handles[top] = value;
        } else {
            handles.push(value);
        }
        self.top.set(top + 1);
        top
    }

    /// Looks up a 1-based `napi_value` slot, returning a cloned `JsValue`.
    pub(crate) fn read_value(&self, handle: napi_value) -> Option<JsValue> {
        let idx = handle as usize;
        if idx == 0 {
            return None;
        }
        self.handles.borrow().get(idx - 1).cloned()
    }

    pub(crate) fn open_scope(&self, escapable: bool) -> usize {
        // Reserve one slot in the parent scope that `napi_escape_handle` will overwrite.
        let escape_slot = escapable.then(|| self.push_slot(JsValue::undefined()));
        let base = self.top.get();
        let mut scopes = self.scopes.borrow_mut();
        scopes.push(ScopeFrame {
            base,
            escape_slot,
            escaped: false,
        });
        scopes.len()
    }

    pub(crate) fn close_scope(&self, token: usize) -> napi_status {
        let mut scopes = self.scopes.borrow_mut();
        if scopes.len() != token {
            return napi_handle_scope_mismatch;
        }
        if let Some(frame) = scopes.pop() {
            self.top.set(frame.base);
        }
        napi_ok
    }

    pub(crate) fn escape_handle(
        &self,
        token: usize,
        value: JsValue,
    ) -> Result<napi_value, napi_status> {
        let mut scopes = self.scopes.borrow_mut();
        let Some(frame) = scopes.get_mut(token.wrapping_sub(1)) else {
            return Err(napi_handle_scope_mismatch);
        };
        let Some(slot) = frame.escape_slot else {
            return Err(napi_invalid_arg);
        };
        if frame.escaped {
            return Err(crate::sys::napi_escape_called_twice);
        }
        frame.escaped = true;
        drop(scopes);
        let mut handles = self.handles.borrow_mut();
        if let Some(entry) = handles.get_mut(slot) {
            *entry = value;
            Ok((slot + 1) as napi_value)
        } else {
            Err(napi_generic_failure)
        }
    }

    /// Records `code` as the last error, as Node's `napi_set_last_error` does: the message is
    /// looked up from the code only when `napi_get_last_error_info` asks for it.
    pub(crate) fn set_last_error(&self, code: napi_status) -> napi_status {
        let mut err = self.last_error.borrow_mut();
        err.error_code = code;
        err.engine_error_code = 0;
        err.engine_reserved = null_mut();
        code
    }

    /// Leaves the status a call returns as the last error, as every Node-API call does: an
    /// `napi_ok` clears it, anything else is recorded however the call came to return it.
    fn record_status(&self, status: napi_status) {
        if status == napi_ok {
            self.clear_last_error();
        } else {
            self.set_last_error(status);
        }
    }

    /// Runs module code the way Node's `CallIntoModule` does: the last error is cleared first,
    /// so the code never sees one left by an earlier call, and a panic stops at the boundary.
    /// Answers what the code returned (`None` after a panic) and the exception it left pending.
    pub(crate) fn call_into_module<R>(
        &self,
        call: impl FnOnce() -> R,
    ) -> (Option<R>, Option<JsValue>) {
        self.clear_last_error();
        let ret = catch_unwind(AssertUnwindSafe(call)).ok();
        (ret, self.take_pending_exception())
    }

    pub(crate) fn clear_last_error(&self) {
        let mut err = self.last_error.borrow_mut();
        err.error_code = napi_ok;
        err.error_message = null();
        err.engine_error_code = 0;
        err.engine_reserved = null_mut();
    }

    pub(crate) fn has_pending_exception(&self) -> bool {
        self.pending_exception.borrow().is_some()
    }

    pub(crate) fn set_pending_exception(&self, value: JsValue) {
        *self.pending_exception.borrow_mut() = Some(value);
    }

    pub(crate) fn take_pending_exception(&self) -> Option<JsValue> {
        self.pending_exception.borrow_mut().take()
    }

    /// Converts a Boa `JsError` caught during a N-API call into a pending exception and returns
    /// `napi_pending_exception`.
    pub(crate) fn catch_js_error(&self, error: JsError, context: &mut Context) -> napi_status {
        let val = error
            .into_opaque(context)
            .unwrap_or_else(|_| JsValue::undefined());
        self.set_pending_exception(val);
        self.set_last_error(napi_pending_exception)
    }

    /// Drains dead weak finalizers and explicitly posted finalizers on the isolate thread.
    pub(crate) fn run_finalizers(&self, context: &mut Context) -> bool {
        let mut ready = Vec::new();
        let collections = boa_gc::stats().collections;
        if collections != self.swept_at.replace(collections) {
            // The wrap and type-tag tables are keyed by address: entries of dead objects go now,
            // or every short-lived wrapped object would keep one until the isolate ends.
            self.wraps
                .borrow_mut()
                .retain(|_, entry| entry.weak.upgrade().is_some());
            self.type_tags
                .borrow_mut()
                .retain(|_, entry| entry.weak.upgrade().is_some());
            let mut list = self.finalizers.borrow_mut();
            let mut i = 0;
            while i < list.len() {
                if list[i].weak.upgrade().is_none() {
                    let item = list.swap_remove(i);
                    ready.push((item.data, item.hint, item.cb));
                } else {
                    i += 1;
                }
            }
        }
        {
            let mut posted = self.posted_finalizers.borrow_mut();
            ready.append(&mut posted);
        }
        if ready.is_empty() {
            return false;
        }
        let env_ptr = std::ptr::from_ref(self).cast_mut();
        self.enter_context(context, |e| {
            for (data, hint, cb) in ready {
                if let Some(fun) = cb {
                    // SAFETY: finalizer callback registered by the addon for this env.
                    let _ = e.call_into_module(|| unsafe { fun(env_ptr, data, hint) });
                }
            }
        });
        true
    }

    /// Drains completed async work, threadsafe function calls, and GC finalizers on the isolate
    /// thread. Returns `true` if any work was dispatched.
    pub(crate) fn poll(&self, context: &mut Context) -> bool {
        let mut did_work = false;
        if crate::async_work::drain_completed(self, context) {
            did_work = true;
        }
        if crate::tsfn::drain_ready(self, context) {
            did_work = true;
        }
        if self.run_finalizers(context) {
            did_work = true;
        }
        did_work
    }

    /// Runs cleanup hooks (LIFO), aborts remaining TSFNs, and runs finalizers on shutdown.
    pub(crate) fn shutdown(&self, context: &mut Context) {
        if self.shutting_down.replace(true) {
            return;
        }
        self.async_bridge.alive.store(false, Ordering::Release);
        crate::tsfn::shutdown_env(self, context);
        crate::async_work::shutdown_env(self);
        self.run_cleanup_hooks();
        self.drain_remaining_finalizers(context);
        self.refs.borrow_mut().clear();
        self.wraps.borrow_mut().clear();
        self.type_tags.borrow_mut().clear();
        self.deferreds.borrow_mut().clear();
        self.async_works.borrow_mut().clear();
        self.async_contexts.borrow_mut().clear();
        self.tsfn_js.borrow_mut().clear();
        self.handles.borrow_mut().clear();
        self.top.set(0);
    }

    fn run_cleanup_hooks(&self) {
        let async_hooks: Vec<AsyncCleanupHook> =
            std::mem::take(&mut *self.async_cleanup_hooks.borrow_mut());
        for hook in async_hooks.into_iter().rev() {
            if let Some(fun) = hook.fun {
                let handle = hook.id as crate::sys::napi_async_cleanup_hook_handle;
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: async cleanup hook registered by the addon for this env.
                    unsafe { fun(handle, hook.arg) }
                }));
            }
        }
        let hooks: Vec<CleanupHook> = std::mem::take(&mut *self.cleanup_hooks.borrow_mut());
        for hook in hooks.into_iter().rev() {
            if let Some(fun) = hook.fun {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: sync cleanup hook registered by the addon for this env.
                    unsafe { fun(hook.arg) }
                }));
            }
        }
    }

    fn drain_remaining_finalizers(&self, context: &mut Context) {
        let env_ptr = std::ptr::from_ref(self).cast_mut();
        let remaining: Vec<PendingFinalizer> = std::mem::take(&mut *self.finalizers.borrow_mut());
        let posted: Vec<_> = std::mem::take(&mut *self.posted_finalizers.borrow_mut());
        self.enter_context(context, |e| {
            for item in remaining {
                if let Some(fun) = item.cb {
                    // SAFETY: pending object finalizer registered for this env.
                    let _ = e.call_into_module(|| unsafe { fun(env_ptr, item.data, item.hint) });
                }
            }
            for (data, hint, cb) in posted {
                if let Some(fun) = cb {
                    // SAFETY: posted finalizer callback registered for this env.
                    let _ = e.call_into_module(|| unsafe { fun(env_ptr, data, hint) });
                }
            }
            let (data, hint, cb) = self.instance_data.replace((null_mut(), null_mut(), None));
            if let Some(fun) = cb {
                // SAFETY: instance-data finalizer registered via `napi_set_instance_data`.
                let _ = e.call_into_module(|| unsafe { fun(env_ptr, data, hint) });
            }
        });
    }
}

/// Validates `env` (non-null, owner thread), catches panics across FFI, invokes `body`, and,
/// when `record` is set, leaves the status it returns as the env's last error.
fn enter(env: napi_env, record: bool, body: impl FnOnce(&NapiEnv) -> napi_status) -> napi_status {
    if env.is_null() {
        return napi_invalid_arg;
    }
    // SAFETY: caller passed a live `napi_env` created by `NapiEnv::new`.
    let env_ref = unsafe { &*env };
    if !env_ref.is_owner_thread() {
        return napi_generic_failure;
    }
    let status = catch_unwind(AssertUnwindSafe(|| body(env_ref))).unwrap_or(napi_generic_failure);
    if record {
        env_ref.record_status(status);
    }
    status
}

/// Validates `env` (non-null, owner thread), catches panics across FFI, and invokes `body`.
///
/// When `allow_pending_exception` is `false`, returns `napi_pending_exception` immediately if an
/// uncaught JS exception is already pending on `env`.
pub(crate) fn napi_entry(
    env: napi_env,
    allow_pending_exception: bool,
    body: impl FnOnce(&NapiEnv, &mut Context) -> napi_status,
) -> napi_status {
    enter(env, true, |env_ref| {
        if !allow_pending_exception && env_ref.has_pending_exception() {
            return napi_pending_exception;
        }
        env_ref.clear_last_error();
        // SAFETY: validated owner thread; context pointer is active during synchronous FFI frames.
        let Some(cx) = (unsafe { env_ref.context() }) else {
            return napi_generic_failure;
        };
        body(env_ref, cx)
    })
}

/// Variant of [`napi_entry`] for APIs that do not require an active JS context (e.g.
/// `napi_is_exception_pending`, `napi_get_version`).
pub(crate) fn napi_entry_no_cx(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> napi_status,
) -> napi_status {
    enter(env, true, body)
}

/// Variant of [`napi_entry_no_cx`] that leaves the last error as `body` set it: only
/// `napi_get_last_error_info`, which reports the last error rather than replacing it.
pub(crate) fn napi_entry_keep_error(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> napi_status,
) -> napi_status {
    enter(env, false, body)
}

/// Reads a C string with either explicit byte length or `NAPI_AUTO_LENGTH` (NUL-terminated).
///
/// # Safety
/// `ptr` must be valid for `len` bytes (or NUL-terminated when `len == NAPI_AUTO_LENGTH`).
pub(crate) unsafe fn read_c_bytes<'a>(ptr: *const c_char, len: usize) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return if len == 0 { Some(&[]) } else { None };
    }
    if len == crate::sys::NAPI_AUTO_LENGTH {
        // SAFETY: NUL-terminated C string per N-API contract.
        Some(unsafe { CStr::from_ptr(ptr) }.to_bytes())
    } else {
        // SAFETY: caller guaranteed `len` readable bytes.
        Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
    }
}

/// Writes `value` to `*out` if `out` is non-null, returning `napi_invalid_arg` if null.
///
/// # Safety
/// `out` must be null or valid for writes.
pub(crate) unsafe fn write_out<T>(out: *mut T, value: T) -> napi_status {
    if out.is_null() {
        return napi_invalid_arg;
    }
    // SAFETY: checked non-null and aligned per C ABI contract.
    unsafe {
        *out = value;
    }
    napi_ok
}
