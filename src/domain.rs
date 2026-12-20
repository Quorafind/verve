//! `node:domain`: legacy Node error-handling domains (`domain.create()`, `process.domain`,
//! enter/exit stack, and uncaught error dispatch for `napi_make_callback` and timers).

use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::object::builtins::JsArray;
use boa_engine::{Context, JsError, JsObject, JsResult, JsValue, js_string};

use crate::native::{ClassSpec, arg, class, closure, exports, get, invoke, js_text, object};

/// Active domain stack for a realm (`process.domain` mirrors the top of the stack).
#[derive(Default)]
struct DomainState {
    stack: RefCell<Vec<JsObject>>,
}

fn state(context: &mut Context) -> Rc<DomainState> {
    if let Some(s) = context.get_data::<Rc<DomainState>>() {
        return s.clone();
    }
    let s = Rc::new(DomainState::default());
    context.insert_data(s.clone());
    s
}

fn sync_process_domain(context: &mut Context, top: Option<JsObject>) {
    if let Ok(proc_val) = crate::native::global(context, "process")
        && let Some(proc_obj) = proc_val.as_object()
    {
        let value = top.map_or_else(JsValue::null, JsValue::from);
        let _ = proc_obj.set(js_string!("domain"), value, false, context);
    }
}

/// Pushes `domain` onto the active stack and updates `process.domain`.
pub(crate) fn enter(context: &mut Context, domain: &JsObject) {
    let st = state(context);
    st.stack.borrow_mut().push(domain.clone());
    sync_process_domain(context, Some(domain.clone()));
}

/// Pops `domain` (and anything nested above it) from the active stack and restores `process.domain`.
pub(crate) fn exit(context: &mut Context, domain: &JsObject) {
    let st = state(context);
    let top = {
        let mut stack = st.stack.borrow_mut();
        if let Some(pos) = stack.iter().rposition(|d| JsObject::equals(d, domain)) {
            stack.truncate(pos);
        }
        stack.last().cloned()
    };
    sync_process_domain(context, top);
}

/// Enters `recv.domain` when `recv` is an object carrying a non-disposed `domain` property.
#[cfg(feature = "napi")]
pub(crate) fn enter_from_receiver(context: &mut Context, recv: &JsValue) -> Option<JsObject> {
    let obj = recv.as_object()?;
    let domain_val = obj.get(js_string!("domain"), context).ok()?;
    let domain = domain_val.as_object()?;
    if domain
        .get(js_string!("_disposed"), context)
        .ok()
        .is_some_and(|v| v.to_boolean())
    {
        return None;
    }
    enter(context, &domain);
    Some(domain)
}

/// Tags `error` with the `domain` that was active when a native callback threw, so if the error
/// escapes uncaught to `crate::report`, that domain gets first chance to handle it.
pub(crate) fn attach_thrown(context: &mut Context, error: &JsValue, domain: &JsObject) {
    if let Some(err_obj) = error.as_object() {
        let _ = err_obj.set(js_string!("domain"), domain.clone(), false, context);
        let _ = err_obj.set(js_string!("domainThrown"), true, false, context);
    }
}

/// Gives the active (or attached) domain first chance to handle an uncaught error.
/// Returns `true` if a domain handled the error via its `'error'` listener.
pub(crate) fn handle_error(context: &mut Context, error: &JsError) -> bool {
    let Ok(err_val) = error.clone().into_opaque(context) else {
        return false;
    };
    let attached = err_val
        .as_object()
        .and_then(|o| o.get(js_string!("domain"), context).ok())
        .and_then(|v| v.as_object());
    let active = context
        .get_data::<Rc<DomainState>>()
        .and_then(|st| st.stack.borrow().last().cloned());
    let Some(domain) = attached.or(active) else {
        return false;
    };
    if domain
        .get(js_string!("_disposed"), context)
        .ok()
        .is_some_and(|v| v.to_boolean())
    {
        return false;
    }
    let domain_val: JsValue = domain.clone().into();
    let listeners = invoke(&domain_val, "listenerCount", &[js_text("error")], context)
        .ok()
        .and_then(|v| v.as_number())
        .unwrap_or(0.0);
    if listeners <= 0.0 {
        return false;
    }
    if let Some(err_obj) = err_val.as_object() {
        let _ = err_obj.set(js_string!("domain"), domain.clone(), false, context);
        let _ = err_obj.set(js_string!("domainThrown"), true, false, context);
    }
    exit(context, &domain);
    if let Err(nested) = invoke(&domain_val, "emit", &[js_text("error"), err_val], context) {
        crate::report(context, &nested);
    }
    true
}

pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    let emitter = crate::modules::node_module(context, "events")?.as_object();
    let (domain_ctor, _) = class(
        context,
        ClassSpec {
            name: "Domain",
            parent: emitter.as_ref(),
            init: |this, _, cx| {
                let emitter = crate::modules::node_module(cx, "events")?;
                crate::call(cx, &emitter, &this.clone().into(), &[])?;
                let members = JsArray::new(cx)?;
                this.set(js_string!("members"), members, false, cx)?;
                Ok(())
            },
            methods: &[
                ("enter", 0, |this, _, cx| {
                    if let Some(d) = this.as_object() {
                        enter(cx, &d);
                    }
                    Ok(JsValue::undefined())
                }),
                ("exit", 0, |this, _, cx| {
                    if let Some(d) = this.as_object() {
                        exit(cx, &d);
                    }
                    Ok(JsValue::undefined())
                }),
                ("run", 1, |this, args, cx| {
                    let Some(d) = this.as_object() else {
                        return Ok(JsValue::undefined());
                    };
                    let f = arg(args, 0);
                    let rest: Vec<JsValue> = args.iter().skip(1).cloned().collect();
                    enter(cx, &d);
                    let res = crate::call(cx, &f, this, &rest);
                    if let Err(ref err) = res
                        && let Ok(err_val) = err.clone().into_opaque(cx)
                    {
                        attach_thrown(cx, &err_val, &d);
                    }
                    exit(cx, &d);
                    res
                }),
                ("bind", 1, |this, args, cx| {
                    let f = arg(args, 0);
                    let domain = this.clone();
                    Ok(closure(
                        cx,
                        "bound",
                        0,
                        |call_this, call_args, (f, domain): &(HeapVal, HeapVal), cx| {
                            let (f, domain) = (&f.to_js_value(), &domain.to_js_value());
                            let Some(d) = domain.as_object() else {
                                return crate::call(cx, f, call_this, call_args);
                            };
                            enter(cx, &d);
                            let res = crate::call(cx, f, call_this, call_args);
                            match res {
                                Ok(v) => {
                                    exit(cx, &d);
                                    Ok(v)
                                }
                                Err(err) => {
                                    if let Ok(err_val) = err.clone().into_opaque(cx) {
                                        attach_thrown(cx, &err_val, &d);
                                    }
                                    if handle_error(cx, &err) {
                                        Ok(JsValue::undefined())
                                    } else {
                                        exit(cx, &d);
                                        Err(err)
                                    }
                                }
                            }
                        },
                        (HeapVal::from(f), HeapVal::from(domain)),
                    )
                    .into())
                }),
                ("intercept", 1, |this, args, cx| {
                    let f = arg(args, 0);
                    let domain = this.clone();
                    Ok(closure(
                        cx,
                        "intercepted",
                        0,
                        |call_this, call_args, (f, domain): &(HeapVal, HeapVal), cx| {
                            let (f, domain) = (&f.to_js_value(), &domain.to_js_value());
                            let first = arg(call_args, 0);
                            if !first.is_null_or_undefined() {
                                if let Some(d) = domain.as_object() {
                                    let _ =
                                        invoke(&d.into(), "emit", &[js_text("error"), first], cx);
                                }
                                return Ok(JsValue::undefined());
                            }
                            let rest: Vec<JsValue> = call_args.iter().skip(1).cloned().collect();
                            let Some(d) = domain.as_object() else {
                                return crate::call(cx, f, call_this, &rest);
                            };
                            enter(cx, &d);
                            let res = crate::call(cx, f, call_this, &rest);
                            exit(cx, &d);
                            res
                        },
                        (HeapVal::from(f), HeapVal::from(domain)),
                    )
                    .into())
                }),
                ("add", 1, |this, args, cx| {
                    let item = arg(args, 0);
                    if let Some(obj) = item.as_object() {
                        let _ = obj.set(js_string!("domain"), this.clone(), false, cx);
                    }
                    if let Ok(members) = get(this, "members", cx)
                        && let Some(arr) = members.as_object()
                        && let Ok(arr) = JsArray::from_object(arr)
                    {
                        let _ = arr.push(item, cx);
                    }
                    Ok(JsValue::undefined())
                }),
                ("remove", 1, |this, args, cx| {
                    let item = arg(args, 0);
                    if let Some(obj) = item.as_object() {
                        let _ = obj.set(js_string!("domain"), JsValue::null(), false, cx);
                    }
                    let _ = this;
                    Ok(JsValue::undefined())
                }),
                ("dispose", 0, |this, _, cx| {
                    if let Some(d) = this.as_object() {
                        let _ = d.set(js_string!("_disposed"), true, false, cx);
                        exit(cx, &d);
                    }
                    Ok(JsValue::undefined())
                }),
            ],
            ..ClassSpec::default()
        },
    )?;

    let create = closure(
        context,
        "create",
        0,
        |_, _, ctor: &HeapObj, cx| Ok(ctor.to_js_object().construct(&[], None, cx)?.into()),
        HeapObj::from(domain_ctor.clone()),
    );
    module.set(js_string!("Domain"), domain_ctor, false, context)?;
    module.set(js_string!("create"), create.clone(), false, context)?;
    module.set(js_string!("createDomain"), create, false, context)?;
    exports(
        context,
        &module,
        &[("_stack", 0, |_, _, cx| Ok(JsArray::new(cx)?.into()))],
    )?;
    Ok(module.into())
}
