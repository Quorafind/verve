//! Custom SQL scalar/aggregate functions and `SQLTagStore` for `node:sqlite`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_int, c_void};

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::JsArray,
};
use boa_heap::Trace;
use libsqlite3_sys as ffi;

use crate::native::{
    arg, coded_type_error, hidden, invalid_arg_type, invalid_arg_value, object, range_error,
    text_of, type_error,
};

use super::statement::{bind_value_to_result, read_sqlite_value};
use super::{DbHandle, DbHandleExt, db_data_of, prepare_statement_object, sqlite_error};

thread_local! {
    /// Active Boa `Context` pointer while running inside `sqlite3_exec` / `sqlite3_step`.
    static ACTIVE_CX: Cell<*mut Context> = const { Cell::new(std::ptr::null_mut()) };
    /// Pending JS error raised by a custom SQL function callback during SQLite execution.
    static PENDING_ERR: RefCell<Option<JsError>> = const { RefCell::new(None) };
}

/// RAII guard binding `context` for the duration of a SQLite call that may invoke JS callbacks.
pub(super) struct ActiveContextGuard {
    prev: *mut Context,
}

impl ActiveContextGuard {
    pub(super) fn enter(context: &mut Context) -> Self {
        PENDING_ERR.with(|slot| *slot.borrow_mut() = None);
        let prev = ACTIVE_CX.with(|slot| slot.replace(std::ptr::from_mut(context)));
        Self { prev }
    }
}

impl Drop for ActiveContextGuard {
    fn drop(&mut self) {
        ACTIVE_CX.with(|slot| slot.set(self.prev));
    }
}

/// Takes any JS error captured while executing a custom SQL function.
pub(super) fn take_pending_error() -> Option<JsError> {
    PENDING_ERR.with(|slot| slot.borrow_mut().take())
}

fn with_active_cx<R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    let ptr = ACTIVE_CX.with(Cell::get);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: pointer is installed by `ActiveContextGuard` on this thread and cleared on drop.
    Some(f(unsafe { &mut *ptr }))
}

fn set_callback_error(sql_ctx: *mut ffi::sqlite3_context, err: JsError, context: &mut Context) {
    let msg = crate::describe(context, &err);
    PENDING_ERR.with(|slot| {
        if slot.borrow().is_none() {
            *slot.borrow_mut() = Some(err);
        }
    });
    let bytes = msg.as_bytes();
    // SAFETY: `sql_ctx` is a valid SQLite function context.
    unsafe {
        ffi::sqlite3_result_error(
            sql_ctx,
            bytes.as_ptr().cast(),
            c_int::try_from(bytes.len()).unwrap_or(c_int::MAX),
        );
    }
}

/// Userdata for a registered scalar SQL function.
pub(super) struct ScalarUserData {
    func: HeapObj,
    use_bigint: bool,
}

/// Userdata for a registered aggregate / window SQL function.
pub(super) struct AggregateUserData {
    start: HeapVal,
    step: HeapObj,
    inverse: Option<HeapObj>,
    result: Option<HeapObj>,
    use_bigint: bool,
}

/// Per-group aggregate accumulator stored via `sqlite3_aggregate_context`.
struct AggAccum {
    initialized: bool,
    value: HeapVal,
}

/// Owned callback registrations kept alive on [`super::DbInner`] and traced by GC.
pub(super) enum RegisteredFn {
    Scalar(Box<ScalarUserData>),
    Aggregate(Box<AggregateUserData>),
}

impl RegisteredFn {
    pub(super) fn trace(&self, visitor: &mut boa_heap::Visitor) {
        match self {
            Self::Scalar(data) => data.func.trace(visitor),
            Self::Aggregate(data) => {
                data.start.trace(visitor);
                data.step.trace(visitor);
                if let Some(inv) = &data.inverse {
                    inv.trace(visitor);
                }
                if let Some(res) = &data.result {
                    res.trace(visitor);
                }
            }
        }
    }
}

