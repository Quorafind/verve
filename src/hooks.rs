//! Node's modules for watching a program run — `async_hooks`, `diagnostics_channel`,
//! `perf_hooks`, `inspector`, `trace_events` — as far as libraries bundled into plugins use them:
//! SDKs that keep a request's context in an `AsyncLocalStorage`, or publish to a diagnostics
//! channel nobody here subscribes to.
//!
//! `AsyncLocalStorage` keeps its store for the synchronous part of `run`, and carries it into the
//! callbacks queued while it is set: microtasks (`queueMicrotask`, `process.nextTick`) and
//! timers. A promise reaction runs with the stores set where it was *registered* — the `then`,
//! the `await` — as Node's does, so an `await` on a promise that settles after `run` returned
//! still resumes inside `run`'s store ([`Hooks`]). `AsyncResource` captures the stores where it
//! is made and restores them in `runInAsyncScope`. `createHook` answers a hook that is enabled
//! and disabled but never called.
//!
//! The same hooks note promises rejected with no handler, and tell `process` of them —
//! `unhandledRejection`, `rejectionHandled` — once the microtasks are done.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsString, JsValue,
    builtins::promise::{OperationType, Promise, PromiseState},
    context::{HostHooks, intrinsics::Intrinsics},
    heap::{HeapObj, HeapVal},
    job::JobCallback,
    js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{JsFunction, JsPromise},
    realm::Realm,
};
use boa_heap::Trace;

use crate::native::{
    ClassSpec, arg, array, class, closure, coded_error, exports, function, get, hidden, js_text,
    list_of, object,
};

// ─── The current stores ─────────────────────────────────────────────────────────────────────

/// Which `AsyncLocalStorage` holds which store, now.
#[derive(Default)]
struct Stores {
    active: RefCell<Vec<(JsObject, JsValue)>>,
}

fn stores(context: &mut Context) -> Rc<Stores> {
    if let Some(stores) = context.get_data::<Rc<Stores>>() {
        return stores.clone();
    }
    let stores = Rc::new(Stores::default());
    context.insert_data(stores.clone());
    stores
}

fn has_active_stores(context: &Context) -> bool {
    context
        .get_data::<Rc<Stores>>()
        .is_some_and(|s| !s.active.borrow().is_empty())
}

fn current(context: &Context) -> Vec<(JsObject, JsValue)> {
    context
        .get_data::<Rc<Stores>>()
        .map(|s| s.active.borrow().clone())
        .unwrap_or_default()
}

/// Runs `f` with `snapshot` as the current stores, and puts back what was there before.
fn within<R>(
    context: &mut Context,
    snapshot: Vec<(JsObject, JsValue)>,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let state = stores(context);
    let before = state.active.replace(snapshot);
    let out = f(context);
    *state.active.borrow_mut() = before;
    out
}

/// Captures the active `AsyncLocalStorage` stores for a queued microtask (empty when unused,
/// incurring zero heap allocation).
pub(crate) fn snapshot_stores(context: &Context) -> Vec<(JsObject, JsValue)> {
    current(context)
}

/// Runs `f` with `snapshot` installed as the active `AsyncLocalStorage` stores if non-empty,
/// avoiding an extra closure wrapper around every queued `PromiseJob`.
pub(crate) fn run_with_stores<R>(
    context: &mut Context,
    snapshot: Vec<(JsObject, JsValue)>,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    if snapshot.is_empty() {
        f(context)
    } else {
        within(context, snapshot, f)
    }
}

/// A timer's callback, made to run with the stores set when it was started.
pub(crate) fn carry_callback(callback: JsValue, context: &mut Context) -> JsValue {
    let snapshot = current(context);
    if snapshot.is_empty() {
        return callback;
    }
    let pairs = snapshot_value(snapshot, context);
    closure(
        context,
        "",
        0,
        |this, args, (callback, pairs): &(HeapVal, HeapVal), cx| {
            let snapshot = snapshot_of(&pairs.to_js_value(), cx)?;
            within(cx, snapshot, |cx| {
                crate::call(cx, &callback.to_js_value(), this, args)
            })
        },
        (
            HeapVal::from_js_value(callback),
            HeapVal::from_js_value(pairs),
        ),
    )
    .into()
}

// ─── The host's hooks ───────────────────────────────────────────────────────────────────────

/// The runtime's answers to the engine's host hooks: a promise reaction runs with the stores
/// set where it was registered, and a promise rejected with no handler is noted for
/// [`report_rejections`].
pub(crate) struct Hooks;

/// The stores a reaction was registered under, kept on its job callback.
#[derive(Trace, JsData)]
struct Registered(Vec<(HeapObj, HeapVal)>);

impl HostHooks for Hooks {
    fn create_global_object_in(
        &self,
        intrinsics: &Intrinsics,
        heap: &mut boa_engine::heap::Heap,
    ) -> JsObject {
        crate::vm::global_object(intrinsics, heap)
    }

    fn ensure_can_compile_strings(
        &self,
        realm: Realm,
        _parameters: &[JsString],
        _body: &JsString,
        _direct: bool,
        _context: &mut Context,
    ) -> JsResult<()> {
        crate::vm::ensure_can_compile_strings(&realm)
    }

    fn make_job_callback(&self, callback: JsFunction, context: &mut Context) -> JobCallback {
        if !has_active_stores(context) {
            return JobCallback::empty(callback);
        }
        let snapshot = current(context)
            .into_iter()
            .map(|(storage, store)| {
                (
                    HeapObj::from_js_object(storage),
                    HeapVal::from_js_value(store),
                )
            })
            .collect();
        JobCallback::new(callback, Registered(snapshot))
    }

