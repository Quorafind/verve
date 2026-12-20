//! Node-API Stage C Threadsafe Functions (TSFN): bounded/unbounded cross-thread queues,
//! blocking/nonblocking sends, acquire/release/abort lifecycle, event-loop ref/unref, and safe
//! shutdown teardown without raw-pointer UAF.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use boa_engine::{Context, JsObject, JsValue};

use crate::env::{
    EnvAsyncBridge, NapiEnv, OutPtr, napi_entry_basic_res, napi_entry_out, require_non_null,
};
use crate::sys::{
    napi_closing, napi_env, napi_finalize, napi_generic_failure, napi_invalid_arg, napi_ok,
    napi_queue_full, napi_status, napi_threadsafe_function, napi_threadsafe_function_call_js,
    napi_threadsafe_function_call_mode, napi_threadsafe_function_release_mode, napi_tsfn_abort,
    napi_tsfn_blocking, napi_value,
};

/// The state Node's `ThreadSafeFunction` keeps under its mutex.
struct TsfnQueue {
    items: VecDeque<usize>,
    thread_count: usize,
    /// Node's `is_closing`: set by an aborting release, by the loop once the queue is drained
    /// with no thread left, or by teardown. A closing function takes no more calls.
    closing: bool,
    /// The finalizer has run (Node's `handles_closing`): what is left only answers late callers.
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

/// How many queued calls one turn of the loop makes before it yields (Node's
/// `kMaxIterationCount`).
const MAX_CALLS_PER_TURN: usize = 1000;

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

/// Forgets a finalized function once no thread holds it any more. Until then it stays, so a
/// thread that still calls it gets `napi_closing`, as from Node's live object.
fn forget_if_done(tsfn: &TsfnInner, q: &TsfnQueue) {
    if q.finalized
        && q.thread_count == 0
        && let Ok(mut reg) = registry().lock()
    {
        reg.remove(&tsfn.id);
    }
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
        if dispatch_tsfn(e, &tsfn, context) {
            did_work = true;
        }
    }
    did_work
}

/// What one step of the dispatch loop does (Node's `DispatchOne`).
enum Step {
    /// Call the module with the item; `close` once the queue is empty with no thread left.
    Call { data: usize, close: bool },
    /// The function is closing: finalize it.
    Finalize,
    /// Nothing queued.
    Idle,
}

/// Node's `Dispatch`: calls queued items until the queue is empty or the turn's share is
/// used, then finalizes the function if it has closed.
fn dispatch_tsfn(e: &NapiEnv, tsfn: &Arc<TsfnInner>, context: &mut Context) -> bool {
    let mut did_work = false;
    for _ in 0..MAX_CALLS_PER_TURN {
        match next_step(tsfn) {
            Step::Idle => return did_work,
            Step::Finalize => {
                finalize_tsfn(e, tsfn, context);
                return true;
            }
            Step::Call { data, close } => {
                did_work = true;
                if e.async_bridge.alive.load(Ordering::Acquire) {
                    invoke_tsfn_js(e, tsfn, data as *mut c_void, context);
                }
                if close {
                    finalize_tsfn(e, tsfn, context);
                    return true;
                }
            }
        }
    }
    // More is queued: let the loop run other work before the rest.
    tsfn.bridge.notify_tsfn(tsfn.id);
    did_work
}

fn next_step(tsfn: &TsfnInner) -> Step {
    let Ok(mut q) = tsfn.queue.lock() else {
        return Step::Idle;
    };
    if q.finalized {
        return Step::Idle;
    }
    if q.closing {
        return Step::Finalize;
    }
    let was_full = tsfn.max_queue_size > 0 && q.items.len() >= tsfn.max_queue_size;
    let item = q.items.pop_front();
    if item.is_some() && was_full {
        tsfn.space_cv.notify_one();
    }
    let close = q.items.is_empty() && q.thread_count == 0;
    if close {
        q.closing = true;
        tsfn.space_cv.notify_all();
    }
    match item {
        Some(data) => Step::Call { data, close },
        None if close => Step::Finalize,
        None => Step::Idle,
    }
}

