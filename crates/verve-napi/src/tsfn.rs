//! Node-API Stage C Threadsafe Functions (TSFN): bounded/unbounded cross-thread queues,
//! blocking/nonblocking sends, acquire/release/abort lifecycle, event-loop ref/unref, and safe
//! shutdown teardown without raw-pointer UAF.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use boa_engine::{Context, JsValue};

use crate::env::{EnvAsyncBridge, NapiEnv, napi_entry, napi_entry_no_cx};
use crate::sys::{
    napi_closing, napi_env, napi_finalize, napi_generic_failure, napi_invalid_arg, napi_ok,
    napi_queue_full, napi_status, napi_threadsafe_function, napi_threadsafe_function_call_js,
    napi_threadsafe_function_call_mode, napi_threadsafe_function_release_mode, napi_tsfn_abort,
    napi_tsfn_blocking, napi_value,
};

struct TsfnQueue {
    items: VecDeque<usize>,
    thread_count: usize,
    closing: bool,
    aborted: bool,
    finalized: bool,
}

struct TsfnInner {
    id: usize,
    max_queue_size: usize,
    context: usize,
    call_js_cb: napi_threadsafe_function_call_js,
    finalize_cb: napi_finalize,
    finalize_data: usize,
    refed: AtomicBool,
    bridge: Arc<EnvAsyncBridge>,
    queue: Mutex<TsfnQueue>,
    space_cv: Condvar,
}

// SAFETY: `TsfnInner` only stores opaque C pointers per the Node-API TSFN contract; the JS
// function value lives exclusively inside `NapiEnv::tsfn_js` on the isolate owner thread.
unsafe impl Send for TsfnInner {}
// SAFETY: all mutable state inside `TsfnInner` is synchronized by `Mutex` or atomics.
unsafe impl Sync for TsfnInner {}

fn registry() -> &'static Mutex<HashMap<usize, Arc<TsfnInner>>> {
    static REG: OnceLock<Mutex<HashMap<usize, Arc<TsfnInner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_tsfn_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).max(1)
}

fn lookup_tsfn(handle: napi_threadsafe_function) -> Option<Arc<TsfnInner>> {
    let id = handle as usize;
    if id == 0 {
        return None;
    }
    registry().lock().ok()?.get(&id).cloned()
}

fn remove_tsfn(id: usize) -> Option<Arc<TsfnInner>> {
    registry().lock().ok()?.remove(&id)
}

/// Drains all queued TSFN callbacks and finalizes closed TSFNs on the isolate thread.
pub(crate) fn drain_ready(e: &NapiEnv, context: &mut Context) -> bool {
    let ready_ids: Vec<usize> = {
        let Ok(mut ready) = e.async_bridge.tsfn_ready.lock() else {
            return false;
        };
        ready.drain(..).collect()
    };
    if ready_ids.is_empty() {
        return false;
    }
    let mut did_work = false;
    let mut seen = std::collections::HashSet::new();
    for id in ready_ids {
        if !seen.insert(id) {
            continue;
        }
        let Some(tsfn) = lookup_tsfn(id as napi_threadsafe_function) else {
            continue;
        };
        if dispatch_one_tsfn(e, &tsfn, context) {
            did_work = true;
        }
    }
    did_work
}

fn dispatch_one_tsfn(e: &NapiEnv, tsfn: &Arc<TsfnInner>, context: &mut Context) -> bool {
    let mut did_work = false;
    let env_ptr = std::ptr::from_ref(e).cast_mut();
    loop {
        let next_item = {
            let Ok(mut q) = tsfn.queue.lock() else {
                break;
            };
            let item = q.items.pop_front();
            if item.is_some() && tsfn.max_queue_size > 0 {
                tsfn.space_cv.notify_one();
            }
            (item, q.aborted)
        };
        let (Some(data), aborted) = next_item else {
            break;
        };
        did_work = true;
        if !aborted && e.async_bridge.alive.load(Ordering::Acquire) {
            invoke_tsfn_js(e, env_ptr, tsfn, data as *mut c_void, context);
        }
    }
    let should_finalize = {
        let Ok(mut q) = tsfn.queue.lock() else {
            return did_work;
        };
        if q.closing && q.thread_count == 0 && !q.finalized && q.items.is_empty() {
            q.finalized = true;
            true
        } else {
            false
        }
    };
    if should_finalize {
        did_work = true;
        finalize_tsfn(e, env_ptr, tsfn, context);
    }
    did_work
}

