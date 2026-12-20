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
use boa_engine::symbol::WeakJsSymbol;
use boa_engine::{Context, JsError, JsObject, JsResult, JsValue, js_string};

use crate::async_work::{AsyncCleanupState, AsyncWorkInner, CompletedWork};
use crate::sys::{
    NAPI_VERSION_EXPERIMENTAL, napi_async_cleanup_hook, napi_cleanup_hook, napi_env,
    napi_extended_error_info, napi_finalize, napi_generic_failure, napi_handle_scope_mismatch,
    napi_invalid_arg, napi_ok, napi_pending_exception, napi_ref, napi_status, napi_type_tag,
    napi_value,
};
use crate::uv_shim::UvLoop;
use crate::{HostCallbacks, RuntimeHooks};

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

/// Entry in `NapiEnv::refs`: strong while `count > 0`, weak when `count == 0` and the value can
/// be held weakly, dead otherwise (V8 resets the handle of a primitive then).
pub(crate) enum RefSlot {
    Strong { value: JsValue, count: u32 },
    Weak(WeakValue),
    Dead,
}

/// A value held without keeping it alive: an object or a symbol, what V8's `CanBeHeldWeakly`
/// allows.
pub(crate) enum WeakValue {
    Object(WeakJsObject),
    Symbol(WeakJsSymbol),
}

impl WeakValue {
    /// A weak hold on `value`, or `None` for a value that cannot be held weakly.
    pub(crate) fn of(value: &JsValue) -> Option<Self> {
        if let Some(obj) = value.as_object() {
            Some(Self::Object(obj.downgrade()))
        } else {
            value.as_symbol().map(|sym| Self::Symbol(sym.downgrade()))
        }
    }

    /// The value, while something else still holds it.
    pub(crate) fn upgrade(&self) -> Option<JsValue> {
        match self {
            Self::Object(weak) => weak.upgrade().map(JsValue::from),
            Self::Symbol(weak) => weak.upgrade().map(JsValue::from),
        }
    }
}