unsafe extern "C" fn scalar_trampoline(
    sql_ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    // SAFETY: userdata was registered via `Box::as_mut_ptr` owned by `DbInner::callbacks`.
    let data = unsafe { &*(ffi::sqlite3_user_data(sql_ctx).cast::<ScalarUserData>()) };
    let _ = with_active_cx(|cx| {
        let mut js_args = Vec::with_capacity(usize::try_from(argc).unwrap_or(0));
        for i in 0..argc {
            // SAFETY: `argv` has `argc` non-null entries from SQLite.
            let val_ptr = unsafe { *argv.add(i as usize) };
            match read_sqlite_value(val_ptr, data.use_bigint, cx) {
                Ok(v) => js_args.push(v),
                Err(err) => {
                    set_callback_error(sql_ctx, err, cx);
                    return;
                }
            }
        }
        let callable = data.func.to_js_object();
        match callable.call(&JsValue::undefined(), &js_args, cx) {
            Ok(ret) => {
                if let Err(err) = bind_value_to_result(sql_ctx, &ret, cx) {
                    set_callback_error(sql_ctx, err, cx);
                }
            }
            Err(err) => set_callback_error(sql_ctx, err, cx),
        }
    });
}

fn agg_accum_slot(sql_ctx: *mut ffi::sqlite3_context, alloc: bool) -> *mut *mut AggAccum {
    let bytes = if alloc {
        c_int::try_from(std::mem::size_of::<*mut AggAccum>()).unwrap_or(8)
    } else {
        0
    };
    // SAFETY: SQLite zero-initializes the returned buffer for each aggregate group.
    unsafe { ffi::sqlite3_aggregate_context(sql_ctx, bytes).cast::<*mut AggAccum>() }
}

fn ensure_agg_accum<'a>(
    sql_ctx: *mut ffi::sqlite3_context,
    data: &AggregateUserData,
    cx: &mut Context,
) -> JsResult<&'a mut AggAccum> {
    let slot = agg_accum_slot(sql_ctx, true);
    if slot.is_null() {
        return Err(crate::native::error("out of memory in aggregate context"));
    }
    // SAFETY: `slot` points to SQLite-managed zero-initialized memory of size `*mut AggAccum`.
    let existing = unsafe { *slot };
    if !existing.is_null() {
        // SAFETY: allocated by `Box::into_raw` below and freed in `agg_final_trampoline`.
        return Ok(unsafe { &mut *existing });
    }
    let initial = if let Some(callable) = data.start.to_js_value().as_object()
        && callable.is_callable()
    {
        callable.call(&JsValue::undefined(), &[], cx)?
    } else {
        data.start.to_js_value()
    };
    let boxed = Box::into_raw(Box::new(AggAccum {
        initialized: true,
        value: HeapVal::from_js_value(initial),
    }));
    // SAFETY: writing owned pointer to SQLite aggregate slot.
    unsafe {
        *slot = boxed;
    }
    // SAFETY: just allocated above.
    Ok(unsafe { &mut *boxed })
}

fn agg_step_impl(
    sql_ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
    is_inverse: bool,
) {
    // SAFETY: userdata owned by `DbInner::callbacks`.
    let data = unsafe { &*(ffi::sqlite3_user_data(sql_ctx).cast::<AggregateUserData>()) };
    let func_obj = if is_inverse {
        let Some(inv) = &data.inverse else {
            return;
        };
        inv.to_js_object()
    } else {
        data.step.to_js_object()
    };
    let _ = with_active_cx(|cx| {
        let accum = match ensure_agg_accum(sql_ctx, data, cx) {
            Ok(a) => a,
            Err(err) => {
                set_callback_error(sql_ctx, err, cx);
                return;
            }
        };
        let mut js_args = Vec::with_capacity(usize::try_from(argc).unwrap_or(0) + 1);
        js_args.push(accum.value.to_js_value());
        for i in 0..argc {
            // SAFETY: `argv` has `argc` valid entries.
            let val_ptr = unsafe { *argv.add(i as usize) };
            match read_sqlite_value(val_ptr, data.use_bigint, cx) {
                Ok(v) => js_args.push(v),
                Err(err) => {
                    set_callback_error(sql_ctx, err, cx);
                    return;
                }
            }
        }
        match func_obj.call(&JsValue::undefined(), &js_args, cx) {
            Ok(next) => {
                accum.value = HeapVal::from_js_value(next);
            }
            Err(err) => set_callback_error(sql_ctx, err, cx),
        }
    });
}