fn invoke_tsfn_js(
    e: &NapiEnv,
    env_ptr: napi_env,
    tsfn: &TsfnInner,
    data: *mut c_void,
    context: &mut Context,
) {
    let js_func = e.tsfn_js.borrow().get(&tsfn.id).cloned().flatten();
    e.enter_context(context, |env_ref| {
        if let Some(call_js) = tsfn.call_js_cb {
            let func_handle = js_func
                .map(|v| env_ref.alloc_value(v))
                .unwrap_or_else(null_mut);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `call_js_cb` registered by the addon on this isolate thread.
                unsafe { call_js(env_ptr, func_handle, tsfn.context as *mut c_void, data) }
            }));
        } else if let Some(func_val) = js_func
            && let Some(callable) = func_val.as_callable()
        {
            // SAFETY: inside `enter_context` on the isolate owner thread.
            if let Some(cx) = unsafe { env_ref.context() }
                && let Err(err) = callable.call(&JsValue::undefined(), &[], cx)
            {
                let _ = env_ref.catch_js_error(err, cx);
            }
        }
        if let Some(exc) = env_ref.take_pending_exception() {
            // SAFETY: inside `enter_context` on the isolate owner thread.
            if let Some(cx) = unsafe { env_ref.context() } {
                (env_ref.host.report_exception)(cx, exc);
            }
        }
    });
    let _ = context.run_jobs();
}

fn finalize_tsfn(e: &NapiEnv, env_ptr: napi_env, tsfn: &TsfnInner, context: &mut Context) {
    if tsfn.refed.swap(false, Ordering::AcqRel) {
        e.sub_active_ref();
    }
    e.tsfn_js.borrow_mut().remove(&tsfn.id);
    let _ = remove_tsfn(tsfn.id);
    if let Some(fin_cb) = tsfn.finalize_cb {
        e.enter_context(context, |_| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `thread_finalize_cb` registered by the addon for this env.
                unsafe {
                    fin_cb(
                        env_ptr,
                        tsfn.finalize_data as *mut c_void,
                        tsfn.context as *mut c_void,
                    )
                }
            }));
        });
    }
}

/// Aborts and finalizes all remaining TSFNs owned by `e` when the isolate shuts down.
pub(crate) fn shutdown_env(e: &NapiEnv, context: &mut Context) {
    let ids: Vec<usize> = e.tsfn_js.borrow().keys().copied().collect();
    let env_ptr = std::ptr::from_ref(e).cast_mut();
    for id in ids {
        let Some(tsfn) = lookup_tsfn(id as napi_threadsafe_function) else {
            continue;
        };
        let should_finalize = {
            let Ok(mut q) = tsfn.queue.lock() else {
                continue;
            };
            q.closing = true;
            q.aborted = true;
            q.items.clear();
            tsfn.space_cv.notify_all();
            if q.finalized {
                false
            } else {
                q.finalized = true;
                true
            }
        };
        if should_finalize {
            finalize_tsfn(e, env_ptr, &tsfn, context);
        }
    }
}

