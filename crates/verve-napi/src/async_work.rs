//! Node-API Stage C async work pool, async contexts, callback scopes, env cleanup hooks,
//! external memory accounting, and libuv event-loop stub.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use boa_engine::{Context, JsObject, JsValue};

use crate::env::{
    AsyncCleanupHook, AsyncContextRecord, AsyncResourceRef, CallbackScopeEntry, CleanupHook,
    EnvAsyncBridge, NapiEnv, napi_entry, napi_entry_basic, write_out,
};
use crate::sys::{
    napi_async_cleanup_hook, napi_async_cleanup_hook_handle, napi_async_complete_callback,
    napi_async_context, napi_async_execute_callback, napi_async_work, napi_callback_scope,
    napi_callback_scope_mismatch, napi_cancelled, napi_cleanup_hook, napi_env,
    napi_function_expected, napi_generic_failure, napi_invalid_arg, napi_ok,
    napi_pending_exception, napi_status, napi_value,
};
use crate::uv_shim::{UvLoop, UvWorkTask};

fn configured_threadpool_size() -> usize {
    std::env::var("UV_THREADPOOL_SIZE")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map_or(4, |n| n.clamp(1, 1024))
}

const STATE_PENDING: u8 = 0;
const STATE_QUEUED: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_DONE: u8 = 3;
const STATE_CANCELLED: u8 = 4;

/// Shared state for a single `napi_async_work` job.
pub(crate) struct AsyncWorkInner {
    id: usize,
    env_ptr: usize,
    execute: napi_async_execute_callback,
    complete: napi_async_complete_callback,
    data: usize,
    state: AtomicU8,
    has_ref: AtomicBool,
    bridge: Arc<EnvAsyncBridge>,
}

// SAFETY: `AsyncWorkInner` only sends opaque C pointers across threads per the Node-API
// `napi_async_work` contract; JS objects are never accessed off the isolate thread.
unsafe impl Send for AsyncWorkInner {}
// SAFETY: same as `Send`; all mutable state uses atomics or mutexes.
unsafe impl Sync for AsyncWorkInner {}

/// Completion notice delivered from the worker pool (or cancellation) back to the isolate thread.
pub(crate) struct CompletedWork {
    pub(crate) work: Arc<AsyncWorkInner>,
    pub(crate) status: napi_status,
}

enum PoolTask {
    Napi(Arc<AsyncWorkInner>),
    Uv(UvWorkTask),
}

struct WorkPool {
    queue: Mutex<VecDeque<PoolTask>>,
    cv: Condvar,
}

fn work_pool() -> &'static WorkPool {
    static POOL: OnceLock<WorkPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let pool = WorkPool {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        };
        let count = configured_threadpool_size();
        for i in 0..count {
            let _ = std::thread::Builder::new()
                .name(format!("verve-napi-worker-{i}"))
                .spawn(worker_loop);
        }
        pool
    })
}

/// Submits a `uv_queue_work` task onto the shared N-API/libuv thread pool.
pub(crate) fn submit_uv_work(task: UvWorkTask) -> bool {
    let pool = work_pool();
    if let Ok(mut queue) = pool.queue.lock() {
        queue.push_back(PoolTask::Uv(task));
        pool.cv.notify_one();
        true
    } else {
        false
    }
}

fn worker_loop() {
    let pool = work_pool();
    loop {
        let task = {
            let Ok(mut guard) = pool.queue.lock() else {
                return;
            };
            while guard.is_empty() {
                match pool.cv.wait(guard) {
                    Ok(g) => guard = g,
                    Err(_) => return,
                }
            }
            guard.pop_front()
        };
        let Some(task) = task else {
            continue;
        };
        match task {
            PoolTask::Uv(uv_task) => {
                uv_task.run();
            }
            PoolTask::Napi(work) => {
                if work
                    .state
                    .compare_exchange(
                        STATE_QUEUED,
                        STATE_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    // Cancelled before execution started; cancellation already enqueued completion.
                    continue;
                }
                if let Some(exec_fn) = work.execute {
                    let env_ptr = work.env_ptr as napi_env;
                    let data_ptr = work.data as *mut c_void;
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        // SAFETY: `execute` runs on a worker thread per Node-API `napi_async_work` rules.
                        unsafe { exec_fn(env_ptr, data_ptr) }
                    }));
                }
                work.state.store(STATE_DONE, Ordering::Release);
                push_completed(work, napi_ok);
            }
        }
    }
}

