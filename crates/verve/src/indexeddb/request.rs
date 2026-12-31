//! IndexedDB event dispatch, `IDBRequest` / `IDBOpenDBRequest`, and transaction lifecycle.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
    object::{FunctionObjectBuilder, builtins::JsArray},
};

use super::storage::{Mode, apply_undo};
use super::{dom_exception, idb, with_proto};
use crate::native::{arg, arg_text, hidden, js_text, list_from, object};

// ─── Events ─────────────────────────────────────────────────────────────────────────────────

/// An event target's listeners and `on…` handler hear `kind`. Answers whether a listener
/// called `preventDefault`.
pub(super) fn fire(
    target: &JsObject,
    kind: &str,
    extra: &[(&str, JsValue)],
    context: &mut Context,
) -> bool {
    let event = if matches!(kind, "upgradeneeded" | "versionchange")
        && let Ok(ev) = crate::dom_events::new_event(context, kind)
    {
        if let Some(proto) = context
            .global_object()
            .get(js_string!("IDBVersionChangeEvent"), context)
            .ok()
            .and_then(|c| c.as_object())
            .and_then(|c| c.get(js_string!("prototype"), context).ok())
            .and_then(|p| p.as_object())
        {
            ev.set_prototype_in(Some(proto), context.heap_mut());
        }
        ev
    } else {
        object(context)
    };
    let _ = event.set(js_string!("type"), js_text(kind), false, context);
    if crate::dom_events::is_event(&event) {
        // A real `IDBVersionChangeEvent`: its targets are accessors, which writes do not reach.
        let _ = crate::dom_events::set_targets(&event.clone().into(), &target.clone().into());
    } else {
        let _ = event.set(js_string!("target"), target.clone(), false, context);
        let _ = event.set(js_string!("currentTarget"), target.clone(), false, context);
    }
    for (key, value) in extra {
        let _ = event.set(JsString::from(*key), value.clone(), false, context);
    }
    let _ = hidden(&event, js_string!("__prevented"), false, context);
    let realm = context.realm().clone();
    let prevent = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|this, _, cx| {
            if let Some(event) = this.as_object() {
                event.set(js_string!("__prevented"), true, false, cx)?;
                event.set(js_string!("defaultPrevented"), true, false, cx)?;
            }
            Ok(JsValue::undefined())
        }),
    )
    .build_in(context.heap_mut());
    let _ = event.set(js_string!("preventDefault"), prevent, false, context);
    let stop = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined())),
    )
    .build_in(context.heap_mut());
    let _ = event.set(js_string!("stopPropagation"), stop, false, context);
    let mut handlers = Vec::new();
    if let Ok(handler) = target.get(JsString::from(format!("on{kind}")), context)
        && handler.is_callable()
    {
        handlers.push(handler);
    }
    if let Ok(listeners) = target.get(js_string!("__listeners"), context)
        && let Some(listeners) = listeners.as_object()
        && let Ok(list) = listeners.get(JsString::from(kind), context)
        && let Ok(list) = list_from(&list, context)
    {
        handlers.extend(list);
    }
    for handler in handlers {
        if let Err(error) = crate::call(
            context,
            &handler,
            &target.clone().into(),
            &[event.clone().into()],
        ) {
            crate::report(context, &error);
        }
    }
    event
        .get(js_string!("__prevented"), context)
        .is_ok_and(|p| p.to_boolean())
}

pub(super) const TARGET_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("addEventListener", 2, |this, args, cx| {
        let Some(target) = this.as_object() else {
            return Ok(JsValue::undefined());
        };
        let kind = arg_text(args, 0, cx)?;
        let listener = arg(args, 1);
        if !listener.is_callable() {
            return Ok(JsValue::undefined());
        }
        let mut table = target.get(js_string!("__listeners"), cx)?;
        if !table.is_object() {
            table = object(cx).into();
            hidden(&target, js_string!("__listeners"), table.clone(), cx)?;
        }
        let table = table.as_object().expect("an object");
        let mut list = table.get(JsString::from(kind.as_str()), cx)?;
        if !list.is_object() {
            list = JsArray::new(cx)?.into();
            table.set(JsString::from(kind.as_str()), list.clone(), false, cx)?;
        }
        JsArray::from_object(list.as_object().expect("an array"))?.push(listener, cx)?;
        Ok(JsValue::undefined())
    }),
    ("removeEventListener", 2, |this, args, cx| {
        let Some(target) = this.as_object() else {
            return Ok(JsValue::undefined());
        };
        let kind = arg_text(args, 0, cx)?;
        let listener = arg(args, 1);
        let table = target.get(js_string!("__listeners"), cx)?;
        if let Some(table) = table.as_object() {
            let list = table.get(JsString::from(kind.as_str()), cx)?;
            let kept: Vec<JsValue> = list_from(&list, cx)?
                .into_iter()
                .filter(|l| *l != listener)
                .collect();
            let fresh = JsArray::from_iter(kept, cx);
            table.set(JsString::from(kind.as_str()), fresh, false, cx)?;
        }
        Ok(JsValue::undefined())
    }),
];