unsafe extern "C" fn agg_step_trampoline(
    sql_ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    agg_step_impl(sql_ctx, argc, argv, false);
}

unsafe extern "C" fn agg_inverse_trampoline(
    sql_ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    agg_step_impl(sql_ctx, argc, argv, true);
}

fn agg_finish_impl(sql_ctx: *mut ffi::sqlite3_context, drop_state: bool) {
    // SAFETY: userdata owned by `DbInner::callbacks`.
    let data = unsafe { &*(ffi::sqlite3_user_data(sql_ctx).cast::<AggregateUserData>()) };
    let slot = agg_accum_slot(sql_ctx, false);
    let ptr = if slot.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: `slot` holds `*mut AggAccum`.
        unsafe { *slot }
    };
    let _ = with_active_cx(|cx| {
        let current = if ptr.is_null() {
            if let Some(callable) = data.start.to_js_value().as_object()
                && callable.is_callable()
            {
                match callable.call(&JsValue::undefined(), &[], cx) {
                    Ok(v) => v,
                    Err(err) => {
                        set_callback_error(sql_ctx, err, cx);
                        return;
                    }
                }
            } else {
                data.start.to_js_value()
            }
        } else {
            // SAFETY: valid pointer allocated by `ensure_agg_accum`.
            let acc = unsafe { &*ptr };
            let _ = acc.initialized;
            acc.value.to_js_value()
        };

        let out = if let Some(res_fn) = &data.result {
            match res_fn
                .to_js_object()
                .call(&JsValue::undefined(), &[current], cx)
            {
                Ok(v) => v,
                Err(err) => {
                    set_callback_error(sql_ctx, err, cx);
                    return;
                }
            }
        } else {
            current
        };
        if let Err(err) = bind_value_to_result(sql_ctx, &out, cx) {
            set_callback_error(sql_ctx, err, cx);
        }
    });
    if drop_state && !ptr.is_null() {
        // SAFETY: freeing `Box::into_raw` once on finalization and clearing slot.
        unsafe {
            *slot = std::ptr::null_mut();
            drop(Box::from_raw(ptr));
        }
    }
}

unsafe extern "C" fn agg_final_trampoline(sql_ctx: *mut ffi::sqlite3_context) {
    agg_finish_impl(sql_ctx, true);
}

unsafe extern "C" fn agg_value_trampoline(sql_ctx: *mut ffi::sqlite3_context) {
    agg_finish_impl(sql_ctx, false);
}

fn fn_length(callable: &JsObject, context: &mut Context) -> c_int {
    let val = callable.get(js_string!("length"), context).ok();
    val.and_then(|v| v.as_number())
        .and_then(|n| c_int::try_from(n as i64).ok())
        .filter(|&n| n >= 0)
        .unwrap_or(0)
}

fn option_bool(opts: &JsValue, key: &str, default: bool, cx: &mut Context) -> JsResult<bool> {
    let Some(obj) = opts.as_object() else {
        return Ok(default);
    };
    let val = obj.get(JsString::from(key), cx)?;
    if val.is_undefined() {
        return Ok(default);
    }
    val.as_boolean()
        .ok_or_else(|| invalid_arg_type(cx, &format!("options.{key}"), "of type boolean", &val))
}