    fn call_job_callback(
        &self,
        job: &JobCallback,
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let Some(Registered(snapshot)) = job
            .host_defined_opt()
            .and_then(|d| d.downcast_ref::<Registered>())
        else {
            if !has_active_stores(context) {
                return job.callback_ref().call(this, args, context);
            }
            return within(context, Vec::new(), |context| {
                job.callback_ref().call(this, args, context)
            });
        };
        let snapshot = snapshot
            .iter()
            .map(|(storage, store)| (storage.to_js_object(), store.to_js_value()))
            .collect();
        within(context, snapshot, |context| {
            job.callback_ref().call(this, args, context)
        })
    }

    fn promise_rejection_tracker(
        &self,
        promise: &JsObject<Promise>,
        operation: OperationType,
        context: &mut Context,
    ) {
        let promise = promise.clone().upcast();
        let state = rejections(context);
        match operation {
            OperationType::Reject => {
                // Node numbers a rejection when it has no handler yet, whether or not one
                // arrives within the turn.
                let id = state.last_id.get() + 1;
                state.last_id.set(id);
                state.pending.borrow_mut().push((promise, id));
            }
            OperationType::Handle => {
                let mut pending = state.pending.borrow_mut();
                if let Some(at) = pending
                    .iter()
                    .position(|(p, _)| JsObject::equals(p, &promise))
                {
                    // Handled within the same turn: it was never unhandled.
                    pending.remove(at);
                    return;
                }
                drop(pending);
                let mut reported = state.reported.borrow_mut();
                if let Some(at) = reported
                    .iter()
                    .position(|(p, _)| JsObject::equals(p, &promise))
                    && let Some((promise, id)) = reported.remove(at)
                {
                    state.handled_late.borrow_mut().push((promise, id));
                }
            }
        }
    }
}

/// Promises rejected with no handler, from the rejection to the end of the turn, and after.
#[derive(Default)]
struct Rejections {
    /// The number of the latest rejection that had no handler when it rejected.
    last_id: Cell<u64>,
    /// Rejected with no handler, not yet reported, with its number.
    pending: RefCell<Vec<(JsObject, u64)>>,
    /// Reported as unhandled, so a handler added later is `rejectionHandled`. Only the latest
    /// [`REMEMBERED_REJECTIONS`] are kept: each holds its reason alive, and a program that
    /// leaves hundreds unhandled is not going to handle the oldest.
    reported: RefCell<VecDeque<(JsObject, u64)>>,
    /// Reported, and handled after all.
    handled_late: RefCell<Vec<(JsObject, u64)>>,
}

const REMEMBERED_REJECTIONS: usize = 256;

fn rejections(context: &mut Context) -> Rc<Rejections> {
    if let Some(state) = context.get_data::<Rc<Rejections>>() {
        return state.clone();
    }
    let state = Rc::new(Rejections::default());
    context.insert_data(state.clone());
    state
}

/// Tells `process` of the rejections this turn left unhandled — `unhandledRejection`, with the
/// reason and the promise — and of reported ones that have a handler now (`rejectionHandled`).
/// With nobody listening for `unhandledRejection`, the reason goes to the console, as an uncaught
/// error does — or, in a host that reports its uncaught errors (an Electron main process), to
/// Node's warnings (two for the rejection, one more if it is handled later). Called when the
/// microtask queue is empty; `true` when it said anything, since a listener may have queued
/// microtasks of its own.
pub(crate) fn report_rejections(context: &mut Context) -> bool {
    let Some(state) = context.get_data::<Rc<Rejections>>().cloned() else {
        return false;
    };
    let pending = std::mem::take(&mut *state.pending.borrow_mut());
    let handled_late = std::mem::take(&mut *state.handled_late.borrow_mut());
    if pending.is_empty() && handled_late.is_empty() {
        return false;
    }
    let process = crate::native::global(context, "process").unwrap_or_default();
    // Node tells of the rejections handled late before it looks at the new ones.
    for (promise, id) in handled_late {
        let heard = emit(
            &process,
            &[js_text("rejectionHandled"), promise.into()],
            context,
        );
        if !heard && crate::process::reports_to_host(context) {
            crate::uncaught::warn_handled_rejection(context, id);
        }
    }
    for (promise, id) in pending {
        let Ok(PromiseState::Rejected(reason)) =
            JsPromise::from_object(promise.clone()).map(|p| p.state())
        else {
            continue;
        };
        let heard = emit(
            &process,
            &[
                js_text("unhandledRejection"),
                reason.clone(),
                promise.clone().into(),
            ],
            context,
        );
        if !heard && crate::process::profile(context).is_some() {
            crate::process::unhandled_rejection(context, reason);
        } else if !heard && crate::process::reports_to_host(context) {
            crate::uncaught::warn_unhandled_rejection(context, &reason, id);
        } else if !heard {
            let error = JsError::from_opaque(reason);
            crate::uncaught::console_uncaught(context, "Uncaught (in promise)", &error);
        }
        let mut reported = state.reported.borrow_mut();
        if reported.len() == REMEMBERED_REJECTIONS {
            reported.pop_front();
        }
        reported.push_back((promise, id));
    }
    true
}

/// `process.emit(...)`, and whether anyone listened. A listener that throws is an uncaught error
/// like any other, and counts as having heard.
fn emit(process: &JsValue, args: &[JsValue], context: &mut Context) -> bool {
    if !process.is_object() {
        return false;
    }
    match crate::native::invoke(process, "emit", args, context) {
        Ok(heard) => heard.to_boolean(),
        Err(error) => {
            crate::report(context, &error);
            true
        }
    }
}

/// Stores as a value a function can hold: `[[storage, store], …]`.
fn snapshot_value(snapshot: Vec<(JsObject, JsValue)>, context: &mut Context) -> JsValue {
    let pairs: Vec<JsValue> = snapshot
        .into_iter()
        .map(|(storage, store)| array(context, vec![storage.into(), store]))
        .collect();
    array(context, pairs)
}