/// Calls the module for one queued item, as Node's `CallbackIntoModule<false>`: what the call
/// leaves uncaught follows the module's uncaught-exception policy.
fn invoke_tsfn_js(e: &NapiEnv, tsfn: &TsfnInner, data: *mut c_void, context: &mut Context) {
    let env_ptr = std::ptr::from_ref(e).cast_mut();
    let js_func = e.tsfn_js.borrow().get(&tsfn.id).cloned().flatten();
    let async_res = e.tsfn_resources.borrow().get(&tsfn.id).cloned();
    if let (Some((async_id, res_obj)), Some(hooks)) = (&async_res, e.runtime_hooks.get())
        && *async_id > 0
    {
        (hooks.async_before)(context, *async_id, res_obj);
    }
    e.enter_context(context, |env_ref| {
        let exc = if let Some(call_js) = tsfn.call_js_cb {
            let func_handle = js_func
                .map(|v| env_ref.alloc_value(v))
                .unwrap_or_else(null_mut);
            // SAFETY: `call_js_cb` registered by the addon on this isolate thread.
            let (_, exc) = env_ref.call_into_module(|| unsafe {
                call_js(env_ptr, func_handle, tsfn.context as *mut c_void, data)
            });
            exc
        } else {
            // Node's default `CallJs`: the function, called with no arguments.
            if let Some(func_val) = js_func
                && let Some(callable) = func_val.as_callable()
                // SAFETY: inside `enter_context` on the isolate owner thread.
                && let Some(cx) = unsafe { env_ref.context() }
                && let Err(err) = callable.call(&JsValue::undefined(), &[], cx)
            {
                let _ = env_ref.catch_js_error(err, cx);
            }
            env_ref.take_pending_exception()
        };
        if let Some(exc) = exc {
            env_ref.report_uncaught(exc, false);
        }
    });
    if let (Some((async_id, _)), Some(hooks)) = (&async_res, e.runtime_hooks.get())
        && *async_id > 0
    {
        (hooks.async_after)(context, *async_id);
    }
    let _ = context.run_jobs();
}

/// Node's `Finalize` and `EmptyQueueAndDelete`: the finalizer (its exception under the
/// uncaught-exception policy, dropped during teardown), then the module's `call_js_cb` with no
/// env and no function for each item still queued, so it can free their data.
fn finalize_tsfn(e: &NapiEnv, tsfn: &TsfnInner, context: &mut Context) {
    let left: Vec<usize> = {
        let Ok(mut q) = tsfn.queue.lock() else {
            return;
        };
        if q.finalized {
            return;
        }
        q.finalized = true;
        q.closing = true;
        tsfn.space_cv.notify_all();
        q.items.drain(..).collect()
    };
    if tsfn.refed.swap(false, Ordering::AcqRel) {
        e.sub_active_ref();
    }
    e.tsfn_js.borrow_mut().remove(&tsfn.id);
    let async_res = e.tsfn_resources.borrow_mut().remove(&tsfn.id);
    let teardown = e.shutting_down.get();
    e.enter_context(context, |env_ref| {
        let data = tsfn.finalize_data as *mut c_void;
        let hint = tsfn.context as *mut c_void;
        if teardown {
            if let Some(fin_cb) = tsfn.finalize_cb {
                let env_ptr = std::ptr::from_ref(env_ref).cast_mut();
                // SAFETY: `thread_finalize_cb` registered by the addon for this env.
                let _ = env_ref.call_into_module(|| unsafe { fin_cb(env_ptr, data, hint) });
            }
        } else {
            env_ref.call_finalizer(tsfn.finalize_cb, data, hint, false);
        }
    });
    if let Some(call_js) = tsfn.call_js_cb {
        for item in left {
            // SAFETY: Node calls `call_js_cb` with no env and no function for the items left
            // when the function closes; the addon only frees their data then.
            let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                call_js(
                    null_mut(),
                    null_mut(),
                    tsfn.context as *mut c_void,
                    item as *mut c_void,
                )
            }));
        }
    }
    if let (Some((async_id, _)), Some(hooks)) = (async_res, e.runtime_hooks.get())
        && async_id > 0
    {
        (hooks.async_destroy)(context, async_id);
    }
    if let Ok(q) = tsfn.queue.lock() {
        forget_if_done(tsfn, &q);
    }
}

/// Closes and finalizes every TSFN `e` still has when the isolate shuts down (Node's
/// `Cleanup` hook: `CloseHandlesAndMaybeDelete(true)`).
pub(crate) fn shutdown_env(e: &NapiEnv, context: &mut Context) {
    let ids: Vec<usize> = e.tsfn_js.borrow().keys().copied().collect();
    for id in ids {
        let Some(tsfn) = lookup_tsfn(id as napi_threadsafe_function) else {
            continue;
        };
        if let Ok(mut q) = tsfn.queue.lock() {
            q.closing = true;
            tsfn.space_cv.notify_all();
        }
        finalize_tsfn(e, &tsfn, context);
    }
}