impl RefSlot {
    /// The slot a reference whose count has dropped to 0 keeps for `value`.
    pub(crate) fn weak(value: &JsValue) -> Self {
        WeakValue::of(value).map_or(Self::Dead, Self::Weak)
    }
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

/// Finalizer of an object, run once the collector has taken the object.
pub(crate) struct PendingFinalizer {
    pub(crate) id: u64,
    pub(crate) weak: WeakJsObject,
    pub(crate) data: *mut c_void,
    pub(crate) hint: *mut c_void,
    pub(crate) cb: napi_finalize,
    /// Whether the finalizer belongs to the object itself (`napi_wrap`, `napi_add_finalizer`,
    /// `napi_create_external`), which Node runs from the collector for an experimental module,
    /// rather than to memory behind it (external buffers), which Node always frees later.
    pub(crate) from_gc: bool,
}

/// Resource held by a `napi_async_context`: strongly owned when N-API synthesized a default
/// resource (caller passed `NULL`), or weakly held when the caller supplied its own JS object.
pub(crate) enum AsyncResourceRef {
    Owned(JsObject),
    Weak(WeakJsObject),
}

impl AsyncResourceRef {
    /// Resolves to the live resource object, synthesizing a fresh plain object if a caller-supplied
    /// weak resource has already been garbage-collected (matching Node's recovery path).
    pub(crate) fn resolve_or_fresh(&self, cx: &mut Context) -> JsObject {
        match self {
            Self::Owned(obj) => obj.clone(),
            Self::Weak(weak) => weak.upgrade().unwrap_or_else(|| {
                let proto = cx.intrinsics().constructors().object().prototype();
                JsObject::with_object_proto_in(proto, cx.heap_mut())
            }),
        }
    }
}

/// State associated with one `napi_async_context`.
pub(crate) struct AsyncContextRecord {
    pub(crate) async_id: u64,
    pub(crate) resource: AsyncResourceRef,
}

/// Active `napi_callback_scope` entry on `NapiEnv::callback_scopes`.
pub(crate) struct CallbackScopeEntry {
    pub(crate) id: usize,
    pub(crate) async_id: u64,
}

/// Deferred cleanup hook registered by `napi_add_env_cleanup_hook`.
pub(crate) struct CleanupHook {
    pub(crate) fun: napi_cleanup_hook,
    pub(crate) arg: *mut c_void,
}

/// Deferred external-string finalizer tracked until either GC drop or env shutdown.
pub(crate) type ExternalStringFinalizer =
    (Arc<AtomicBool>, *mut c_void, *mut c_void, napi_finalize);

/// Asynchronous cleanup hook registered by `napi_add_async_cleanup_hook`.
pub(crate) struct AsyncCleanupHook {
    pub(crate) handle_id: usize,
    pub(crate) fun: napi_async_cleanup_hook,
    pub(crate) arg: *mut c_void,
    pub(crate) state: Arc<AsyncCleanupState>,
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
    pub(crate) external_finalizers: Mutex<Vec<(usize, usize, napi_finalize)>>,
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
    pub(crate) runtime_hooks: Cell<Option<RuntimeHooks>>,
    /// The Node-API version the module was built for, at least 8, or
    /// `NAPI_VERSION_EXPERIMENTAL`: it decides which of Node's rules for older modules apply.
    pub(crate) api_version: i32,
    /// Set while finalizers run as if from the collector (an experimental module's object
    /// finalizers): a call that may affect GC state is then a fatal error, as in Node.
    pub(crate) in_gc_finalizer: Cell<bool>,
    pub(crate) active_ref_count: Arc<AtomicUsize>,
    pub(crate) async_bridge: Arc<EnvAsyncBridge>,
    pub(crate) uv_loop: Arc<UvLoop>,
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
    pub(crate) wraps: RefCell<HashMap<usize, Vec<WrapEntry>>>,
    pub(crate) type_tags: RefCell<HashMap<usize, Vec<TypeTagEntry>>>,
    pub(crate) deferreds: RefCell<HashMap<usize, ResolvingFunctions>>,
    pub(crate) next_deferred_id: Cell<usize>,
    pub(crate) async_works: RefCell<HashMap<usize, Arc<AsyncWorkInner>>>,
    pub(crate) async_work_resources: RefCell<HashMap<usize, (u64, JsObject)>>,
    pub(crate) next_async_work_id: Cell<usize>,
    pub(crate) async_contexts: RefCell<HashMap<usize, AsyncContextRecord>>,
    pub(crate) next_async_context_id: Cell<usize>,
    pub(crate) pending_async_destroys: RefCell<Vec<u64>>,
    pub(crate) callback_scopes: RefCell<Vec<CallbackScopeEntry>>,
    pub(crate) next_callback_scope_id: Cell<usize>,
    pub(crate) tsfn_js: RefCell<HashMap<usize, Option<JsValue>>>,
    pub(crate) tsfn_resources: RefCell<HashMap<usize, (u64, JsObject)>>,
    pub(crate) finalizers: RefCell<Vec<PendingFinalizer>>,
    /// The collector's count of collections when the weak tables were last swept: an object can
    /// only have died in a collection since, so a turn with none skips the sweep.
    pub(crate) swept_at: Cell<usize>,
    pub(crate) next_finalizer_id: Cell<u64>,
    pub(crate) posted_finalizers: RefCell<Vec<(*mut c_void, *mut c_void, napi_finalize)>>,
    pub(crate) external_string_finalizers: RefCell<Vec<ExternalStringFinalizer>>,
    pub(crate) pending_exception: RefCell<Option<JsValue>>,
    pub(crate) last_error: RefCell<napi_extended_error_info>,
    pub(crate) last_error_dirty: Cell<bool>,
    pub(crate) instance_data: Cell<(*mut c_void, *mut c_void, napi_finalize)>,
    pub(crate) cleanup_hooks: RefCell<Vec<CleanupHook>>,
    pub(crate) async_cleanup_hooks: RefCell<Vec<AsyncCleanupHook>>,
    pub(crate) external_memory: Cell<i64>,
    external_memory_reported: Cell<usize>,
    pub(crate) shutting_down: Cell<bool>,
}

impl NapiEnv {
    pub(crate) fn new(
        module_filename: String,
        api_version: i32,
        host: Arc<HostCallbacks>,
        runtime_hooks: Option<RuntimeHooks>,
        active_ref_count: Arc<AtomicUsize>,
    ) -> Self {
        let async_bridge = Arc::new(EnvAsyncBridge {
            wake: Arc::clone(&host.wake),
            alive: AtomicBool::new(true),
            completed_work: Mutex::new(VecDeque::new()),
            tsfn_ready: Mutex::new(VecDeque::new()),
            external_finalizers: Mutex::new(Vec::new()),
        });
        let uv_loop = UvLoop::create(Arc::clone(&async_bridge), Arc::clone(&active_ref_count));
        let module_filename = CString::new(module_filename.replace('\0', "")).unwrap_or_default();
        Self {
            thread_id: std::thread::current().id(),
            module_filename,
            host,
            runtime_hooks: Cell::new(runtime_hooks),
            api_version,
            in_gc_finalizer: Cell::new(false),
            active_ref_count,
            async_bridge,
            uv_loop,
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
            async_work_resources: RefCell::new(HashMap::new()),
            next_async_work_id: Cell::new(1),
            async_contexts: RefCell::new(HashMap::new()),
            next_async_context_id: Cell::new(1),
            pending_async_destroys: RefCell::new(Vec::new()),
            callback_scopes: RefCell::new(Vec::new()),
            next_callback_scope_id: Cell::new(1),
            tsfn_js: RefCell::new(HashMap::new()),
            tsfn_resources: RefCell::new(HashMap::new()),
            finalizers: RefCell::new(Vec::new()),
            swept_at: Cell::new(boa_engine::heap::collection_epoch() as usize),
            next_finalizer_id: Cell::new(1),
            posted_finalizers: RefCell::new(Vec::new()),
            external_string_finalizers: RefCell::new(Vec::new()),
            pending_exception: RefCell::new(None),
            last_error: RefCell::new(napi_extended_error_info {
                error_message: null(),
                engine_reserved: null_mut(),
                engine_error_code: 0,
                error_code: napi_ok,
            }),
            last_error_dirty: Cell::new(false),
            instance_data: Cell::new((null_mut(), null_mut(), None)),
            cleanup_hooks: RefCell::new(Vec::new()),
            async_cleanup_hooks: RefCell::new(Vec::new()),
            external_memory: Cell::new(0),
            external_memory_reported: Cell::new(0),
            shutting_down: Cell::new(false),
        }
    }