fn snapshot_of(value: &JsValue, context: &mut Context) -> JsResult<Vec<(JsObject, JsValue)>> {
    let mut out = Vec::new();
    for pair in list_of(value, context)? {
        let pair = list_of(&pair, context)?;
        if let (Some(storage), Some(store)) =
            (pair.first().and_then(JsValue::as_object), pair.get(1))
        {
            out.push((storage, store.clone()));
        }
    }
    Ok(out)
}

/// The current stores with `storage` holding `store` (or none, `None`).
fn with_store(
    context: &Context,
    storage: &JsObject,
    store: Option<JsValue>,
) -> Vec<(JsObject, JsValue)> {
    let mut snapshot: Vec<_> = current(context)
        .into_iter()
        .filter(|(s, _)| !JsObject::equals(s, storage))
        .collect();
    if let Some(store) = store {
        snapshot.push((storage.clone(), store));
    }
    snapshot
}

fn call_rest(context: &mut Context, args: &[JsValue], from: usize) -> JsResult<JsValue> {
    let f = arg(args, from);
    let rest: Vec<JsValue> = args.iter().skip(from + 1).cloned().collect();
    crate::call(context, &f, &JsValue::undefined(), &rest)
}

// ─── AsyncLocalStorage ──────────────────────────────────────────────────────────────────────

const STORAGE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("run", 2, |this, args, cx| {
        let storage = this
            .as_object()
            .ok_or_else(|| crate::native::type_error("not an AsyncLocalStorage"))?;
        let snapshot = with_store(cx, &storage, Some(arg(args, 0)));
        within(cx, snapshot, |cx| call_rest(cx, args, 1))
    }),
    ("exit", 1, |this, args, cx| {
        let storage = this
            .as_object()
            .ok_or_else(|| crate::native::type_error("not an AsyncLocalStorage"))?;
        let snapshot = with_store(cx, &storage, None);
        within(cx, snapshot, |cx| call_rest(cx, args, 0))
    }),
    ("getStore", 0, |this, _, cx| {
        let Some(storage) = this.as_object() else {
            return Ok(JsValue::undefined());
        };
        Ok(current(cx)
            .into_iter()
            .find(|(s, _)| JsObject::equals(s, &storage))
            .map(|(_, store)| store)
            .unwrap_or_default())
    }),
    ("enterWith", 1, |this, args, cx| {
        let storage = this
            .as_object()
            .ok_or_else(|| crate::native::type_error("not an AsyncLocalStorage"))?;
        let snapshot = with_store(cx, &storage, Some(arg(args, 0)));
        *stores(cx).active.borrow_mut() = snapshot;
        Ok(JsValue::undefined())
    }),
    ("disable", 0, |this, _, cx| {
        if let Some(storage) = this.as_object() {
            let snapshot = with_store(cx, &storage, None);
            *stores(cx).active.borrow_mut() = snapshot;
        }
        Ok(JsValue::undefined())
    }),
];

/// `AsyncLocalStorage.snapshot()`: a function that runs what it is given with the stores of now.
fn snapshot(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pairs = snapshot_value(current(context), context);
    Ok(closure(
        context,
        "runInAsyncScope",
        1,
        |_, args, pairs: &HeapVal, cx| {
            let snapshot = snapshot_of(&pairs.to_js_value(), cx)?;
            within(cx, snapshot, |cx| call_rest(cx, args, 0))
        },
        HeapVal::from_js_value(pairs),
    )
    .into())
}

/// `bind(fn)`: `fn`, made to run with the stores of now.
fn bound(context: &mut Context, f: JsValue, this: JsValue) -> JsValue {
    let pairs = snapshot_value(current(context), context);
    closure(
        context,
        "bound",
        0,
        |call_this, args, (f, this, pairs): &(HeapVal, HeapVal, HeapVal), cx| {
            let snapshot = snapshot_of(&pairs.to_js_value(), cx)?;
            let this = if this.is_undefined() {
                call_this.clone()
            } else {
                this.to_js_value()
            };
            within(cx, snapshot, |cx| {
                crate::call(cx, &f.to_js_value(), &this, args)
            })
        },
        (
            HeapVal::from_js_value(f),
            HeapVal::from_js_value(this),
            HeapVal::from_js_value(pairs),
        ),
    )
    .into()
}

// ─── async_hooks engine ─────────────────────────────────────────────────────────────────────
struct AsyncHookEntry {
    id: u32,
    enabled: bool,
    init: Option<JsValue>,
    before: Option<JsValue>,
    after: Option<JsValue>,
    destroy: Option<JsValue>,
}
struct AsyncHooksState {
    next_async_id: Cell<u64>,
    next_hook_id: Cell<u32>,
    hooks: RefCell<Vec<AsyncHookEntry>>,
    exec_stack: RefCell<Vec<(u64, u64, JsObject)>>,
    root_resource: JsObject,
    pending_destroys: RefCell<VecDeque<u64>>,
    in_hook: Cell<bool>,
}

fn async_hooks_state(context: &mut Context) -> Rc<AsyncHooksState> {
    if let Some(st) = context.get_data::<Rc<AsyncHooksState>>() {
        return st.clone();
    }
    let root_resource = object(context);
    let st = Rc::new(AsyncHooksState {
        next_async_id: Cell::new(2),
        next_hook_id: Cell::new(1),
        hooks: RefCell::new(Vec::new()),
        exec_stack: RefCell::new(Vec::new()),
        root_resource,
        pending_destroys: RefCell::new(VecDeque::new()),
        in_hook: Cell::new(false),
    });
    context.insert_data(st.clone());
    st
}