/// Runs `f` as a task of its own, after the script that asked and its microtasks.
pub(super) fn task(context: &mut Context, f: NativeFunction) -> JsResult<()> {
    let realm = context.realm().clone();
    let function = FunctionObjectBuilder::new(&realm, f).build_in(context.heap_mut());
    let set_timeout = context
        .global_object()
        .get(js_string!("setTimeout"), context)?;
    crate::call(
        context,
        &set_timeout,
        &JsValue::undefined(),
        &[function.into(), 0.into()],
    )?;
    Ok(())
}

// ─── Requests and transaction state machine ─────────────────────────────────────────────────

pub(super) fn new_request(
    context: &mut Context,
    source: JsValue,
    tx: Option<u32>,
    class: &str,
) -> JsResult<JsObject> {
    let request = with_proto(context, class);
    request.set(js_string!("result"), JsValue::undefined(), false, context)?;
    request.set(js_string!("error"), JsValue::null(), false, context)?;
    request.set(
        js_string!("readyState"),
        js_string!("pending"),
        false,
        context,
    )?;
    request.set(js_string!("source"), source, false, context)?;
    let tx_object = tx
        .and_then(|id| {
            idb(context)
                .idb
                .borrow()
                .transactions
                .get(&id)
                .map(|t| t.object.clone())
        })
        .map_or(JsValue::null(), JsValue::from);
    request.set(js_string!("transaction"), tx_object, false, context)?;
    for handler in ["onsuccess", "onerror"] {
        request.set(JsString::from(handler), JsValue::null(), false, context)?;
    }
    if let Some(id) = tx
        && let Some(t) = idb(context).idb.borrow_mut().transactions.get_mut(&id)
    {
        t.pending += 1;
    }
    Ok(request)
}

/// The request's answer heard as a task: `success` with `result`, or `error`. The
/// transaction it belongs to is then looked at to see whether it is done.
pub(super) fn answer(
    context: &mut Context,
    request: &JsObject,
    tx: Option<u32>,
    outcome: Result<JsValue, (String, String)>,
) -> JsResult<()> {
    let captures = (
        HeapObj::from(request.clone()),
        tx.map_or(-1., f64::from),
        match outcome {
            Ok(value) => (true, HeapVal::from(value), String::new(), String::new()),
            Err((name, message)) => (false, HeapVal::from(JsValue::undefined()), name, message),
        },
    );
    task(
        context,
        NativeFunction::from_copy_closure_with_captures(
            |_,
             _,
             (request, tx, (ok, value, name, message)): &(
                HeapObj,
                f64,
                (bool, HeapVal, String, String),
            ),
             cx| {
                let request = &request.to_js_object();
                let tx = (*tx >= 0.).then_some(*tx as u32);
                request.set(js_string!("readyState"), js_string!("done"), false, cx)?;
                if *ok {
                    request.set(js_string!("result"), value.to_js_value(), false, cx)?;
                    fire(request, "success", &[], cx);
                } else {
                    let error = dom_exception(cx, name, message);
                    request.set(js_string!("error"), error.clone(), false, cx)?;
                    let prevented = fire(request, "error", &[], cx);
                    if let Some(tx) = tx {
                        let tx_object = idb(cx)
                            .idb
                            .borrow()
                            .transactions
                            .get(&tx)
                            .map(|t| t.object.clone());
                        if let Some(tx_object) = tx_object {
                            tx_object.set(js_string!("error"), error, false, cx)?;
                            let prevented_too = fire(&tx_object, "error", &[], cx);
                            if !prevented && !prevented_too {
                                abort(cx, tx)?;
                            }
                        }
                    }
                }
                if let Some(tx) = tx {
                    if let Some(t) = idb(cx).idb.borrow_mut().transactions.get_mut(&tx) {
                        t.pending = t.pending.saturating_sub(1);
                    }
                    check_done(cx, tx)?;
                }
                Ok(JsValue::undefined())
            },
            captures,
        ),
    )
}