    /// Adjusts the env's tracked external memory and forwards the non-negative delta to
    /// `boa_heap`'s thread-local external-memory pressure accounting so native allocations
    /// trigger GC timely.
    pub(crate) fn adjust_external_memory(&self, change_in_bytes: i64) -> i64 {
        let next = self.external_memory.get().saturating_add(change_in_bytes);
        self.external_memory.set(next);
        let prev_reported = self.external_memory_reported.get();
        let next_reported = usize::try_from(next.max(0)).unwrap_or(usize::MAX);
        if next_reported > prev_reported {
            boa_heap::record_external_alloc(next_reported - prev_reported);
        } else if prev_reported > next_reported {
            boa_heap::record_external_free(prev_reported - next_reported);
        }
        self.external_memory_reported.set(next_reported);
        next
    }

    fn release_reported_external_memory(&self) {
        let reported = self.external_memory_reported.replace(0);
        if reported > 0 {
            boa_heap::record_external_free(reported);
        }
    }

    pub(crate) fn add_active_ref(&self) {
        self.active_ref_count.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn sub_active_ref(&self) {
        self.active_ref_count.fetch_sub(1, Ordering::SeqCst);
    }

    /// Returns a move-stable identity hash key for `obj` (stored in per-hash buckets and always
    /// paired with `WeakJsObject::upgrade` + `JsObject::equals` to handle 32-bit hash collisions
    /// and prevent ABA reuse after collection).
    pub(crate) fn object_id(obj: &JsObject) -> usize {
        obj.identity_hash() as usize
    }

    /// Registers a finalizer to run once the collector has taken `obj`; `from_gc` as in
    /// [`PendingFinalizer::from_gc`].
    pub(crate) fn register_finalizer(
        &self,
        obj: &JsObject,
        data: *mut c_void,
        hint: *mut c_void,
        cb: napi_finalize,
        from_gc: bool,
    ) -> u64 {
        let id = self.next_finalizer_id.get();
        self.next_finalizer_id.set(id.wrapping_add(1));
        self.finalizers.borrow_mut().push(PendingFinalizer {
            id,
            weak: obj.downgrade(),
            data,
            hint,
            cb,
            from_gc,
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
        } else {
            RefSlot::weak(&value)
        };
        self.refs.borrow_mut().insert(id, slot);
        id as napi_ref
    }

    pub(crate) fn is_owner_thread(&self) -> bool {
        thread_local! {
            static CURRENT_THREAD_ID: ThreadId = std::thread::current().id();
        }
        CURRENT_THREAD_ID.with(|&id| id == self.thread_id)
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

    /// Looks up a 1-based `napi_value` slot, returning `Err(napi_invalid_arg)` if null/invalid.
    #[inline]
    pub(crate) fn require_value(&self, handle: napi_value) -> NapiResult<JsValue> {
        self.read_value(handle).ok_or(napi_invalid_arg)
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

    pub(crate) fn close_scope(&self, token: usize) -> NapiResult {
        let mut scopes = self.scopes.borrow_mut();
        if scopes.len() != token {
            return Err(napi_handle_scope_mismatch);
        }
        if let Some(frame) = scopes.pop() {
            self.top.set(frame.base);
        }
        Ok(())
    }

    pub(crate) fn escape_handle(&self, token: usize, value: JsValue) -> NapiResult<napi_value> {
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
        self.last_error_dirty.set(code != napi_ok);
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
        if !self.last_error_dirty.replace(false) {
            return;
        }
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

    /// Converts a Boa [`JsResult`] into a [`NapiResult`], recording any thrown JS error as the
    /// env's pending exception.
    #[inline]
    pub(crate) fn check_js<T>(&self, res: JsResult<T>, context: &mut Context) -> NapiResult<T> {
        res.map_err(|err| self.catch_js_error(err, context))
    }

    /// Whether the module was built with `NAPI_EXPERIMENTAL`.
    pub(crate) fn is_experimental(&self) -> bool {
        self.api_version == NAPI_VERSION_EXPERIMENTAL
    }

    /// Node's `CheckGCAccess`: a call that may affect GC state, made by a finalizer that runs
    /// as if from the collector, ends the process.
    pub(crate) fn check_gc_access(&self) {
        if self.is_experimental() && self.in_gc_finalizer.get() {
            crate::errors::fatal(
                None,
                "Finalizer is calling a function that may affect GC state.\n\
                 The finalizers are run directly from GC and must not affect GC state.\n\
                 Use `node_api_post_finalizer` from inside of the finalizer to work around this \
                 issue.\nIt schedules the call as a new task in the event loop.",
            );
        }
    }

    /// Hands an exception module code left uncaught to the host, under Node's policy
    /// (`CallbackIntoModule`): for a module built for an API version below 10, an exception from
    /// a callback that does not `enforce` the policy (a thread-safe function's call or finalizer)
    /// only emits the DEP0168 warning, unless `--force-node-api-uncaught-exceptions-policy` is
    /// on. Runs inside [`NapiEnv::enter_context`].
    pub(crate) fn report_uncaught(&self, exception: JsValue, enforce: bool) {
        // SAFETY: inside `enter_context` on the isolate owner thread.
        let Some(cx) = (unsafe { self.context() }) else {
            return;
        };
        if !enforce && self.api_version < 10 && !crate::force_uncaught_exceptions_policy() {
            emit_uncaught_warning(cx);
        } else {
            (self.host.report_exception)(cx, exception);
        }
    }

    /// Calls a finalizer as Node's `CallFinalizer` does: as module code, with an exception it
    /// leaves reported by [`NapiEnv::report_uncaught`]. Runs inside [`NapiEnv::enter_context`].
    pub(crate) fn call_finalizer(
        &self,
        cb: napi_finalize,
        data: *mut c_void,
        hint: *mut c_void,
        enforce: bool,
    ) {
        let Some(fun) = cb else {
            return;
        };
        let env_ptr = std::ptr::from_ref(self).cast_mut();
        // SAFETY: finalizer callback registered by the addon for this env.
        let (_, exc) = self.call_into_module(|| unsafe { fun(env_ptr, data, hint) });
        if let Some(exc) = exc {
            self.report_uncaught(exc, enforce);
        }
    }

    /// Calls the finalizer of an object the collector has taken: for an experimental module, one
    /// of [`PendingFinalizer::from_gc`] runs as if from the collector, as Node's
    /// `InvokeFinalizerFromGC` runs it.
    fn call_dead_finalizer(&self, item: &PendingFinalizer) {
        let in_gc = item.from_gc && self.is_experimental();
        let saved = self
            .in_gc_finalizer
            .replace(self.in_gc_finalizer.get() || in_gc);
        self.call_finalizer(item.cb, item.data, item.hint, true);
        self.in_gc_finalizer.set(saved);
    }

    /// Takes out the finalizers of objects the collector has taken, once per collection; the
    /// wrap and type-tag tables lose their dead entries at the same time.
    fn sweep_dead(&self) -> Vec<PendingFinalizer> {
        let collections = boa_engine::heap::collection_epoch() as usize;
        if collections == self.swept_at.replace(collections) {
            return Vec::new();
        }
        // The wrap and type-tag tables are keyed by identity hash: prune dead weak entries so
        // short-lived wrapped objects do not accumulate until the isolate ends.
        self.wraps.borrow_mut().retain(|_, bucket| {
            bucket.retain(|entry| entry.weak.upgrade().is_some());
            !bucket.is_empty()
        });
        self.type_tags.borrow_mut().retain(|_, bucket| {
            bucket.retain(|entry| entry.weak.upgrade().is_some());
            !bucket.is_empty()
        });
        let mut list = self.finalizers.borrow_mut();
        let (dead, alive) = std::mem::take(&mut *list)
            .into_iter()
            .partition(|item| item.weak.upgrade().is_none());
        *list = alive;
        dead
    }

    /// Runs, right after a collection the script asked for (`gc()`), the finalizers an
    /// experimental module's objects had: Node calls them from the collector. Memory finalizers
    /// still wait for the next turn of the event loop.
    pub(crate) fn collected(&self, context: &mut Context) {
        if !self.is_experimental() || self.shutting_down.get() {
            return;
        }
        let dead = self.sweep_dead();
        if dead.is_empty() {
            return;
        }
        let (now, later): (Vec<_>, Vec<_>) = dead.into_iter().partition(|item| item.from_gc);
        if !later.is_empty() {
            self.posted_finalizers.borrow_mut().extend(
                later
                    .into_iter()
                    .map(|item| (item.data, item.hint, item.cb)),
            );
            (self.host.wake)();
        }
        self.enter_context(context, |e| {
            for item in &now {
                e.call_dead_finalizer(item);
            }
        });
    }

    /// Registers a drop-hook finalizer for an externally owned `JsString`.
    ///
    /// When the string's last reference drops while the env is alive, the finalizer is queued
    /// through `EnvAsyncBridge::external_finalizers` so it runs on the isolate thread rather than
    /// synchronously inside a GC sweep. If the env shuts down while the string is still alive,
    /// `drain_remaining_finalizers` runs the finalizer once and marks it fired so the later drop
    /// becomes a no-op.
    pub(crate) fn register_external_string_finalizer(
        &self,
        data: *mut c_void,
        hint: *mut c_void,
        cb: napi_finalize,
    ) -> Option<Box<dyn FnOnce()>> {
        cb?;
        let fired = Arc::new(AtomicBool::new(false));
        self.external_string_finalizers
            .borrow_mut()
            .push((Arc::clone(&fired), data, hint, cb));
        let bridge = Arc::clone(&self.async_bridge);
        let data_addr = data as usize;
        let hint_addr = hint as usize;
        Some(Box::new(move || {
            if !bridge.alive.load(Ordering::Acquire) {
                return;
            }
            if fired.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Ok(mut queue) = bridge.external_finalizers.lock() {
                queue.push((data_addr, hint_addr, cb));
            }
            bridge.wake();
        }))
    }

    /// Drains dead weak finalizers and explicitly posted finalizers on the isolate thread.
    pub(crate) fn run_finalizers(&self, context: &mut Context) -> bool {
        let dead = self.sweep_dead();
        let posted = std::mem::take(&mut *self.posted_finalizers.borrow_mut());
        let external: Vec<_> = self
            .async_bridge
            .external_finalizers
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        if !external.is_empty() {
            self.external_string_finalizers
                .borrow_mut()
                .retain(|(fired, ..)| !fired.load(Ordering::Acquire));
        }
        if dead.is_empty() && posted.is_empty() && external.is_empty() {
            return false;
        }
        self.enter_context(context, |e| {
            for item in &dead {
                e.call_dead_finalizer(item);
            }
            for (data, hint, cb) in posted {
                e.call_finalizer(cb, data, hint, true);
            }
            for (data, hint, cb) in external {
                e.call_finalizer(cb, data as *mut c_void, hint as *mut c_void, true);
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
        if self.uv_loop.poll(self, context) {
            did_work = true;
        }
        if self.run_finalizers(context) {
            did_work = true;
        }
        if self.flush_pending_async_destroys(context) {
            did_work = true;
        }
        did_work
    }

    /// Flushes any `napi_async_destroy` IDs recorded while no JS `Context` was entered.
    pub(crate) fn flush_pending_async_destroys(&self, context: &mut Context) -> bool {
        let pending = std::mem::take(&mut *self.pending_async_destroys.borrow_mut());
        if pending.is_empty() {
            return false;
        }
        if let Some(hooks) = self.runtime_hooks.get() {
            for id in pending {
                (hooks.async_destroy)(context, id);
            }
            true
        } else {
            false
        }
    }

    /// Runs async cleanup hooks (driving the uv shim until they finish), aborts remaining TSFNs,
    /// runs sync cleanup hooks (LIFO), and runs finalizers on shutdown.
    pub(crate) fn shutdown(&self, context: &mut Context) {
        if self.shutting_down.replace(true) {
            return;
        }
        crate::async_work::run_async_cleanup_hooks(self, context);
        self.async_bridge.alive.store(false, Ordering::Release);
        self.uv_loop.shutdown();
        crate::tsfn::shutdown_env(self, context);
        crate::async_work::shutdown_env(self);
        self.run_sync_cleanup_hooks();
        self.drain_remaining_finalizers(context);
        self.refs.borrow_mut().clear();
        self.wraps.borrow_mut().clear();
        self.type_tags.borrow_mut().clear();
        self.deferreds.borrow_mut().clear();
        self.async_works.borrow_mut().clear();
        self.async_work_resources.borrow_mut().clear();
        self.async_contexts.borrow_mut().clear();
        self.pending_async_destroys.borrow_mut().clear();
        self.callback_scopes.borrow_mut().clear();
        self.tsfn_js.borrow_mut().clear();
        self.tsfn_resources.borrow_mut().clear();
        self.handles.borrow_mut().clear();
        self.top.set(0);
        self.release_reported_external_memory();
    }

    fn run_sync_cleanup_hooks(&self) {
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

    /// Runs every finalizer left when the env ends, and the ones those queue in turn (a posted
    /// finalizer, a wrap made in a finalizer), as Node's `FinalizeAll` runs its list until it is
    /// empty. What they throw is dropped, as Node drops it while the environment is terminating.
    /// The instance data goes after the rest, which may still read it (Node runs its list
    /// newest first, so there it is last only when it was set first).
    fn drain_remaining_finalizers(&self, context: &mut Context) {
        let env_ptr = std::ptr::from_ref(self).cast_mut();
        let call = |e: &NapiEnv, (data, hint, cb): (*mut c_void, *mut c_void, napi_finalize)| {
            if let Some(fun) = cb {
                // SAFETY: finalizer callback registered by the addon for this env.
                let _ = e.call_into_module(|| unsafe { fun(env_ptr, data, hint) });
            }
        };
        self.enter_context(context, |e| {
            loop {
                let remaining: Vec<PendingFinalizer> =
                    std::mem::take(&mut *e.finalizers.borrow_mut());
                let posted: Vec<_> = std::mem::take(&mut *e.posted_finalizers.borrow_mut());
                let queued_ext: Vec<_> = e
                    .async_bridge
                    .external_finalizers
                    .lock()
                    .map(|mut q| std::mem::take(&mut *q))
                    .unwrap_or_default();
                if remaining.is_empty() && posted.is_empty() && queued_ext.is_empty() {
                    let ext_strings =
                        std::mem::take(&mut *e.external_string_finalizers.borrow_mut());
                    let mut ran_ext = false;
                    for (fired, data, hint, cb) in ext_strings {
                        if !fired.swap(true, Ordering::AcqRel) {
                            ran_ext = true;
                            call(e, (data, hint, cb));
                        }
                    }
                    if ran_ext {
                        continue;
                    }
                    let data = e.instance_data.replace((null_mut(), null_mut(), None));
                    if data.2.is_none() {
                        break;
                    }
                    // What its finalizer queues runs in the next round.
                    call(e, data);
                    continue;
                }
                for item in remaining {
                    call(e, (item.data, item.hint, item.cb));
                }
                for item in posted {
                    call(e, item);
                }
                for (data, hint, cb) in queued_ext {
                    call(e, (data as *mut c_void, hint as *mut c_void, cb));
                }
            }
        });
    }
}

impl Drop for NapiEnv {
    fn drop(&mut self) {
        self.release_reported_external_memory();
    }
}

#[cfg(test)]
mod external_memory_tests {
    use super::*;

    #[test]
    fn adjust_external_memory_tracks_and_releases_heap_pressure() {
        let baseline = boa_heap::thread_external_bytes();
        {
            let env = NapiEnv::new(
                "test.node".into(),
                10,
                Arc::new(HostCallbacks {
                    wake: Arc::new(|| {}),
                    report_exception: |_, _| {},
                    make_buffer: |_, _| Ok(JsValue::undefined()),
                    make_buffer_from_ab: |_, _| Ok(JsValue::undefined()),
                    is_buffer: |_, _| false,
                }),
                None,
                Arc::new(AtomicUsize::new(0)),
            );
            assert_eq!(env.adjust_external_memory(8192), 8192);
            assert!(boa_heap::thread_external_bytes() >= baseline + 8192);
            assert_eq!(env.adjust_external_memory(-2048), 6144);
            assert!(boa_heap::thread_external_bytes() >= baseline + 6144);
            // Going negative clamps heap accounting to 0 without underflow.
            assert_eq!(env.adjust_external_memory(-10_000), -3856);
            assert_eq!(boa_heap::thread_external_bytes(), baseline);
            // Re-adding positive bytes reports only the positive portion above 0.
            assert_eq!(env.adjust_external_memory(5000), 1144);
            assert!(boa_heap::thread_external_bytes() >= baseline + 1144);
        }
        // Drop releases remaining reported external memory cleanly.
        assert_eq!(boa_heap::thread_external_bytes(), baseline);
    }
}

/// Node's process-level warning for an exception a module left uncaught where the old policy
/// applies: `process.emitWarning(message, "DeprecationWarning", "DEP0168")`.
fn emit_uncaught_warning(context: &mut Context) {
    let global = context.global_object();
    let Ok(process) = global.get(js_string!("process"), context) else {
        return;
    };
    let Some(process) = process.as_object() else {
        return;
    };
    let Ok(emit) = process.get(js_string!("emitWarning"), context) else {
        return;
    };
    let Some(emit) = emit.as_callable() else {
        return;
    };
    let args = [
        js_string!(
            "Uncaught N-API callback exception detected, please run node with option \
             --force-node-api-uncaught-exceptions-policy=true to handle those exceptions properly."
        )
        .into(),
        js_string!("DeprecationWarning").into(),
        js_string!("DEP0168").into(),
    ];
    let _ = emit.call(&process.into(), &args, context);
}

/// How an entry point treats the env before running its body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// Any call: a finalizer running as if from the collector may not make it, and the status
    /// it returns becomes the last error.
    Checked,
    /// A call Node allows from such a finalizer (`CHECK_ENV` alone); its status is recorded.
    Basic,
    /// `napi_get_last_error_info`: allowed from such a finalizer, and leaves the last error.
    KeepError,
}

/// Validates `env` (non-null, owner thread), catches panics across FFI, invokes `body`, and
/// records the status it returns as the env's last error unless `kind` says otherwise.
fn enter(env: napi_env, kind: Entry, body: impl FnOnce(&NapiEnv) -> napi_status) -> napi_status {
    if env.is_null() {
        return napi_invalid_arg;
    }
    // SAFETY: caller passed a live `napi_env` created by `NapiEnv::new`.
    let env_ref = unsafe { &*env };
    if !env_ref.is_owner_thread() {
        return napi_generic_failure;
    }
    if kind == Entry::Checked {
        env_ref.check_gc_access();
    }
    let record = kind != Entry::KeepError;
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
    enter(env, Entry::Checked, |env_ref| {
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
/// `napi_is_exception_pending`, `napi_get_value_int32`).
pub(crate) fn napi_entry_no_cx(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> napi_status,
) -> napi_status {
    enter(env, Entry::Checked, body)
}

/// Variant of [`napi_entry_no_cx`] for the calls Node allows from a finalizer that runs as if
/// from the collector (`napi_get_instance_data`, `napi_delete_reference`,
/// `node_api_post_finalizer`, …): they take a `node_api_basic_env`.
pub(crate) fn napi_entry_basic(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> napi_status,
) -> napi_status {
    enter(env, Entry::Basic, body)
}

/// Variant of [`napi_entry_basic`] that leaves the last error as `body` set it: only
/// `napi_get_last_error_info`, which reports the last error rather than replacing it.
pub(crate) fn napi_entry_keep_error(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> napi_status,
) -> napi_status {
    enter(env, Entry::KeepError, body)
}

/// Result type for fallible Node-API entry-point bodies.
pub(crate) type NapiResult<T = ()> = Result<T, napi_status>;

/// Validated nullable N-API out-pointer (`NULL` or valid for aligned writes).
///
/// Wrapping the raw pointer at the FFI boundary keeps the entry-point closure in a safe Rust
/// context so inner `unsafe` blocks remain minimal and individually documented.
#[repr(transparent)]
pub(crate) struct OutPtr<T>(*mut T);

impl<T> OutPtr<T> {
    /// Wraps a raw C out-pointer.
    ///
    /// # Safety
    /// `ptr` must be null or valid for aligned writes for the duration of the FFI call.
    #[inline]
    pub(crate) unsafe fn new(ptr: *mut T) -> Self {
        Self(ptr)
    }

    #[inline]
    fn write(self, value: T) -> NapiResult {
        // SAFETY: `OutPtr::new` guarantees `self.0` is null or valid for writes.
        unsafe { write_out(self.0, value) }
    }
}

/// Raw pointer types accepted by [`require_non_null`].
pub(crate) trait NullablePtr: Copy {
    fn is_null_ptr(self) -> bool;
}

impl<T> NullablePtr for *const T {
    #[inline]
    fn is_null_ptr(self) -> bool {
        self.is_null()
    }
}

impl<T> NullablePtr for *mut T {
    #[inline]
    fn is_null_ptr(self) -> bool {
        self.is_null()
    }
}

/// Returns `Err(napi_invalid_arg)` when `ptr` is null.
#[inline]
pub(crate) fn require_non_null<P: NullablePtr>(ptr: P) -> NapiResult {
    if ptr.is_null_ptr() {
        Err(napi_invalid_arg)
    } else {
        Ok(())
    }
}

#[inline]
fn status_from_result(res: NapiResult) -> napi_status {
    match res {
        Ok(()) => napi_ok,
        Err(status) => status,
    }
}

/// `Result`-returning variant of [`napi_entry`].
pub(crate) fn napi_entry_res(
    env: napi_env,
    allow_pending_exception: bool,
    body: impl FnOnce(&NapiEnv, &mut Context) -> NapiResult,
) -> napi_status {
    napi_entry(env, allow_pending_exception, |e, cx| {
        status_from_result(body(e, cx))
    })
}

/// `Result`-returning variant of [`napi_entry`] that writes the produced value to `out` on
/// success (returning `napi_invalid_arg` if `out` is null).
pub(crate) fn napi_entry_out<T>(
    env: napi_env,
    allow_pending_exception: bool,
    out: OutPtr<T>,
    body: impl FnOnce(&NapiEnv, &mut Context) -> NapiResult<T>,
) -> napi_status {
    napi_entry_res(env, allow_pending_exception, |e, cx| {
        let val = body(e, cx)?;
        out.write(val)
    })
}

/// `Result`-returning variant of [`napi_entry_no_cx`].
pub(crate) fn napi_entry_no_cx_res(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> NapiResult,
) -> napi_status {
    napi_entry_no_cx(env, |e| status_from_result(body(e)))
}

/// `Result`-returning variant of [`napi_entry_no_cx`] that writes the produced value to `out` on
/// success.
pub(crate) fn napi_entry_no_cx_out<T>(
    env: napi_env,
    out: OutPtr<T>,
    body: impl FnOnce(&NapiEnv) -> NapiResult<T>,
) -> napi_status {
    napi_entry_no_cx_res(env, |e| {
        let val = body(e)?;
        out.write(val)
    })
}

/// `Result`-returning variant of [`napi_entry_basic`].
pub(crate) fn napi_entry_basic_res(
    env: napi_env,
    body: impl FnOnce(&NapiEnv) -> NapiResult,
) -> napi_status {
    napi_entry_basic(env, |e| status_from_result(body(e)))
}

/// `Result`-returning variant of [`napi_entry_basic`] that writes the produced value to `out` on
/// success.
pub(crate) fn napi_entry_basic_out<T>(
    env: napi_env,
    out: OutPtr<T>,
    body: impl FnOnce(&NapiEnv) -> NapiResult<T>,
) -> napi_status {
    napi_entry_basic_res(env, |e| {
        let val = body(e)?;
        out.write(val)
    })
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
    } else if len > i32::MAX as usize {
        None
    } else {
        // SAFETY: caller guaranteed `len` readable bytes.
        Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
    }
}

/// Writes `value` to `*out` if `out` is non-null, returning `Err(napi_invalid_arg)` if null.
///
/// # Safety
/// `out` must be null or valid for writes.
pub(crate) unsafe fn write_out<T>(out: *mut T, value: T) -> NapiResult {
    if out.is_null() {
        return Err(napi_invalid_arg);
    }
    // SAFETY: checked non-null and aligned per C ABI contract.
    unsafe {
        *out = value;
    }
    Ok(())
}

/// Writes `value` to `*out` when `out` is non-null (a no-op when null).
///
/// # Safety
/// `out` must be null or valid for writes.
pub(crate) unsafe fn write_opt<T>(out: *mut T, value: T) {
    if !out.is_null() {
        // SAFETY: checked non-null and aligned per C ABI contract.
        unsafe {
            *out = value;
        }
    }
}