fn alloc_async_id(context: &mut Context) -> u64 {
    let st = async_hooks_state(context);
    let id = st.next_async_id.get();
    st.next_async_id.set(id + 1);
    id
}

pub(crate) fn execution_async_id(context: &Context) -> u64 {
    context
        .get_data::<Rc<AsyncHooksState>>()
        .and_then(|st| st.exec_stack.borrow().last().map(|(id, _, _)| *id))
        .unwrap_or(1)
}

fn current_trigger_async_id(context: &Context) -> u64 {
    context
        .get_data::<Rc<AsyncHooksState>>()
        .and_then(|st| {
            st.exec_stack
                .borrow()
                .last()
                .map(|(_, trigger, _)| *trigger)
        })
        .unwrap_or(0)
}

/// Allocates a new async id, fires every enabled `init` hook synchronously, and returns the id.
pub(crate) fn emit_init(
    context: &mut Context,
    resource: &JsObject,
    kind: &str,
    explicit_trigger: Option<u64>,
) -> u64 {
    let id = alloc_async_id(context);
    let trigger = explicit_trigger.unwrap_or_else(|| execution_async_id(context));
    let st = async_hooks_state(context);
    if st.in_hook.get() {
        return id;
    }
    let cbs: Vec<JsValue> = st
        .hooks
        .borrow()
        .iter()
        .filter(|h| h.enabled)
        .filter_map(|h| h.init.clone())
        .collect();
    if cbs.is_empty() {
        return id;
    }
    let prev = st.in_hook.replace(true);
    let kind_val = js_text(kind);
    let res_val: JsValue = resource.clone().into();
    for cb in cbs {
        if let Err(err) = crate::call(
            context,
            &cb,
            &JsValue::undefined(),
            &[
                (id as f64).into(),
                kind_val.clone(),
                (trigger as f64).into(),
                res_val.clone(),
            ],
        ) {
            crate::report(context, &err);
        }
    }
    st.in_hook.set(prev);
    id
}

/// Pushes `(async_id, trigger, resource)` onto the execution stack and fires enabled `before` hooks.
pub(crate) fn emit_before(context: &mut Context, async_id: u64, resource: &JsObject) {
    let trigger = execution_async_id(context);
    let st = async_hooks_state(context);
    st.exec_stack
        .borrow_mut()
        .push((async_id, trigger, resource.clone()));
    if st.in_hook.get() {
        return;
    }
    let cbs: Vec<JsValue> = st
        .hooks
        .borrow()
        .iter()
        .filter(|h| h.enabled)
        .filter_map(|h| h.before.clone())
        .collect();
    if cbs.is_empty() {
        return;
    }
    let prev = st.in_hook.replace(true);
    for cb in cbs {
        if let Err(err) = crate::call(
            context,
            &cb,
            &JsValue::undefined(),
            &[(async_id as f64).into()],
        ) {
            crate::report(context, &err);
        }
    }
    st.in_hook.set(prev);
}

/// Fires enabled `after` hooks and pops the execution stack frame pushed by [`emit_before`].
pub(crate) fn emit_after(context: &mut Context, async_id: u64) {
    let st = async_hooks_state(context);
    if !st.in_hook.get() {
        let cbs: Vec<JsValue> = st
            .hooks
            .borrow()
            .iter()
            .filter(|h| h.enabled)
            .filter_map(|h| h.after.clone())
            .collect();
        if !cbs.is_empty() {
            let prev = st.in_hook.replace(true);
            for cb in cbs {
                if let Err(err) = crate::call(
                    context,
                    &cb,
                    &JsValue::undefined(),
                    &[(async_id as f64).into()],
                ) {
                    crate::report(context, &err);
                }
            }
            st.in_hook.set(prev);
        }
    }
    let mut stack = st.exec_stack.borrow_mut();
    if let Some(pos) = stack.iter().rposition(|(id, _, _)| *id == async_id) {
        stack.truncate(pos);
    }
}

/// Queues `async_id` for asynchronous `destroy` hook delivery (safe to call from finalizers).
pub(crate) fn schedule_destroy(context: &mut Context, async_id: u64) {
    if async_id == 0 {
        return;
    }
    let st = async_hooks_state(context);
    st.pending_destroys.borrow_mut().push_back(async_id);
    crate::shared(context).wake.wake();
}

/// Delivers all queued `destroy` hook notifications. Returns `true` if any were processed.
pub(crate) fn drain_destroys(context: &mut Context) -> bool {
    let Some(st) = context.get_data::<Rc<AsyncHooksState>>().cloned() else {
        return false;
    };
    let ids: Vec<u64> = st.pending_destroys.borrow_mut().drain(..).collect();
    if ids.is_empty() || st.in_hook.get() {
        return false;
    }
    let cbs: Vec<JsValue> = st
        .hooks
        .borrow()
        .iter()
        .filter(|h| h.enabled)
        .filter_map(|h| h.destroy.clone())
        .collect();
    if cbs.is_empty() {
        return false;
    }
    let prev = st.in_hook.replace(true);
    for id in ids {
        for cb in &cbs {
            if let Err(err) = crate::call(context, cb, &JsValue::undefined(), &[(id as f64).into()])
            {
                crate::report(context, &err);
            }
        }
    }
    st.in_hook.set(prev);
    true
}

// ─── AsyncResource ──────────────────────────────────────────────────────────────────────────

fn resource_snapshot(this: &JsValue, context: &mut Context) -> JsResult<Vec<(JsObject, JsValue)>> {
    let pairs = get(this, "__stores", context)?;
    snapshot_of(&pairs, context)
}