// ─── TSFN C ABI ─────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_threadsafe_function(
    env: napi_env,
    func: napi_value,
    _async_resource: napi_value,
    _async_resource_name: napi_value,
    max_queue_size: usize,
    initial_thread_count: usize,
    thread_finalize_data: *mut c_void,
    thread_finalize_cb: napi_finalize,
    context: *mut c_void,
    call_js_cb: napi_threadsafe_function_call_js,
    result: *mut napi_threadsafe_function,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        if initial_thread_count == 0 || result.is_null() {
            return napi_invalid_arg;
        }
        let js_func = if func.is_null() {
            None
        } else {
            e.read_value(func)
        };
        if js_func.is_none() && call_js_cb.is_none() {
            return napi_invalid_arg;
        }
        let id = next_tsfn_id();
        let inner = Arc::new(TsfnInner {
            id,
            max_queue_size,
            context: context as usize,
            call_js_cb,
            finalize_cb: thread_finalize_cb,
            finalize_data: thread_finalize_data as usize,
            refed: AtomicBool::new(true),
            bridge: Arc::clone(&e.async_bridge),
            queue: Mutex::new(TsfnQueue {
                items: VecDeque::new(),
                thread_count: initial_thread_count,
                closing: false,
                aborted: false,
                finalized: false,
            }),
            space_cv: Condvar::new(),
        });
        e.add_active_ref();
        e.tsfn_js.borrow_mut().insert(id, js_func);
        if let Ok(mut reg) = registry().lock() {
            reg.insert(id, inner);
        } else {
            e.tsfn_js.borrow_mut().remove(&id);
            e.sub_active_ref();
            return napi_generic_failure;
        }
        // SAFETY: checked non-null.
        unsafe { *result = id as napi_threadsafe_function };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_threadsafe_function_context(
    func: napi_threadsafe_function,
    result: *mut *mut c_void,
) -> napi_status {
    if result.is_null() {
        return napi_invalid_arg;
    }
    let Some(tsfn) = lookup_tsfn(func) else {
        return napi_invalid_arg;
    };
    // SAFETY: checked non-null.
    unsafe { *result = tsfn.context as *mut c_void };
    napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_threadsafe_function(
    func: napi_threadsafe_function,
    data: *mut c_void,
    is_blocking: napi_threadsafe_function_call_mode,
) -> napi_status {
    let Some(tsfn) = lookup_tsfn(func) else {
        return napi_invalid_arg;
    };
    let Ok(mut q) = tsfn.queue.lock() else {
        return napi_generic_failure;
    };
    while tsfn.max_queue_size > 0 && q.items.len() >= tsfn.max_queue_size && !q.closing {
        if is_blocking != napi_tsfn_blocking {
            return napi_queue_full;
        }
        match tsfn.space_cv.wait(q) {
            Ok(guard) => q = guard,
            Err(_) => return napi_generic_failure,
        }
    }
    if q.closing {
        return napi_closing;
    }
    q.items.push_back(data as usize);
    drop(q);
    tsfn.bridge.notify_tsfn(tsfn.id);
    napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_acquire_threadsafe_function(
    func: napi_threadsafe_function,
) -> napi_status {
    let Some(tsfn) = lookup_tsfn(func) else {
        return napi_invalid_arg;
    };
    let Ok(mut q) = tsfn.queue.lock() else {
        return napi_generic_failure;
    };
    if q.closing {
        return napi_closing;
    }
    q.thread_count = q.thread_count.saturating_add(1);
    napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_release_threadsafe_function(
    func: napi_threadsafe_function,
    mode: napi_threadsafe_function_release_mode,
) -> napi_status {
    let Some(tsfn) = lookup_tsfn(func) else {
        return napi_invalid_arg;
    };
    let notify = {
        let Ok(mut q) = tsfn.queue.lock() else {
            return napi_generic_failure;
        };
        if q.thread_count == 0 {
            return napi_invalid_arg;
        }
        q.thread_count -= 1;
        if mode == napi_tsfn_abort {
            q.closing = true;
            q.aborted = true;
            tsfn.space_cv.notify_all();
        }
        if q.thread_count == 0 {
            q.closing = true;
            tsfn.space_cv.notify_all();
        }
        q.closing
    };
    if notify {
        tsfn.bridge.notify_tsfn(tsfn.id);
    }
    napi_ok
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_ref_threadsafe_function(
    env: napi_env,
    func: napi_threadsafe_function,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(tsfn) = lookup_tsfn(func) else {
            return napi_invalid_arg;
        };
        if !tsfn.refed.swap(true, Ordering::AcqRel) {
            e.add_active_ref();
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unref_threadsafe_function(
    env: napi_env,
    func: napi_threadsafe_function,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(tsfn) = lookup_tsfn(func) else {
            return napi_invalid_arg;
        };
        if tsfn.refed.swap(false, Ordering::AcqRel) {
            e.sub_active_ref();
        }
        napi_ok
    })
}