/// `DatabaseSync.prototype.function(name[, options], fn)`
pub(super) fn db_function(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let name_val = arg(args, 0);
    if !name_val.is_string() {
        return Err(invalid_arg_type(cx, "name", "of type string", &name_val));
    }
    let name = text_of(&name_val, cx)?;
    let (opts, fn_val) =
        if args.len() >= 3 || arg(args, 1).is_object() && !arg(args, 1).is_callable() {
            (arg(args, 1), arg(args, 2))
        } else {
            (JsValue::undefined(), arg(args, 1))
        };
    let Some(func_obj) = fn_val.as_object().filter(|o| o.is_callable()) else {
        return Err(invalid_arg_type(
            cx,
            "function",
            "of type function",
            &fn_val,
        ));
    };

    let deterministic = option_bool(&opts, "deterministic", false, cx)?;
    let direct_only = option_bool(&opts, "directOnly", false, cx)?;
    let use_bigint = option_bool(&opts, "useBigIntArguments", false, cx)?;
    let varargs = option_bool(&opts, "varargs", false, cx)?;
    let n_arg = if varargs {
        -1
    } else {
        fn_length(&func_obj, cx)
    };

    let c_name = CString::new(name)
        .map_err(|_| invalid_arg_value(cx, "name", &name_val, "must not contain NUL bytes"))?;
    let mut flags = ffi::SQLITE_UTF8;
    if deterministic {
        flags |= ffi::SQLITE_DETERMINISTIC;
    }
    if direct_only {
        flags |= ffi::SQLITE_DIRECTONLY;
    }

    let mut boxed = Box::new(ScalarUserData {
        func: HeapObj::from_js_object(func_obj),
        use_bigint,
    });
    let user_ptr = std::ptr::from_mut(&mut *boxed).cast::<c_void>();

    let raw_db = db.open_ptr(cx)?;
    // SAFETY: `raw_db` is open and `user_ptr` remains pinned inside `Box` stored in `DbInner`.
    let rc = unsafe {
        ffi::sqlite3_create_function_v2(
            raw_db,
            c_name.as_ptr(),
            n_arg,
            flags,
            user_ptr,
            Some(scalar_trampoline),
            None,
            None,
            None,
        )
    };
    if rc != ffi::SQLITE_OK {
        return Err(sqlite_error(cx, raw_db, rc));
    }
    db.push_callback(RegisteredFn::Scalar(boxed));
    Ok(JsValue::undefined())
}

/// `DatabaseSync.prototype.aggregate(name, options)`
pub(super) fn db_aggregate(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let name_val = arg(args, 0);
    if !name_val.is_string() {
        return Err(invalid_arg_type(cx, "name", "of type string", &name_val));
    }
    let name = text_of(&name_val, cx)?;
    let opts = arg(args, 1);
    let Some(opts_obj) = opts.as_object() else {
        return Err(invalid_arg_type(
            cx,
            "options",
            "an instance of Object",
            &opts,
        ));
    };

    let start = opts_obj.get(js_string!("start"), cx)?;
    let step_val = opts_obj.get(js_string!("step"), cx)?;
    let Some(step_obj) = step_val.as_object().filter(|o| o.is_callable()) else {
        return Err(invalid_arg_type(
            cx,
            "options.step",
            "of type function",
            &step_val,
        ));
    };
    let inverse_val = opts_obj.get(js_string!("inverse"), cx)?;
    let inverse_obj = if inverse_val.is_undefined() {
        None
    } else {
        Some(
            inverse_val
                .as_object()
                .filter(|o| o.is_callable())
                .ok_or_else(|| {
                    invalid_arg_type(cx, "options.inverse", "of type function", &inverse_val)
                })?,
        )
    };
    let result_val = opts_obj.get(js_string!("result"), cx)?;
    let result_obj = if result_val.is_undefined() {
        None
    } else {
        Some(
            result_val
                .as_object()
                .filter(|o| o.is_callable())
                .ok_or_else(|| {
                    invalid_arg_type(cx, "options.result", "of type function", &result_val)
                })?,
        )
    };

    let direct_only = option_bool(&opts, "directOnly", false, cx)?;
    let use_bigint = option_bool(&opts, "useBigIntArguments", false, cx)?;
    let varargs = option_bool(&opts, "varargs", false, cx)?;
    let n_arg = if varargs {
        -1
    } else {
        // First parameter to `step(acc, ...sqlArgs)` is the accumulator.
        let step_len = fn_length(&step_obj, cx).saturating_sub(1);
        let inv_len = inverse_obj
            .as_ref()
            .map_or(0, |o| fn_length(o, cx).saturating_sub(1));
        step_len.max(inv_len)
    };

    let c_name = CString::new(name)
        .map_err(|_| invalid_arg_value(cx, "name", &name_val, "must not contain NUL bytes"))?;
    let mut flags = ffi::SQLITE_UTF8;
    if direct_only {
        flags |= ffi::SQLITE_DIRECTONLY;
    }

    let is_window = inverse_obj.is_some();
    let mut boxed = Box::new(AggregateUserData {
        start: HeapVal::from_js_value(start),
        step: HeapObj::from_js_object(step_obj),
        inverse: inverse_obj.map(HeapObj::from_js_object),
        result: result_obj.map(HeapObj::from_js_object),
        use_bigint,
    });
    let user_ptr = std::ptr::from_mut(&mut *boxed).cast::<c_void>();

    let raw_db = db.open_ptr(cx)?;
    // SAFETY: `raw_db` is open and `user_ptr` stays pinned inside `DbInner::callbacks`.
    let rc = if is_window {
        unsafe {
            ffi::sqlite3_create_window_function(
                raw_db,
                c_name.as_ptr(),
                n_arg,
                flags,
                user_ptr,
                Some(agg_step_trampoline),
                Some(agg_final_trampoline),
                Some(agg_value_trampoline),
                Some(agg_inverse_trampoline),
                None,
            )
        }
    } else {
        unsafe {
            ffi::sqlite3_create_function_v2(
                raw_db,
                c_name.as_ptr(),
                n_arg,
                flags,
                user_ptr,
                None,
                Some(agg_step_trampoline),
                Some(agg_final_trampoline),
                None,
            )
        }
    };
    if rc != ffi::SQLITE_OK {
        return Err(sqlite_error(cx, raw_db, rc));
    }
    db.push_callback(RegisteredFn::Aggregate(boxed));
    Ok(JsValue::undefined())
}