const RESOURCE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("runInAsyncScope", 2, |this, args, cx| {
        let snapshot = resource_snapshot(this, cx)?;
        let f = arg(args, 0);
        let call_this = arg(args, 1);
        let rest: Vec<JsValue> = args.iter().skip(2).cloned().collect();
        let async_id = get(this, "__asyncId", cx)
            .ok()
            .and_then(|v| v.as_number())
            .map_or(0, |n| n as u64);
        let res_obj = this.as_object();
        if let Some(ref obj) = res_obj
            && async_id > 0
        {
            emit_before(cx, async_id, obj);
        }
        let result = within(cx, snapshot, |cx| crate::call(cx, &f, &call_this, &rest));
        if res_obj.is_some() && async_id > 0 {
            emit_after(cx, async_id);
        }
        result
    }),
    ("bind", 2, |this, args, cx| {
        let snapshot = resource_snapshot(this, cx)?;
        let f = arg(args, 0);
        within(cx, snapshot, |cx| Ok(bound(cx, f, arg(args, 1))))
    }),
    ("emitDestroy", 0, |this, _, cx| {
        if let Ok(val) = get(this, "__asyncId", cx)
            && let Some(id) = val.as_number()
        {
            schedule_destroy(cx, id as u64);
        }
        Ok(this.clone())
    }),
    ("asyncId", 0, |this, _, cx| get(this, "__asyncId", cx)),
    ("triggerAsyncId", 0, |this, _, cx| {
        get(this, "__triggerId", cx)
    }),
];

fn set_hook_enabled(this: &JsValue, enabled: bool, cx: &mut Context) -> JsResult<JsValue> {
    if let Ok(id_val) = get(this, "__hookId", cx)
        && let Some(id) = id_val.as_number()
    {
        let st = async_hooks_state(cx);
        let mut list = st.hooks.borrow_mut();
        if let Some(entry) = list.iter_mut().find(|h| h.id == id as u32) {
            entry.enabled = enabled;
        }
    }
    Ok(this.clone())
}

const ASYNC_HOOKS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("executionAsyncId", 0, |_, _, cx| {
        Ok((execution_async_id(cx) as f64).into())
    }),
    ("triggerAsyncId", 0, |_, _, cx| {
        Ok((current_trigger_async_id(cx) as f64).into())
    }),
    ("executionAsyncResource", 0, |_, _, cx| {
        let st = async_hooks_state(cx);
        let res = st
            .exec_stack
            .borrow()
            .last()
            .map(|(_, _, r)| r.clone())
            .unwrap_or_else(|| st.root_resource.clone());
        Ok(res.into())
    }),
    ("createHook", 1, |_, args, cx| {
        let callbacks = arg(args, 0);
        let take_cb = |name: &str, cx: &mut Context| -> JsResult<Option<JsValue>> {
            if !callbacks.is_object() {
                return Ok(None);
            }
            let v = get(&callbacks, name, cx)?;
            if v.is_undefined() {
                return Ok(None);
            }
            if !v.is_callable() {
                return Err(coded_error(
                    cx,
                    &format!("The \"{name}\" argument must be of type function"),
                    "ERR_INVALID_ARG_TYPE",
                ));
            }
            Ok(Some(v))
        };
        let init = take_cb("init", cx)?;
        let before = take_cb("before", cx)?;
        let after = take_cb("after", cx)?;
        let destroy = take_cb("destroy", cx)?;
        let st = async_hooks_state(cx);
        let id = st.next_hook_id.get();
        st.next_hook_id.set(id + 1);
        st.hooks.borrow_mut().push(AsyncHookEntry {
            id,
            enabled: false,
            init,
            before,
            after,
            destroy,
        });
        let hook = object(cx);
        hidden(&hook, js_string!("__hookId"), id, cx)?;
        exports(
            cx,
            &hook,
            &[
                ("enable", 0, |this, _, cx| set_hook_enabled(this, true, cx)),
                ("disable", 0, |this, _, cx| {
                    set_hook_enabled(this, false, cx)
                }),
            ],
        )?;
        Ok(hook.into())
    }),
];