/// A transaction with nothing pending is looked at again a task later — so what an answer's
/// handler or its promise asked of it in the meantime keeps it alive — and committed if still
/// idle then.
pub(super) fn check_done(context: &mut Context, tx: u32) -> JsResult<()> {
    let idle = idb(context)
        .idb
        .borrow()
        .transactions
        .get(&tx)
        .is_some_and(|t| t.pending == 0 && !t.finished && !t.checking);
    if !idle {
        return Ok(());
    }
    if let Some(t) = idb(context).idb.borrow_mut().transactions.get_mut(&tx) {
        t.checking = true;
    }
    task(
        context,
        NativeFunction::from_copy_closure(move |_, _, cx| {
            let still = {
                let state = idb(cx);
                let mut state = state.idb.borrow_mut();
                match state.transactions.get_mut(&tx) {
                    Some(t) => {
                        t.checking = false;
                        t.pending == 0 && !t.finished
                    }
                    None => false,
                }
            };
            if still {
                commit(cx, tx)?;
            }
            Ok(JsValue::undefined())
        }),
    )
}

fn commit(context: &mut Context, tx: u32) -> JsResult<()> {
    let outcome = {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        let Some((db, mode)) = state.transactions.get(&tx).map(|t| (t.db.clone(), t.mode)) else {
            return Ok(());
        };
        if mode_writes(mode) && state.backend.is_some() && !db.origin.is_opaque() {
            if !state.save(&db) {
                None
            } else {
                let Some(t) = state.transactions.remove(&tx) else {
                    return Ok(());
                };
                Some((t.object, t.open_request))
            }
        } else {
            let Some(mut t) = state.transactions.remove(&tx) else {
                return Ok(());
            };
            t.finished = true;
            if mode_writes(mode) {
                state.dirty.insert(db);
            }
            Some((t.object, t.open_request))
        }
    };
    let Some((object, open_request)) = outcome else {
        // Host backend rejected persistence (quota exceeded or Site Lock denied): roll back and abort.
        return abort_with_error(
            context,
            tx,
            "QuotaExceededError",
            "The IndexedDB storage quota was exceeded.",
        );
    };
    fire(&object, "complete", &[], context);
    // A version change done: the database is open.
    if let Some(request) = open_request {
        request.set(js_string!("readyState"), js_string!("done"), false, context)?;
        request.set(js_string!("transaction"), JsValue::null(), false, context)?;
        fire(&request, "success", &[], context);
    }
    Ok(())
}

fn mode_writes(mode: Mode) -> bool {
    matches!(mode, Mode::ReadWrite | Mode::VersionChange)
}

pub(super) fn abort(context: &mut Context, tx: u32) -> JsResult<()> {
    abort_with_error(context, tx, "AbortError", "The version change was aborted.")
}

fn abort_with_error(
    context: &mut Context,
    tx: u32,
    error_name: &str,
    error_message: &str,
) -> JsResult<()> {
    let (object, open_request) = {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        let Some(t) = state.transactions.remove(&tx) else {
            return Ok(());
        };
        if let Some(before) = t.before {
            state.databases.insert(t.db.clone(), before);
        } else if let Some(db) = state.database(&t.db) {
            apply_undo(db, t.undo);
        }
        (t.object, t.open_request)
    };
    if error_name != "AbortError" {
        let error = dom_exception(context, error_name, error_message);
        let _ = object.set(js_string!("error"), error, false, context);
    }
    let err_name = error_name.to_owned();
    let err_msg = error_message.to_owned();
    // Put back at once; heard as a task of its own, so a handler set after `abort()` — or
    // in the `catch` of a request that failed — hears it.
    task(
        context,
        NativeFunction::from_copy_closure_with_captures(
            |_,
             _,
             (object, open_request, err_name, err_msg): &(
                HeapObj,
                Option<HeapObj>,
                String,
                String,
            ),
             cx| {
                fire(&object.to_js_object(), "abort", &[], cx);
                if let Some(request) = open_request {
                    let request = &request.to_js_object();
                    let error = dom_exception(cx, err_name, err_msg);
                    request.set(js_string!("error"), error, false, cx)?;
                    fire(request, "error", &[], cx);
                }
                Ok(JsValue::undefined())
            },
            (
                HeapObj::from(object),
                open_request.map(HeapObj::from),
                err_name,
                err_msg,
            ),
        ),
    )
}