fn push_completed(work: Arc<AsyncWorkInner>, status: napi_status) {
    if !work.bridge.alive.load(Ordering::Acquire) {
        return;
    }
    let bridge = Arc::clone(&work.bridge);
    if let Ok(mut queue) = bridge.completed_work.lock() {
        queue.push_back(CompletedWork { work, status });
    }
    bridge.wake();
}

/// Runs all completed `napi_async_work` completion callbacks on the isolate thread.
pub(crate) fn drain_completed(e: &NapiEnv, context: &mut Context) -> bool {
    let items: Vec<CompletedWork> = {
        let Ok(mut queue) = e.async_bridge.completed_work.lock() else {
            return false;
        };
        queue.drain(..).collect()
    };
    if items.is_empty() {
        return false;
    }
    let env_ptr = std::ptr::from_ref(e).cast_mut();
    for item in items {
        let complete = item.work.complete;
        let data_ptr = item.work.data as *mut c_void;
        let status = item.status;
        let async_res = e.async_work_resources.borrow().get(&item.work.id).cloned();
        if let Some(cb) = complete {
            if let (Some((async_id, res_obj)), Some(hooks)) = (&async_res, e.runtime_hooks.get())
                && *async_id > 0
            {
                (hooks.async_before)(context, *async_id, res_obj);
            }
            e.enter_context(context, |env_ref| {
                // SAFETY: `complete` callback registered by the addon on this isolate thread.
                let (_, exc) =
                    env_ref.call_into_module(|| unsafe { cb(env_ptr, status, data_ptr) });
                if let Some(exc) = exc {
                    // SAFETY: inside active `enter_context` on the isolate owner thread.
                    if let Some(cx) = unsafe { env_ref.context() } {
                        (env_ref.host.report_exception)(cx, exc);
                    }
                }
            });
            if let (Some((async_id, _)), Some(hooks)) = (&async_res, e.runtime_hooks.get())
                && *async_id > 0
            {
                (hooks.async_after)(context, *async_id);
            }
            let _ = context.run_jobs();
        }
        if item.work.has_ref.swap(false, Ordering::AcqRel) {
            e.sub_active_ref();
        }
    }
    true
}

fn schedule_async_destroy(e: &NapiEnv, async_id: u64) {
    if async_id == 0 {
        return;
    }
    // SAFETY: called on the isolate owner thread from `napi_entry_basic` / `napi_entry`.
    if let (Some(cx), Some(hooks)) = (unsafe { e.context() }, e.runtime_hooks.get()) {
        (hooks.async_destroy)(cx, async_id);
    } else {
        e.pending_async_destroys.borrow_mut().push(async_id);
        e.async_bridge.wake();
    }
}

/// Releases any active ref counts held by in-flight async work items during env teardown.
pub(crate) fn shutdown_env(e: &NapiEnv) {
    for work in e.async_works.borrow().values() {
        if work.has_ref.swap(false, Ordering::AcqRel) {
            e.sub_active_ref();
        }
    }
    if let Ok(mut queue) = e.async_bridge.completed_work.lock() {
        for item in queue.drain(..) {
            if item.work.has_ref.swap(false, Ordering::AcqRel) {
                e.sub_active_ref();
            }
        }
    }
}