// ─── SQLTagStore ────────────────────────────────────────────────────────────────────────────

#[derive(Trace, JsData)]
struct TagStoreData {
    db_obj: HeapObj,
    #[boa_heap(ignore)]
    db: DbHandle,
    #[boa_heap(ignore)]
    capacity: usize,
    #[boa_heap(ignore)]
    order: RefCell<VecDeque<String>>,
    cache: RefCell<HashMap<String, HeapObj>>,
}

impl TagStoreData {
    fn get_or_prepare(&self, sql: &str, cx: &mut Context) -> JsResult<JsObject> {
        if let Some(existing) = self.cache.borrow().get(sql) {
            let mut order = self.order.borrow_mut();
            if let Some(pos) = order.iter().position(|k| k == sql) {
                order.remove(pos);
            }
            order.push_back(sql.to_owned());
            return Ok(existing.to_js_object());
        }
        let stmt = prepare_statement_object(&self.db, sql, cx)?;
        if self.capacity > 0 {
            let mut order = self.order.borrow_mut();
            let mut cache = self.cache.borrow_mut();
            while order.len() >= self.capacity {
                if let Some(evicted) = order.pop_front() {
                    cache.remove(&evicted);
                }
            }
            order.push_back(sql.to_owned());
            cache.insert(sql.to_owned(), HeapObj::from_js_object(stmt.clone()));
        }
        Ok(stmt)
    }
}

fn tag_store_of(this: &JsValue, cx: &mut Context) -> JsResult<JsObject> {
    let Some(obj) = this.as_object() else {
        return Err(type_error("receiver is not a SQLTagStore"));
    };
    let handle = obj.get(js_string!("__tag_store"), cx)?;
    let Some(inner) = handle.as_object() else {
        return Err(type_error("receiver is not a SQLTagStore"));
    };
    if inner.downcast_ref::<TagStoreData>().is_none() {
        return Err(type_error("receiver is not a SQLTagStore"));
    }
    Ok(inner)
}

fn build_tagged_sql(args: &[JsValue], cx: &mut Context) -> JsResult<(String, Vec<JsValue>)> {
    let strings_val = arg(args, 0);
    let Some(strings_obj) = strings_val.as_object() else {
        return Err(invalid_arg_type(
            cx,
            "stringElements",
            "an Array",
            &strings_val,
        ));
    };
    let arr = JsArray::from_object(strings_obj)?;
    let len = arr.length(cx)? as usize;
    if len == 0 {
        return Err(coded_type_error(
            cx,
            "Invalid template string array",
            "ERR_INVALID_ARG_VALUE",
        ));
    }
    let mut sql = String::new();
    let mut params = Vec::with_capacity(args.len().saturating_sub(1));
    for i in 0..len {
        let part = arr.get(i as u64, cx)?;
        sql.push_str(&text_of(&part, cx)?);
        if i + 1 < len {
            sql.push('?');
            params.push(arg(args, i + 1));
        }
    }
    Ok((sql, params))
}