pub(crate) fn async_hooks_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    exports(context, &module, ASYNC_HOOKS)?;
    let (storage, _) = class(
        context,
        ClassSpec {
            name: "AsyncLocalStorage",
            init: |this, args, cx| {
                let name = get(&arg(args, 0), "name", cx)?;
                this.set(
                    js_string!("name"),
                    if name.is_undefined() {
                        js_text("")
                    } else {
                        name
                    },
                    false,
                    cx,
                )?;
                Ok(())
            },
            methods: STORAGE_METHODS,
            statics: &[
                ("snapshot", 0, snapshot),
                ("bind", 1, |_, args, cx| {
                    Ok(bound(cx, arg(args, 0), JsValue::undefined()))
                }),
            ],
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("AsyncLocalStorage"), storage, false, context)?;
    let (resource, _) = class(
        context,
        ClassSpec {
            name: "AsyncResource",
            length: 1,
            init: |this, args, cx| {
                let kind = arg(args, 0);
                if !kind.is_string() {
                    return Err(coded_error(
                        cx,
                        "The \"type\" argument must be of type string",
                        "ERR_INVALID_ARG_TYPE",
                    ));
                }
                let kind_str = kind.to_string(cx)?.to_std_string_escaped();
                hidden(this, js_string!("__type"), kind, cx)?;
                let pairs = snapshot_value(current(cx), cx);
                hidden(this, js_string!("__stores"), pairs, cx)?;
                let trigger_opt = get(&arg(args, 1), "triggerAsyncId", cx)?;
                let explicit_trigger = trigger_opt.as_number().map(|n| n as u64);
                let trigger_val = explicit_trigger.unwrap_or_else(|| execution_async_id(cx));
                let id = emit_init(cx, this, &kind_str, explicit_trigger);
                hidden(this, js_string!("__asyncId"), id as f64, cx)?;
                hidden(this, js_string!("__triggerId"), trigger_val as f64, cx)?;
                Ok(())
            },
            methods: RESOURCE_METHODS,
            statics: &[("bind", 3, |_, args, cx| {
                Ok(bound(cx, arg(args, 0), arg(args, 2)))
            })],
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("AsyncResource"), resource, false, context)?;
    let providers = object(context);
    module.set(js_string!("asyncWrapProviders"), providers, false, context)?;
    Ok(module.into())
}

// ─── diagnostics_channel ────────────────────────────────────────────────────────────────────

/// The realm's channels, by name, so `channel(name)` answers the same one each time.
struct Channels(JsObject);

fn channel(context: &mut Context, name: &JsValue) -> JsResult<JsValue> {
    let registry = match context.get_data::<Channels>() {
        Some(channels) => channels.0.clone(),
        None => {
            let registry = JsObject::with_null_proto_in(context.heap_mut());
            context.insert_data(Channels(registry.clone()));
            registry
        }
    };
    let key = name.to_property_key(context)?;
    let existing = registry.get(key.clone(), context)?;
    if existing.is_object() {
        return Ok(existing);
    }
    let module = crate::modules::node_module(context, "diagnostics_channel")?;
    let class = get(&module, "Channel", context)?;
    let class = class
        .as_object()
        .ok_or_else(|| crate::native::type_error("Channel is not a class"))?;
    let made: JsValue = class
        .construct(std::slice::from_ref(name), None, context)?
        .into();
    registry.set(key, made.clone(), false, context)?;
    Ok(made)
}

fn subscribers(this: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    list_of(&get(this, "__subscribers", context)?, context)
}

fn set_subscribers(this: &JsValue, list: Vec<JsValue>, context: &mut Context) -> JsResult<()> {
    if let Some(channel) = this.as_object() {
        let list = array(context, list);
        hidden(&channel, js_string!("__subscribers"), list, context)?;
    }
    Ok(())
}

const CHANNEL_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("subscribe", 1, |this, args, cx| {
        let mut list = subscribers(this, cx)?;
        list.push(arg(args, 0));
        set_subscribers(this, list, cx)?;
        Ok(JsValue::undefined())
    }),
    ("unsubscribe", 1, |this, args, cx| {
        let mut list = subscribers(this, cx)?;
        let target = arg(args, 0);
        let Some(at) = list.iter().position(|s| *s == target) else {
            return Ok(false.into());
        };
        list.remove(at);
        set_subscribers(this, list, cx)?;
        Ok(true.into())
    }),
    ("publish", 1, |this, args, cx| {
        let name = get(this, "name", cx)?;
        for subscriber in subscribers(this, cx)? {
            // A subscriber that throws does not stop the others; Node reports it the same way.
            if let Err(error) = crate::call(
                cx,
                &subscriber,
                &JsValue::undefined(),
                &[arg(args, 0), name.clone()],
            ) {
                crate::report(cx, &error);
            }
        }
        Ok(JsValue::undefined())
    }),
    ("bindStore", 2, |_, _, _| Ok(JsValue::undefined())),
    ("unbindStore", 1, |_, _, _| Ok(false.into())),
    ("runStores", 3, |_, args, cx| {
        let f = arg(args, 1);
        let rest: Vec<JsValue> = args.iter().skip(3).cloned().collect();
        crate::call(cx, &f, &arg(args, 2), &rest)
    }),
];

const CHANNEL_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[(
    "hasSubscribers",
    |this, _, cx| Ok((!subscribers(this, cx)?.is_empty()).into()),
    None,
)];

const TRACING_EVENTS: [&str; 5] = ["start", "end", "asyncStart", "asyncEnd", "error"];

/// Publishes `message` on the tracing channel's `event` channel.
fn trace(this: &JsValue, event: &str, message: &JsValue, context: &mut Context) -> JsResult<()> {
    let channel = get(this, event, context)?;
    crate::native::invoke(&channel, "publish", std::slice::from_ref(message), context)?;
    Ok(())
}

const TRACING_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("subscribe", 1, |this, args, cx| {
        let handlers = arg(args, 0);
        for event in TRACING_EVENTS {
            let handler = get(&handlers, event, cx)?;
            if handler.is_callable() {
                let channel = get(this, event, cx)?;
                crate::native::invoke(&channel, "subscribe", &[handler], cx)?;
            }
        }
        Ok(JsValue::undefined())
    }),
    ("unsubscribe", 1, |this, args, cx| {
        let handlers = arg(args, 0);
        let mut all = true;
        for event in TRACING_EVENTS {
            let handler = get(&handlers, event, cx)?;
            if handler.is_callable() {
                let channel = get(this, event, cx)?;
                all &= crate::native::invoke(&channel, "unsubscribe", &[handler], cx)?.to_boolean();
            }
        }
        Ok(all.into())
    }),
    ("traceSync", 3, |this, args, cx| {
        let message = arg(args, 1);
        trace(this, "start", &message, cx)?;
        let rest: Vec<JsValue> = args.iter().skip(3).cloned().collect();
        let outcome = crate::call(cx, &arg(args, 0), &arg(args, 2), &rest);
        match outcome {
            Ok(value) => {
                if let Some(m) = message.as_object() {
                    m.set(js_string!("result"), value.clone(), false, cx)?;
                }
                trace(this, "end", &message, cx)?;
                Ok(value)
            }
            Err(error) => {
                if let Some(m) = message.as_object() {
                    let e = error.clone().into_opaque(cx)?;
                    m.set(js_string!("error"), e, false, cx)?;
                }
                trace(this, "error", &message, cx)?;
                trace(this, "end", &message, cx)?;
                Err(error)
            }
        }
    }),
    ("tracePromise", 3, |this, args, cx| {
        let message = arg(args, 1);
        trace(this, "start", &message, cx)?;
        let rest: Vec<JsValue> = args.iter().skip(3).cloned().collect();
        let outcome = crate::call(cx, &arg(args, 0), &arg(args, 2), &rest);
        trace(this, "end", &message, cx)?;
        outcome
    }),
    ("traceCallback", 4, |this, args, cx| {
        let message = arg(args, 2);
        trace(this, "start", &message, cx)?;
        let rest: Vec<JsValue> = args.iter().skip(4).cloned().collect();
        let outcome = crate::call(cx, &arg(args, 0), &arg(args, 3), &rest);
        trace(this, "end", &message, cx)?;
        outcome
    }),
];

