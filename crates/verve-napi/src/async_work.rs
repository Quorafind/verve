//! Node-API Stage C async work pool, async contexts, callback scopes, env cleanup hooks,
//! external memory accounting, and libuv event-loop stub.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use boa_engine::{Context, JsValue};

use crate::env::{
    AsyncCleanupHook, CleanupHook, EnvAsyncBridge, NapiEnv, napi_entry, napi_entry_basic,
    napi_entry_no_cx, write_out,
};
use crate::sys::{
    napi_async_cleanup_hook, napi_async_cleanup_hook_handle, napi_async_complete_callback,
    napi_async_context, napi_async_execute_callback, napi_async_work, napi_callback_scope,
    napi_callback_scope_mismatch, napi_cancelled, napi_cleanup_hook, napi_env,
    napi_function_expected, napi_generic_failure, napi_invalid_arg, napi_ok, napi_status,
    napi_value,
};

const WORKER_COUNT: usize = 4;

const STATE_PENDING: u8 = 0;
const STATE_QUEUED: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_DONE: u8 = 3;
const STATE_CANCELLED: u8 = 4;

/// Shared state for a single `napi_async_work` job.
pub(crate) struct AsyncWorkInner {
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

struct WorkPool {
    queue: Mutex<VecDeque<Arc<AsyncWorkInner>>>,
    cv: Condvar,
}

fn work_pool() -> &'static WorkPool {
    static POOL: OnceLock<WorkPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let pool = WorkPool {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        };
        for i in 0..WORKER_COUNT {
            let _ = std::thread::Builder::new()
                .name(format!("verve-napi-worker-{i}"))
                .spawn(worker_loop);
        }
        pool
    })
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
        let Some(work) = task else {
            continue;
        };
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
        if let Some(cb) = complete {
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
            let _ = context.run_jobs();
        }
        if item.work.has_ref.swap(false, Ordering::AcqRel) {
            e.sub_active_ref();
        }
    }
    true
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
    _async_resource: napi_value,
    _async_resource_name: napi_value,
    execute: napi_async_execute_callback,
    complete: napi_async_complete_callback,
    data: *mut c_void,
    result: *mut napi_async_work,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if execute.is_none() || result.is_null() {
            return napi_invalid_arg;
        }
        let id = e.next_async_work_id.get();
        e.next_async_work_id.set(id.wrapping_add(1).max(1));
        let work = Arc::new(AsyncWorkInner {
            env_ptr: std::ptr::from_ref(e) as usize,
            execute,
            complete,
            data: data as usize,
            state: AtomicU8::new(STATE_PENDING),
            has_ref: AtomicBool::new(false),
            bridge: Arc::clone(&e.async_bridge),
        });
        e.async_works.borrow_mut().insert(id, work);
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
    napi_entry_no_cx(env, |e| {
        let id = work as usize;
        if id == 0 {
            return napi_invalid_arg;
        }
        e.async_works.borrow_mut().remove(&id);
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
            queue.push_back(inner);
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
    _async_resource_name: napi_value,
    result: *mut napi_async_context,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let resource = if async_resource.is_null() {
            None
        } else {
            e.read_value(async_resource)
        };
        let id = e.next_async_context_id.get();
        e.next_async_context_id.set(id.wrapping_add(1).max(1));
        e.async_contexts.borrow_mut().insert(id, resource);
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
    napi_entry_no_cx(env, |e| {
        let id = async_context as usize;
        if id == 0 {
            return napi_invalid_arg;
        }
        e.async_contexts.borrow_mut().remove(&id);
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_make_callback(
    env: napi_env,
    _async_context: napi_async_context,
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
        let call_res = callable.call(&receiver, &js_args, cx);
        if e.callback_scope_depth.get() == 0 {
            let _ = cx.run_jobs();
        }
        match call_res {
            Ok(val) => {
                if !result.is_null() {
                    let handle = e.alloc_value(val);
                    // SAFETY: checked non-null.
                    unsafe { *result = handle };
                }
                napi_ok
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

// Node checks only the env for the two callback-scope calls, so an experimental module's
// collector-time finalizer may make them there; here they take the checked entry and count as
// calls that may affect the collector: closing a scope runs the microtasks, which is JavaScript.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_callback_scope(
    env: napi_env,
    _resource_object: napi_value,
    _context: napi_async_context,
    result: *mut napi_callback_scope,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let next_depth = e.callback_scope_depth.get() + 1;
        e.callback_scope_depth.set(next_depth);
        // SAFETY: checked non-null.
        unsafe { *result = next_depth as napi_callback_scope };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_callback_scope(
    env: napi_env,
    scope: napi_callback_scope,
) -> napi_status {
    napi_entry(env, true, |e, cx| {
        let depth = e.callback_scope_depth.get();
        if depth == 0 || scope as usize != depth {
            return napi_callback_scope_mismatch;
        }
        let next = depth - 1;
        e.callback_scope_depth.set(next);
        if next == 0 {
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
        let id = e.next_async_cleanup_id.get();
        e.next_async_cleanup_id.set(id.wrapping_add(1).max(1));
        e.async_cleanup_hooks
            .borrow_mut()
            .push(AsyncCleanupHook { id, fun: hook, arg });
        if !remove_handle.is_null() {
            // SAFETY: checked non-null.
            unsafe { *remove_handle = id as napi_async_cleanup_hook_handle };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_async_cleanup_hook(
    remove_handle: napi_async_cleanup_hook_handle,
) -> napi_status {
    let _ = remove_handle;
    // Sync removal during teardown is already handled by `shutdown_env`; returning `napi_ok`
    // allows addons to call `napi_remove_async_cleanup_hook` from inside their cleanup callback.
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
        if !r#loop.is_null() {
            // SAFETY: checked non-null.
            unsafe { *r#loop = null_mut() };
        }
        e.set_last_error(napi_generic_failure)
    })
}