// ─── TSFN C ABI ─────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_threadsafe_function(
    env: napi_env,
    func: napi_value,
    async_resource: napi_value,
    async_resource_name: napi_value,
    max_queue_size: usize,
    initial_thread_count: usize,
    thread_finalize_data: *mut c_void,
    thread_finalize_cb: napi_finalize,
    context: *mut c_void,
    call_js_cb: napi_threadsafe_function_call_js,
    result: *mut napi_threadsafe_function,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        if initial_thread_count == 0 {
            return Err(napi_invalid_arg);
        }
        require_non_null(result)?;
        require_non_null(async_resource_name)?;
        let js_func = if func.is_null() {
            None
        } else {
            e.read_value(func)
        };
        if js_func.is_none() && call_js_cb.is_none() {
            return Err(napi_invalid_arg);
        }
        let name_val = e.require_value(async_resource_name)?;
        let name = e
            .check_js(name_val.to_string(cx), cx)?
            .to_std_string_lossy();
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
        let async_id = e
            .runtime_hooks
            .get()
            .map_or(0, |hooks| (hooks.async_init)(cx, &resource_obj, &name));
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
                finalized: false,
            }),
            space_cv: Condvar::new(),
        });
        e.add_active_ref();
        e.tsfn_js.borrow_mut().insert(id, js_func);
        if async_id > 0 {
            e.tsfn_resources
                .borrow_mut()
                .insert(id, (async_id, resource_obj));
        }
        if let Ok(mut reg) = registry().lock() {
            reg.insert(id, inner);
        } else {
            e.tsfn_js.borrow_mut().remove(&id);
            if let Some((aid, _)) = e.tsfn_resources.borrow_mut().remove(&id)
                && let Some(hooks) = e.runtime_hooks.get()
            {
                (hooks.async_destroy)(cx, aid);
            }
            e.sub_active_ref();
            return Err(napi_generic_failure);
        }
        Ok(id as napi_threadsafe_function)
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
    // Node's `Push` on a closing function: the calling thread is taken as gone.
    if q.closing {
        if q.thread_count == 0 {
            return napi_invalid_arg;
        }
        q.thread_count -= 1;
        forget_if_done(&tsfn, &q);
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
    // Node's `Release`: the last release lets the loop drain the queue and close the function;
    // an aborting one closes it at once, whoever else still holds it.
    let notify = {
        let Ok(mut q) = tsfn.queue.lock() else {
            return napi_generic_failure;
        };
        if q.thread_count == 0 {
            return napi_invalid_arg;
        }
        q.thread_count -= 1;
        forget_if_done(&tsfn, &q);
        let ending = q.thread_count == 0 || mode == napi_tsfn_abort;
        if ending && !q.closing {
            q.closing = mode == napi_tsfn_abort;
            if q.closing {
                tsfn.space_cv.notify_all();
            }
            true
        } else {
            false
        }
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
    napi_entry_basic_res(env, |e| {
        let tsfn = lookup_tsfn(func).ok_or(napi_invalid_arg)?;
        // A finalized function (still listed while a thread holds it) keeps nothing alive:
        // Node's `uv_ref` of its closed handle does nothing, and no finalize would undo the count.
        // Ref and finalize both run on the isolate thread, so the flag cannot change under us.
        if tsfn.queue.lock().map_or(true, |q| q.finalized) {
            return Ok(());
        }
        if !tsfn.refed.swap(true, Ordering::AcqRel) {
            e.add_active_ref();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unref_threadsafe_function(
    env: napi_env,
    func: napi_threadsafe_function,
) -> napi_status {
    napi_entry_basic_res(env, |e| {
        let tsfn = lookup_tsfn(func).ok_or(napi_invalid_arg)?;
        if tsfn.refed.swap(false, Ordering::AcqRel) {
            e.sub_active_ref();
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    use boa_engine::{Source, js_string};

    use crate::sys::{napi_tsfn_nonblocking, napi_tsfn_release};
    use crate::{HostCallbacks, RuntimeHooks};

    thread_local! {
        static HOOK_LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static NEXT_ASYNC_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(100) };
    }

    fn hook_init(cx: &mut Context, resource: &JsObject, kind: &str) -> u64 {
        let id = NEXT_ASYNC_ID.with(|c| {
            let v = c.get();
            c.set(v + 1);
            v
        });
        let tag = resource
            .get(js_string!("tag"), cx)
            .ok()
            .and_then(|v| v.as_number())
            .map_or(0, |n| n as i64);
        HOOK_LOG.with(|log| log.borrow_mut().push(format!("init:{id}:{kind}:{tag}")));
        id
    }

    fn hook_before(cx: &mut Context, id: u64, resource: &JsObject) {
        let tag = resource
            .get(js_string!("tag"), cx)
            .ok()
            .and_then(|v| v.as_number())
            .map_or(0, |n| n as i64);
        let _ = cx
            .global_object()
            .set(js_string!("__activeAsyncId"), id as f64, false, cx);
        HOOK_LOG.with(|log| log.borrow_mut().push(format!("before:{id}:{tag}")));
    }

    fn hook_after(cx: &mut Context, id: u64) {
        let _ = cx
            .global_object()
            .set(js_string!("__activeAsyncId"), 0.0, false, cx);
        HOOK_LOG.with(|log| log.borrow_mut().push(format!("after:{id}")));
    }

    fn hook_destroy(_cx: &mut Context, id: u64) {
        HOOK_LOG.with(|log| log.borrow_mut().push(format!("destroy:{id}")));
    }

    fn make_hooked_env() -> (Box<NapiEnv>, Context) {
        let host = Arc::new(HostCallbacks {
            wake: Arc::new(|| {}),
            report_exception: |_cx, _val| {},
            make_buffer: |_cx, _bytes| Ok(JsValue::undefined()),
            make_buffer_from_ab: |_cx, _ab| Ok(JsValue::undefined()),
            is_buffer: |_val, _cx| false,
        });
        let hooks = RuntimeHooks {
            async_init: hook_init,
            async_before: hook_before,
            async_after: hook_after,
            async_destroy: hook_destroy,
            domain_enter: |_cx, _recv| None,
            domain_exit: |_cx, _dom| {},
            domain_attach_thrown: |_cx, _err, _dom| {},
        };
        let env = Box::new(NapiEnv::new(
            "tsfn-hooks-test".to_owned(),
            crate::sys::NAPI_VERSION as i32,
            host,
            Some(hooks),
            Arc::new(AtomicUsize::new(0)),
        ));
        (env, Context::default())
    }

    fn create_simple_tsfn(
        env_ptr: napi_env,
        cb_h: napi_value,
        res_h: napi_value,
        name_h: napi_value,
    ) -> (napi_status, napi_threadsafe_function) {
        let mut handle: napi_threadsafe_function = null_mut();
        // SAFETY: caller supplies valid `env_ptr` and N-API handles inside `enter_context`.
        let st = unsafe {
            napi_create_threadsafe_function(
                env_ptr,
                cb_h,
                res_h,
                name_h,
                0,
                1,
                null_mut(),
                None,
                null_mut(),
                None,
                &mut handle,
            )
        };
        (st, handle)
    }

    #[test]
    fn tsfn_propagates_async_hooks_context_and_cleans_up_resource() {
        HOOK_LOG.with(|log| log.borrow_mut().clear());
        NEXT_ASYNC_ID.with(|c| c.set(100));

        let (env, mut cx) = make_hooked_env();
        let cb_val = cx
            .eval(Source::from_bytes(
                "globalThis.__seen = []; \
                 () => { globalThis.__seen.push(globalThis.__activeAsyncId); }",
            ))
            .expect("eval cb");
        let res_val = cx
            .eval(Source::from_bytes("({ tag: 42 })"))
            .expect("eval resource");
        let name_val = JsValue::from(js_string!("custom_tsfn"));

        let env_ptr = std::ptr::from_ref(&*env).cast_mut();
        let mut handle: napi_threadsafe_function = null_mut();
        env.enter_context(&mut cx, |e| {
            let (cb_h, res_h, name_h) = (
                e.alloc_value(cb_val),
                e.alloc_value(res_val),
                e.alloc_value(name_val),
            );
            assert_eq!(
                create_simple_tsfn(env_ptr, cb_h, res_h, null_mut()).0,
                napi_invalid_arg
            );
            let (st, created) = create_simple_tsfn(env_ptr, cb_h, res_h, name_h);
            assert_eq!(st, napi_ok);
            assert!(!created.is_null());
            assert_eq!(e.tsfn_resources.borrow().len(), 1);
            handle = created;
        });

        // SAFETY: `handle` is live with thread_count == 1.
        unsafe {
            assert_eq!(
                napi_call_threadsafe_function(handle, null_mut(), napi_tsfn_nonblocking),
                napi_ok
            );
            assert_eq!(
                napi_call_threadsafe_function(handle, null_mut(), napi_tsfn_nonblocking),
                napi_ok
            );
            assert_eq!(
                napi_release_threadsafe_function(handle, napi_tsfn_release),
                napi_ok
            );
        }

        assert!(drain_ready(&env, &mut cx));
        assert!(env.tsfn_resources.borrow().is_empty());

        let seen = cx
            .eval(Source::from_bytes("globalThis.__seen.join(',')"))
            .expect("read seen")
            .to_string(&mut cx)
            .expect("to_string")
            .to_std_string_escaped();
        assert_eq!(seen, "100,100");
        assert_eq!(
            HOOK_LOG.with(|l| l.borrow().clone()),
            vec![
                "init:100:custom_tsfn:42",
                "before:100:42",
                "after:100",
                "before:100:42",
                "after:100",
                "destroy:100",
            ]
        );
    }
}