const TRACING_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[(
    "hasSubscribers",
    |this, _, cx| {
        for event in TRACING_EVENTS {
            let channel = get(this, event, cx)?;
            if get(&channel, "hasSubscribers", cx)?.to_boolean() {
                return Ok(true.into());
            }
        }
        Ok(false.into())
    },
    None,
)];

const DIAGNOSTICS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("channel", 1, |_, args, cx| channel(cx, &arg(args, 0))),
    ("hasSubscribers", 1, |_, args, cx| {
        let channel = channel(cx, &arg(args, 0))?;
        get(&channel, "hasSubscribers", cx)
    }),
    ("subscribe", 2, |_, args, cx| {
        let channel = channel(cx, &arg(args, 0))?;
        crate::native::invoke(&channel, "subscribe", &[arg(args, 1)], cx)
    }),
    ("unsubscribe", 2, |_, args, cx| {
        let channel = channel(cx, &arg(args, 0))?;
        crate::native::invoke(&channel, "unsubscribe", &[arg(args, 1)], cx)
    }),
    ("tracingChannel", 1, |_, args, cx| {
        let given = arg(args, 0);
        let module = crate::modules::node_module(cx, "diagnostics_channel")?;
        let prototype = get(&get(&module, "TracingChannel", cx)?, "prototype", cx)?;
        let tracing = object(cx);
        tracing.set_prototype_in(prototype.as_object(), cx.heap_mut());
        for event in TRACING_EVENTS {
            let channel = if given.is_string() {
                let name = format!("tracing:{}:{event}", crate::print(&given));
                channel(cx, &js_text(&name))?
            } else {
                get(&given, event, cx)?
            };
            tracing.set(JsString::from(event), channel, false, cx)?;
        }
        Ok(tracing.into())
    }),
];