// ─── napi_async_work C ABI ──────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_async_work(
    env: napi_env,
    async_resource: napi_value,
    async_resource_name: napi_value,
    execute: napi_async_execute_callback,
    complete: napi_async_complete_callback,
    data: *mut c_void,
    result: *mut napi_async_work,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if execute.is_none() || result.is_null() || async_resource_name.is_null() {
            return napi_invalid_arg;
        }
        let name = match e.read_value(async_resource_name) {
            Some(v) => match v.to_string(cx) {
                Ok(s) => s.to_std_string_lossy(),
                Err(err) => return e.catch_js_error(err, cx),
            },
            None => return napi_invalid_arg,
        };
        let resource_obj = if async_resource.is_null() {
            let proto = cx.intrinsics().constructors().object().prototype();
            JsObject::with_object_proto_in(proto, cx.heap_mut())
        } else {
            match e.read_value(async_resource).and_then(|v| v.as_object()) {
                Some(obj) => obj,
                None => {
                    let proto = cx.intrinsics().constructors().object().prototype();
                    JsObject::with_object_proto_in(proto, cx.heap_mut())
                }
            }
        };
        let id = e.next_async_work_id.get();
        e.next_async_work_id.set(id.wrapping_add(1).max(1));
        let async_id = e
            .runtime_hooks
            .get()
            .map_or(0, |hooks| (hooks.async_init)(cx, &resource_obj, &name));
        let work = Arc::new(AsyncWorkInner {
            id,
            env_ptr: std::ptr::from_ref(e) as usize,
            execute,
            complete,
            data: data as usize,
            state: AtomicU8::new(STATE_PENDING),
            has_ref: AtomicBool::new(false),
            bridge: Arc::clone(&e.async_bridge),
        });
        e.async_works.borrow_mut().insert(id, work);
        if async_id > 0 {
            e.async_work_resources
                .borrow_mut()
                .insert(id, (async_id, resource_obj));
        }
        // SAFETY: `result` checked non-null.
        unsafe { *result = id as napi_async_work };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_async_work(
    env: napi_env,
    work: napi_async_work,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let id = work as usize;
        if id == 0 {
            return napi_invalid_arg;
        }
        e.async_works.borrow_mut().remove(&id);
        if let Some((async_id, _)) = e.async_work_resources.borrow_mut().remove(&id) {
            schedule_async_destroy(e, async_id);
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_queue_async_work(
    env: napi_env,
    work: napi_async_work,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let id = work as usize;
        let Some(inner) = e.async_works.borrow().get(&id).cloned() else {
            return napi_invalid_arg;
        };
        if inner
            .state
            .compare_exchange(
                STATE_PENDING,
                STATE_QUEUED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return napi_generic_failure;
        }
        inner.has_ref.store(true, Ordering::Release);
        e.add_active_ref();
        let pool = work_pool();
        if let Ok(mut queue) = pool.queue.lock() {
            queue.push_back(PoolTask::Napi(inner));
            pool.cv.notify_one();
            napi_ok
        } else {
            if inner.has_ref.swap(false, Ordering::AcqRel) {
                e.sub_active_ref();
            }
            napi_generic_failure
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_cancel_async_work(
    env: napi_env,
    work: napi_async_work,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let id = work as usize;
        let Some(inner) = e.async_works.borrow().get(&id).cloned() else {
            return napi_invalid_arg;
        };
        if inner
            .state
            .compare_exchange(
                STATE_QUEUED,
                STATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return napi_generic_failure;
        }
        push_completed(inner, napi_cancelled);
        napi_ok
    })
}

// ─── Async Context & Callback Scope ─────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_init(
    env: napi_env,
    async_resource: napi_value,
    async_resource_name: napi_value,
    result: *mut napi_async_context,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if result.is_null() || async_resource_name.is_null() {
            return napi_invalid_arg;
        }
        let name = match e.read_value(async_resource_name) {
            Some(v) => match v.to_string(cx) {
                Ok(s) => s.to_std_string_lossy(),
                Err(err) => return e.catch_js_error(err, cx),
            },
            None => return napi_invalid_arg,
        };
        let (res_obj, res_ref) = if async_resource.is_null() {
            let proto = cx.intrinsics().constructors().object().prototype();
            let owned = JsObject::with_object_proto_in(proto, cx.heap_mut());
            (owned.clone(), AsyncResourceRef::Owned(owned))
        } else if let Some(obj) = e.read_value(async_resource).and_then(|v| v.as_object()) {
            let weak = obj.downgrade();
            (obj, AsyncResourceRef::Weak(weak))
        } else {
            let proto = cx.intrinsics().constructors().object().prototype();
            let owned = JsObject::with_object_proto_in(proto, cx.heap_mut());
            (owned.clone(), AsyncResourceRef::Owned(owned))
        };
        let async_id = e
            .runtime_hooks
            .get()
            .map_or(0, |hooks| (hooks.async_init)(cx, &res_obj, &name));
        let id = e.next_async_context_id.get();
        e.next_async_context_id.set(id.wrapping_add(1).max(1));
        e.async_contexts.borrow_mut().insert(
            id,
            AsyncContextRecord {
                async_id,
                resource: res_ref,
            },
        );
        // SAFETY: checked non-null.
        unsafe { *result = id as napi_async_context };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_destroy(
    env: napi_env,
    async_context: napi_async_context,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let id = async_context as usize;
        if id == 0 {
            return napi_invalid_arg;
        }
        if let Some(record) = e.async_contexts.borrow_mut().remove(&id) {
            schedule_async_destroy(e, record.async_id);
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_make_callback(
    env: napi_env,
    async_context: napi_async_context,
    recv: napi_value,
    func: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(func_val) = e.read_value(func) else {
            return napi_invalid_arg;
        };
        let Some(callable) = func_val.as_callable() else {
            return e.set_last_error(napi_function_expected);
        };
        let receiver = e.read_value(recv).unwrap_or_else(JsValue::undefined);
        let mut js_args = Vec::with_capacity(argc);
        if argc > 0 {
            if argv.is_null() {
                return napi_invalid_arg;
            }
            for i in 0..argc {
                // SAFETY: caller guarantees `argv` points to `argc` valid handles.
                let h = unsafe { *argv.add(i) };
                js_args.push(e.read_value(h).unwrap_or_else(JsValue::undefined));
            }
        }
        let hooks = e.runtime_hooks.get();
        let async_pair = if async_context.is_null() {
            None
        } else {
            e.async_contexts
                .borrow()
                .get(&(async_context as usize))
                .filter(|r| r.async_id > 0)
                .map(|r| (r.async_id, r.resource.resolve_or_fresh(cx)))
        };
        let entered_domain = hooks.and_then(|h| (h.domain_enter)(cx, &receiver));
        if let (Some((async_id, res_obj)), Some(h)) = (&async_pair, hooks) {
            (h.async_before)(cx, *async_id, res_obj);
        }
        let call_res = callable.call(&receiver, &js_args, cx);
        if let (Some((async_id, _)), Some(h)) = (&async_pair, hooks) {
            (h.async_after)(cx, *async_id);
        }
        match call_res {
            Ok(val) => {
                if let (Some(domain), Some(h)) = (&entered_domain, hooks) {
                    (h.domain_exit)(cx, domain);
                }
                if e.callback_scopes.borrow().is_empty() && cx.stack_trace().next().is_none() {
                    let _ = cx.run_jobs();
                }
                if !result.is_null() {
                    let handle = e.alloc_value(val);
                    // SAFETY: checked non-null.
                    unsafe { *result = handle };
                }
                napi_ok
            }
            Err(err) => {
                let err_val = err.into_opaque(cx).unwrap_or_else(|_| JsValue::undefined());
                if let (Some(domain), Some(h)) = (&entered_domain, hooks) {
                    (h.domain_attach_thrown)(cx, &err_val, domain);
                    (h.domain_exit)(cx, domain);
                }
                e.set_pending_exception(err_val);
                e.set_last_error(napi_pending_exception)
            }
        }
    })
}

// Node checks only the env for the two callback-scope calls, so an experimental module's
// collector-time finalizer may make them there; here they take the checked entry and count as
// calls that may affect the collector: closing a scope runs the microtasks, which is JavaScript.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_callback_scope(
    env: napi_env,
    resource_object: napi_value,
    context: napi_async_context,
    result: *mut napi_callback_scope,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let async_pair = if context.is_null() {
            None
        } else {
            e.async_contexts
                .borrow()
                .get(&(context as usize))
                .filter(|r| r.async_id > 0)
                .map(|r| {
                    let res = e
                        .read_value(resource_object)
                        .and_then(|v| v.as_object())
                        .unwrap_or_else(|| r.resource.resolve_or_fresh(cx));
                    (r.async_id, res)
                })
        };
        let async_id = if let (Some((aid, res_obj)), Some(h)) = (&async_pair, e.runtime_hooks.get())
        {
            (h.async_before)(cx, *aid, res_obj);
            *aid
        } else {
            0
        };
        let id = e.next_callback_scope_id.get();
        e.next_callback_scope_id.set(id.wrapping_add(1).max(1));
        e.callback_scopes
            .borrow_mut()
            .push(CallbackScopeEntry { id, async_id });
        // SAFETY: checked non-null.
        unsafe { *result = id as napi_callback_scope };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_callback_scope(
    env: napi_env,
    scope: napi_callback_scope,
) -> napi_status {
    napi_entry(env, true, |e, cx| {
        let top_matches = e
            .callback_scopes
            .borrow()
            .last()
            .is_some_and(|entry| entry.id == scope as usize);
        if !top_matches {
            return napi_callback_scope_mismatch;
        }
        let popped = e.callback_scopes.borrow_mut().pop();
        if let Some(entry) = popped
            && entry.async_id > 0
            && let Some(h) = e.runtime_hooks.get()
        {
            (h.async_after)(cx, entry.async_id);
        }
        if e.callback_scopes.borrow().is_empty() && cx.stack_trace().next().is_none() {
            let _ = cx.run_jobs();
        }
        napi_ok
    })
}

// ─── Cleanup Hooks, External Memory & libuv Stub ────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_env_cleanup_hook(
    env: napi_env,
    fun: napi_cleanup_hook,
    arg: *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        if fun.is_none() {
            return napi_invalid_arg;
        }
        let mut hooks = e.cleanup_hooks.borrow_mut();
        let dup = hooks.iter().any(|h| {
            h.fun.map(|f| f as usize) == fun.map(|f| f as usize) && std::ptr::eq(h.arg, arg)
        });
        if !dup {
            hooks.push(CleanupHook { fun, arg });
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_env_cleanup_hook(
    env: napi_env,
    fun: napi_cleanup_hook,
    arg: *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        if fun.is_none() {
            return napi_invalid_arg;
        }
        let mut hooks = e.cleanup_hooks.borrow_mut();
        if let Some(pos) = hooks.iter().position(|h| {
            h.fun.map(|f| f as usize) == fun.map(|f| f as usize) && std::ptr::eq(h.arg, arg)
        }) {
            hooks.remove(pos);
        }
        napi_ok
    })
}

/// Shared completion state backing one `napi_async_cleanup_hook_handle`.
pub(crate) struct AsyncCleanupState {
    pub(crate) removed: AtomicBool,
    uv_loop: Weak<UvLoop>,
}

fn async_cleanup_registry() -> &'static Mutex<HashMap<usize, Arc<AsyncCleanupState>>> {
    static REG: OnceLock<Mutex<HashMap<usize, Arc<AsyncCleanupState>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_async_cleanup_handle_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Runs all registered (and not yet removed) async cleanup hooks in LIFO order and drives the
/// env's libuv shim loop until every hook has called `napi_remove_async_cleanup_hook`.
pub(crate) fn run_async_cleanup_hooks(e: &NapiEnv, context: &mut Context) {
    let hooks: Vec<AsyncCleanupHook> = std::mem::take(&mut *e.async_cleanup_hooks.borrow_mut());
    if hooks.is_empty() {
        return;
    }
    let mut active = Vec::new();
    for hook in hooks.into_iter().rev() {
        if hook.state.removed.load(Ordering::Acquire) {
            if let Ok(mut reg) = async_cleanup_registry().lock() {
                reg.remove(&hook.handle_id);
            }
            continue;
        }
        if let Some(fun) = hook.fun {
            let handle = hook.handle_id as napi_async_cleanup_hook_handle;
            let arg = hook.arg;
            e.enter_context(context, |_| {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: async cleanup hook registered by the addon for this env.
                    unsafe { fun(handle, arg) }
                }));
            });
            active.push(hook);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while active
        .iter()
        .any(|h| !h.state.removed.load(Ordering::Acquire))
    {
        let seen = e.uv_loop.notify_gen();
        let mut progressed = false;
        progressed |= e.uv_loop.poll(e, context);
        progressed |= drain_completed(e, context);
        progressed |= crate::tsfn::drain_ready(e, context);
        let _ = context.run_jobs();
        if !active
            .iter()
            .any(|h| !h.state.removed.load(Ordering::Acquire))
        {
            break;
        }
        if !progressed {
            if Instant::now() >= deadline {
                break;
            }
            e.uv_loop.wait_notify(seen, Duration::from_millis(50));
        }
    }
    // Drain any final uv_close callbacks queued by the last hook before teardown proceeds.
    let _ = e.uv_loop.poll(e, context);
    if let Ok(mut reg) = async_cleanup_registry().lock() {
        for hook in &active {
            reg.remove(&hook.handle_id);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_async_cleanup_hook(
    env: napi_env,
    hook: napi_async_cleanup_hook,
    arg: *mut c_void,
    remove_handle: *mut napi_async_cleanup_hook_handle,
) -> napi_status {
    napi_entry_basic(env, |e| {
        if hook.is_none() {
            return napi_invalid_arg;
        }
        let handle_id = next_async_cleanup_handle_id();
        let state = Arc::new(AsyncCleanupState {
            removed: AtomicBool::new(false),
            uv_loop: Arc::downgrade(&e.uv_loop),
        });
        if let Ok(mut reg) = async_cleanup_registry().lock() {
            reg.insert(handle_id, Arc::clone(&state));
        }
        e.async_cleanup_hooks.borrow_mut().push(AsyncCleanupHook {
            handle_id,
            fun: hook,
            arg,
            state,
        });
        if !remove_handle.is_null() {
            // SAFETY: checked non-null.
            unsafe { *remove_handle = handle_id as napi_async_cleanup_hook_handle };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_async_cleanup_hook(
    remove_handle: napi_async_cleanup_hook_handle,
) -> napi_status {
    if remove_handle.is_null() {
        return napi_invalid_arg;
    }
    let handle_id = remove_handle as usize;
    let removed = async_cleanup_registry()
        .lock()
        .ok()
        .and_then(|mut reg| reg.remove(&handle_id));
    if let Some(state) = removed {
        state.removed.store(true, Ordering::Release);
        if let Some(uv_loop) = state.uv_loop.upgrade() {
            uv_loop.bump_notify();
        }
    }
    napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_adjust_external_memory(
    env: napi_env,
    change_in_bytes: i64,
    result: *mut i64,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let next = e.external_memory.get().saturating_add(change_in_bytes);
        e.external_memory.set(next);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, next) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_uv_event_loop(
    env: napi_env,
    r#loop: *mut *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let ptr = e.uv_loop.as_raw_ptr();
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(r#loop, ptr) }
    })
}