fn tag_store_invoke(
    this: &JsValue,
    args: &[JsValue],
    method: &str,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let holder = tag_store_of(this, cx)?;
    let (sql, params) = build_tagged_sql(args, cx)?;
    let stmt = {
        let data = holder
            .downcast_ref::<TagStoreData>()
            .ok_or_else(|| type_error("not a SQLTagStore"))?;
        data.get_or_prepare(&sql, cx)?
    };
    crate::native::invoke(&stmt.into(), method, &params, cx)
}

/// `DatabaseSync.prototype.createTagStore([maxSize])`
pub(super) fn db_create_tag_store(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let db_obj = this
        .as_object()
        .ok_or_else(|| type_error("receiver is not a DatabaseSync"))?;
    let max_val = arg(args, 0);
    let capacity = if max_val.is_undefined() {
        1000usize
    } else if let Some(n) = max_val.as_number() {
        if !n.is_finite() || n.fract() != 0.0 || n < 0.0 || n > usize::MAX as f64 {
            return Err(range_error("maxSize must be a non-negative integer"));
        }
        n as usize
    } else {
        return Err(invalid_arg_type(cx, "maxSize", "of type number", &max_val));
    };

    let data = TagStoreData {
        db_obj: HeapObj::from_js_object(db_obj),
        db,
        capacity,
        order: RefCell::new(VecDeque::new()),
        cache: RefCell::new(HashMap::new()),
    };
    let holder = JsObject::from_proto_and_data_in(None, data, cx.heap_mut());
    let store = object(cx);
    hidden(&store, js_string!("__tag_store"), holder, cx)?;

    for (name, method) in [
        ("all", "all"),
        ("get", "get"),
        ("iterate", "iterate"),
        ("run", "run"),
    ] {
        let m = method;
        let func = match m {
            "all" => {
                crate::native::function(cx, name, 1, |t, a, c| tag_store_invoke(t, a, "all", c))
            }
            "get" => {
                crate::native::function(cx, name, 1, |t, a, c| tag_store_invoke(t, a, "get", c))
            }
            "iterate" => {
                crate::native::function(cx, name, 1, |t, a, c| tag_store_invoke(t, a, "iterate", c))
            }
            _ => crate::native::function(cx, name, 1, |t, a, c| tag_store_invoke(t, a, "run", c)),
        };
        hidden(&store, JsString::from(name), func, cx)?;
    }

    let clear = crate::native::function(cx, "clear", 0, |t, _, c| {
        let holder = tag_store_of(t, c)?;
        if let Some(data) = holder.downcast_ref::<TagStoreData>() {
            data.order.borrow_mut().clear();
            data.cache.borrow_mut().clear();
        }
        Ok(JsValue::undefined())
    });
    hidden(&store, js_string!("clear"), clear, cx)?;

    let size_get = crate::native::function(cx, "get size", 0, |t, _, c| {
        let holder = tag_store_of(t, c)?;
        let n = holder
            .downcast_ref::<TagStoreData>()
            .map_or(0, |d| d.cache.borrow().len());
        Ok(JsValue::from(n as f64))
    });
    let cap_get = crate::native::function(cx, "get capacity", 0, |t, _, c| {
        let holder = tag_store_of(t, c)?;
        let n = holder
            .downcast_ref::<TagStoreData>()
            .map_or(0, |d| d.capacity);
        Ok(JsValue::from(n as f64))
    });
    let db_get = crate::native::function(cx, "get db", 0, |t, _, c| {
        let holder = tag_store_of(t, c)?;
        let obj = holder
            .downcast_ref::<TagStoreData>()
            .ok_or_else(|| type_error("not a SQLTagStore"))?
            .db_obj
            .to_js_object();
        Ok(obj.into())
    });
    for (prop, getter) in [("size", size_get), ("capacity", cap_get), ("db", db_get)] {
        store.define_property_or_throw(
            JsString::from(prop),
            boa_engine::property::PropertyDescriptor::builder()
                .get(getter)
                .enumerable(false)
                .configurable(true),
            cx,
        )?;
    }
    Ok(store.into())
}