pub(crate) fn diagnostics_channel_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    exports(context, &module, DIAGNOSTICS)?;
    let (channel_class, _) = class(
        context,
        ClassSpec {
            name: "Channel",
            length: 1,
            init: |this, args, cx| {
                this.set(js_string!("name"), arg(args, 0), false, cx)?;
                let list = array(cx, Vec::new());
                hidden(this, js_string!("__subscribers"), list, cx)?;
                Ok(())
            },
            methods: CHANNEL_METHODS,
            accessors: CHANNEL_ACCESSORS,
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Channel"), channel_class, false, context)?;
    let (tracing, _) = class(
        context,
        ClassSpec {
            name: "TracingChannel",
            methods: TRACING_METHODS,
            accessors: TRACING_ACCESSORS,
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("TracingChannel"), tracing, false, context)?;
    Ok(module.into())
}

// ─── perf_hooks ─────────────────────────────────────────────────────────────────────────────

/// A histogram that records nothing it is not handed: `monitorEventLoopDelay` and
/// `createHistogram`'s, with the numbers of an empty one.
fn histogram(context: &mut Context) -> JsResult<JsValue> {
    let h = object(context);
    for (key, value) in [
        ("min", 9_223_372_036_854_776_000.),
        ("max", 0.),
        ("mean", f64::NAN),
        ("stddev", f64::NAN),
        ("exceeds", 0.),
        ("count", 0.),
    ] {
        h.set(JsString::from(key), value, false, context)?;
    }
    let percentiles = crate::native::construct_global(context, "Map", &[])?;
    h.set(js_string!("percentiles"), percentiles, false, context)?;
    exports(
        context,
        &h,
        &[
            ("enable", 0, |_, _, _| Ok(true.into())),
            ("disable", 0, |_, _, _| Ok(true.into())),
            ("reset", 0, |_, _, _| Ok(JsValue::undefined())),
            ("percentile", 1, |_, _, _| Ok(0.into())),
            ("record", 1, |this, args, cx| {
                let value = arg(args, 0).to_number(cx)?;
                if let Some(h) = this.as_object() {
                    let count = h.get(js_string!("count"), cx)?.to_number(cx)?;
                    let min = h.get(js_string!("min"), cx)?.to_number(cx)?;
                    let max = h.get(js_string!("max"), cx)?.to_number(cx)?;
                    let mean = h.get(js_string!("mean"), cx)?.to_number(cx)?;
                    let mean = if count == 0. {
                        value
                    } else {
                        (mean * count + value) / (count + 1.)
                    };
                    h.set(js_string!("count"), count + 1., false, cx)?;
                    h.set(js_string!("min"), min.min(value), false, cx)?;
                    h.set(js_string!("max"), max.max(value), false, cx)?;
                    h.set(js_string!("mean"), mean, false, cx)?;
                }
                Ok(JsValue::undefined())
            }),
            ("recordDelta", 0, |_, _, _| Ok(JsValue::undefined())),
        ],
    )?;
    Ok(h.into())
}

pub(crate) fn perf_hooks_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    let performance = crate::native::global(context, "performance")?;
    module.set(js_string!("performance"), performance, false, context)?;
    let (observer, _) = class(
        context,
        ClassSpec {
            name: "PerformanceObserver",
            length: 1,
            init: |this, args, cx| {
                hidden(this, js_string!("__callback"), arg(args, 0), cx)?;
                Ok(())
            },
            methods: &[
                ("observe", 1, |_, _, _| Ok(JsValue::undefined())),
                ("disconnect", 0, |_, _, _| Ok(JsValue::undefined())),
                ("takeRecords", 0, |_, _, cx| Ok(array(cx, Vec::new()))),
            ],
            ..ClassSpec::default()
        },
    )?;
    let types = array(
        context,
        ["mark", "measure", "function", "gc", "http", "resource"]
            .iter()
            .map(|t| js_text(t))
            .collect(),
    );
    observer.set(js_string!("supportedEntryTypes"), types, false, context)?;
    module.set(js_string!("PerformanceObserver"), observer, false, context)?;
    for name in [
        "PerformanceEntry",
        "PerformanceMark",
        "PerformanceMeasure",
        "PerformanceObserverEntryList",
        "PerformanceResourceTiming",
    ] {
        let (class, _) = class(
            context,
            ClassSpec {
                name,
                init: |this, args, cx| {
                    this.set(js_string!("name"), arg(args, 0), false, cx)?;
                    this.set(js_string!("entryType"), js_text("mark"), false, cx)?;
                    this.set(js_string!("startTime"), crate::now(cx), false, cx)?;
                    this.set(js_string!("duration"), 0, false, cx)?;
                    Ok(())
                },
                ..ClassSpec::default()
            },
        )?;
        module.set(JsString::from(name), class, false, context)?;
    }
    exports(
        context,
        &module,
        &[
            ("monitorEventLoopDelay", 1, |_, _, cx| histogram(cx)),
            ("createHistogram", 1, |_, _, cx| histogram(cx)),
        ],
    )?;
    let constants = crate::os::constants_object(
        context,
        &[
            ("NODE_PERFORMANCE_GC_MAJOR", 4),
            ("NODE_PERFORMANCE_GC_MINOR", 1),
            ("NODE_PERFORMANCE_GC_INCREMENTAL", 8),
            ("NODE_PERFORMANCE_GC_WEAKCB", 16),
            ("NODE_PERFORMANCE_GC_FLAGS_FORCED", 4),
        ],
    )?;
    module.set(js_string!("constants"), constants, false, context)?;
    Ok(module.into())
}

// ─── inspector, trace_events ────────────────────────────────────────────────────────────────

pub(crate) fn inspector_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    exports(
        context,
        &module,
        &[
            ("open", 3, |_, _, cx| {
                let disposable = object(cx);
                Ok(disposable.into())
            }),
            ("close", 0, |_, _, _| Ok(JsValue::undefined())),
            ("url", 0, |_, _, _| Ok(JsValue::undefined())),
            ("waitForDebugger", 0, |_, _, cx| {
                Err(coded_error(
                    cx,
                    "Inspector is not active",
                    "ERR_INSPECTOR_NOT_ACTIVE",
                ))
            }),
        ],
    )?;
    let console = crate::native::global(context, "console")?;
    module.set(js_string!("console"), console, false, context)?;
    let emitter = crate::modules::node_module(context, "events")?;
    let emitter = emitter.as_object();
    let (session, _) = class(
        context,
        ClassSpec {
            name: "Session",
            parent: emitter.as_ref(),
            init: |this, _, cx| {
                let events = object(cx);
                this.set(js_string!("_events"), events, false, cx)?;
                Ok(())
            },
            methods: &[
                ("connect", 0, |_, _, _| Ok(JsValue::undefined())),
                ("connectToMainThread", 0, |_, _, _| Ok(JsValue::undefined())),
                ("disconnect", 0, |_, _, _| Ok(JsValue::undefined())),
                ("post", 3, |_, args, cx| {
                    let error = crate::native::coded_error_value(
                        cx,
                        "The inspector is not available in this runtime",
                        "ERR_INSPECTOR_NOT_AVAILABLE",
                    );
                    match args.iter().find(|a| a.is_callable()) {
                        Some(callback) => {
                            crate::microtask(cx, callback.clone(), vec![error]);
                            Ok(JsValue::undefined())
                        }
                        None => Err(boa_engine::JsError::from_opaque(error)),
                    }
                }),
            ],
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Session"), session, false, context)?;
    let network = object(context);
    for name in [
        "requestWillBeSent",
        "responseReceived",
        "loadingFinished",
        "loadingFailed",
    ] {
        let f = function(context, name, 1, |_, _, _| Ok(JsValue::undefined()));
        network.set(JsString::from(name), f, false, context)?;
    }
    module.set(js_string!("Network"), network, false, context)?;
    Ok(module.into())
}

pub(crate) fn trace_events_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    exports(
        context,
        &module,
        &[
            ("createTracing", 1, |_, args, cx| {
                let tracing = object(cx);
                let categories = get(&arg(args, 0), "categories", cx)?;
                let categories = list_of(&categories, cx)?
                    .iter()
                    .map(crate::print)
                    .collect::<Vec<_>>()
                    .join(",");
                tracing.set(js_string!("categories"), js_text(&categories), false, cx)?;
                tracing.set(js_string!("enabled"), false, false, cx)?;
                exports(
                    cx,
                    &tracing,
                    &[
                        ("enable", 0, |this, _, cx| {
                            if let Some(t) = this.as_object() {
                                t.set(js_string!("enabled"), true, false, cx)?;
                            }
                            Ok(JsValue::undefined())
                        }),
                        ("disable", 0, |this, _, cx| {
                            if let Some(t) = this.as_object() {
                                t.set(js_string!("enabled"), false, false, cx)?;
                            }
                            Ok(JsValue::undefined())
                        }),
                    ],
                )?;
                Ok(tracing.into())
            }),
            (
                "getEnabledCategories",
                0,
                |_, _, _| Ok(JsValue::undefined()),
            ),
        ],
    )?;
    Ok(module.into())
}
