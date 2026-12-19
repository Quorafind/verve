//! `StatementSync` prepared statement binding, execution, column inspection, and row iteration.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_int, c_void};
use std::rc::Rc;

use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyKey;
use boa_engine::{
    Context, JsBigInt, JsData, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;
use libsqlite3_sys as ffi;

use crate::native::{
    ClassSpec, NewOnly, arg, class, coded_error, coded_type_error, hidden, invalid_arg_type,
    js_text, object, range_error, type_error,
};

use super::functions::{ActiveContextGuard, take_pending_error};
use super::{DbHandle, DbHandleExt, sqlite_error};

/// Safe integer upper/lower bound in JS IEEE-754 (`±(2^53 - 1)`).
const MAX_SAFE_INT: i64 = (1i64 << 53) - 1;
const MIN_SAFE_INT: i64 = -MAX_SAFE_INT;

/// Mutable prepared statement state shared with its owning database for safe teardown.
pub(super) struct StmtInner {
    db: DbHandle,
    stmt: *mut ffi::sqlite3_stmt,
    read_bigints: bool,
    return_arrays: bool,
    allow_bare_named: bool,
    allow_unknown_named: bool,
}

impl StmtInner {
    pub(super) fn new(
        db: DbHandle,
        stmt: *mut ffi::sqlite3_stmt,
        read_bigints: bool,
        return_arrays: bool,
        allow_bare_named: bool,
        allow_unknown_named: bool,
    ) -> Self {
        Self {
            db,
            stmt,
            read_bigints,
            return_arrays,
            allow_bare_named,
            allow_unknown_named,
        }
    }

    /// Finalizes the underlying `sqlite3_stmt` if still live. Called both on `Drop` and when
    /// the parent `DatabaseSync` closes early.
    pub(super) fn finalize(&mut self) {
        if !self.stmt.is_null() {
            // SAFETY: `self.stmt` was created by `sqlite3_prepare_v2` and finalized once here.
            unsafe {
                ffi::sqlite3_finalize(self.stmt);
            }
            self.stmt = std::ptr::null_mut();
        }
    }

    fn ptr(&self, cx: &mut Context) -> JsResult<(*mut ffi::sqlite3, *mut ffi::sqlite3_stmt)> {
        let db_ptr = self.db.open_ptr(cx)?;
        if self.stmt.is_null() {
            return Err(coded_error(
                cx,
                "statement has been finalized",
                "ERR_INVALID_STATE",
            ));
        }
        Ok((db_ptr, self.stmt))
    }
}

impl Drop for StmtInner {
    fn drop(&mut self) {
        self.finalize();
    }
}

#[derive(Trace, JsData)]
pub(super) struct StmtData {
    #[boa_heap(ignore)]
    inner: Rc<RefCell<StmtInner>>,
}

impl StmtData {
    pub(super) fn new(inner: Rc<RefCell<StmtInner>>) -> Self {
        Self { inner }
    }
}

/// Builds the `StatementSync` constructor and prototype for `node:sqlite`.
pub(super) fn make_statement_class(cx: &mut Context) -> JsResult<(JsObject, JsObject)> {
    class(
        cx,
        ClassSpec {
            name: "StatementSync",
            length: 0,
            init: |_, _, _| Err(type_error("Illegal constructor")),
            methods: STMT_METHODS,
            accessors: STMT_ACCESSORS,
            new_only: Some(NewOnly::Class),
            ..ClassSpec::default()
        },
    )
}

const STMT_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("run", 0, stmt_run),
    ("get", 0, stmt_get),
    ("all", 0, stmt_all),
    ("iterate", 0, stmt_iterate),
    ("columns", 0, stmt_columns),
    ("setReadBigInts", 1, stmt_set_read_bigints),
    ("setReturnArrays", 1, stmt_set_return_arrays),
    ("setAllowBareNamedParameters", 1, stmt_set_allow_bare_named),
    (
        "setAllowUnknownNamedParameters",
        1,
        stmt_set_allow_unknown_named,
    ),
];

const STMT_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    ("sourceSQL", stmt_source_sql, None),
    ("expandedSQL", stmt_expanded_sql, None),
];

fn stmt_inner_of(this: &JsValue, cx: &mut Context) -> JsResult<Rc<RefCell<StmtInner>>> {
    let Some(obj) = this.as_object() else {
        return Err(type_error("receiver is not a StatementSync"));
    };
    let handle = obj.get(js_string!("__stmt"), cx)?;
    let Some(holder) = handle.as_object() else {
        return Err(type_error("receiver is not a StatementSync"));
    };
    let data = holder
        .downcast_ref::<StmtData>()
        .ok_or_else(|| type_error("receiver is not a StatementSync"))?;
    Ok(Rc::clone(&data.inner))
}

fn require_bool_arg(args: &[JsValue], cx: &mut Context) -> JsResult<bool> {
    let val = arg(args, 0);
    val.as_boolean()
        .ok_or_else(|| invalid_arg_type(cx, "enabled", "of type boolean", &val))
}

fn stmt_set_read_bigints(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let enabled = require_bool_arg(args, cx)?;
    stmt_inner_of(this, cx)?.borrow_mut().read_bigints = enabled;
    Ok(JsValue::undefined())
}

fn stmt_set_return_arrays(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let enabled = require_bool_arg(args, cx)?;
    stmt_inner_of(this, cx)?.borrow_mut().return_arrays = enabled;
    Ok(JsValue::undefined())
}

fn stmt_set_allow_bare_named(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let enabled = require_bool_arg(args, cx)?;
    stmt_inner_of(this, cx)?.borrow_mut().allow_bare_named = enabled;
    Ok(JsValue::undefined())
}

fn stmt_set_allow_unknown_named(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let enabled = require_bool_arg(args, cx)?;
    stmt_inner_of(this, cx)?.borrow_mut().allow_unknown_named = enabled;
    Ok(JsValue::undefined())
}

fn stmt_source_sql(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (_, stmt) = inner.borrow().ptr(cx)?;
    // SAFETY: `stmt` is live.
    let raw = unsafe { ffi::sqlite3_sql(stmt) };
    if raw.is_null() {
        return Ok(js_text(""));
    }
    // SAFETY: SQLite returns NUL-terminated UTF-8 owned by `stmt`.
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy();
    Ok(js_text(&text))
}

fn stmt_expanded_sql(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (_, stmt) = inner.borrow().ptr(cx)?;
    // SAFETY: `stmt` is live; returned buffer must be freed with `sqlite3_free`.
    let raw = unsafe { ffi::sqlite3_expanded_sql(stmt) };
    if raw.is_null() {
        return Ok(JsValue::undefined());
    }
    // SAFETY: NUL-terminated UTF-8 buffer allocated by SQLite.
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: `raw` came from `sqlite3_expanded_sql`.
    unsafe { ffi::sqlite3_free(raw.cast()) };
    Ok(js_text(&text))
}

fn cstr_or_null(ptr: *const std::ffi::c_char) -> JsValue {
    if ptr.is_null() {
        JsValue::null()
    } else {
        // SAFETY: pointer returned by SQLite column metadata API is NUL-terminated UTF-8.
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
        js_text(&s)
    }
}

fn stmt_columns(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (_, stmt) = inner.borrow().ptr(cx)?;
    // SAFETY: `stmt` is live.
    let count = unsafe { ffi::sqlite3_column_count(stmt) };
    let out = JsArray::new(cx)?;
    for i in 0..count {
        let entry = object(cx);
        // SAFETY: `stmt` is live and `0 <= i < count`.
        let (col, db, name, table, ty) = unsafe {
            (
                cstr_or_null(ffi::sqlite3_column_origin_name(stmt, i)),
                cstr_or_null(ffi::sqlite3_column_database_name(stmt, i)),
                cstr_or_null(ffi::sqlite3_column_name(stmt, i)),
                cstr_or_null(ffi::sqlite3_column_table_name(stmt, i)),
                cstr_or_null(ffi::sqlite3_column_decltype(stmt, i)),
            )
        };
        entry.set(js_string!("column"), col, false, cx)?;
        entry.set(js_string!("database"), db, false, cx)?;
        entry.set(js_string!("name"), name, false, cx)?;
        entry.set(js_string!("table"), table, false, cx)?;
        entry.set(js_string!("type"), ty, false, cx)?;
        out.push(entry, cx)?;
    }
    Ok(out.into())
}

// ─── Parameter Binding ──────────────────────────────────────────────────────────────────────

/// Resets `stmt` and clears previous bindings so every call starts clean.
fn reset_stmt(stmt: *mut ffi::sqlite3_stmt) {
    // SAFETY: `stmt` is a live prepared statement.
    unsafe {
        ffi::sqlite3_reset(stmt);
        ffi::sqlite3_clear_bindings(stmt);
    }
}

/// Returns `true` when `val` is a plain object usable as a named-parameter bag (not `null` and
/// not an `ArrayBufferView` / `ArrayBuffer`, which bind as BLOB).
fn is_named_param_bag(val: &JsValue, cx: &mut Context) -> JsResult<bool> {
    let Some(obj) = val.as_object() else {
        return Ok(false);
    };
    if obj.is_array() || obj.is_callable() {
        return Ok(false);
    }
    if crate::encoding::bytes_of(val, cx)?.is_some() {
        return Ok(false);
    }
    Ok(true)
}

fn bind_one_param(
    db: *mut ffi::sqlite3,
    stmt: *mut ffi::sqlite3_stmt,
    idx: c_int,
    val: &JsValue,
    cx: &mut Context,
) -> JsResult<()> {
    let rc = if val.is_null() {
        // SAFETY: `stmt` is live and `idx` is 1-based.
        unsafe { ffi::sqlite3_bind_null(stmt, idx) }
    } else if let Some(n) = val.as_number() {
        // SAFETY: `stmt` is live.
        unsafe { ffi::sqlite3_bind_double(stmt, idx, n) }
    } else if let Some(bi) = val.as_bigint() {
        let Some(v) = bigint_to_i64(&bi) else {
            return Err(range_error(
                "BigInt value is too large to bind to SQLite int64",
            ));
        };
        // SAFETY: `stmt` is live.
        unsafe { ffi::sqlite3_bind_int64(stmt, idx, v) }
    } else if let Some(s) = val.as_string() {
        let utf8 = s.to_std_string_lossy();
        let len = c_int::try_from(utf8.len())
            .map_err(|_| range_error("SQLite text parameter exceeds i32 length"))?;
        // SAFETY: `SQLITE_TRANSIENT` copies bytes immediately before `utf8` drops.
        unsafe {
            ffi::sqlite3_bind_text(
                stmt,
                idx,
                utf8.as_ptr().cast(),
                len,
                ffi::SQLITE_TRANSIENT(),
            )
        }
    } else if let Some(bytes) = crate::encoding::bytes_of(val, cx)? {
        let len = c_int::try_from(bytes.len())
            .map_err(|_| range_error("SQLite blob parameter exceeds i32 length"))?;
        let ptr = if bytes.is_empty() {
            // SQLite treats NULL pointer + len 0 as empty blob only if non-null pointer passed.
            c"".as_ptr().cast::<c_void>()
        } else {
            bytes.as_ptr().cast::<c_void>()
        };
        // SAFETY: `SQLITE_TRANSIENT` copies bytes immediately.
        unsafe { ffi::sqlite3_bind_blob(stmt, idx, ptr, len, ffi::SQLITE_TRANSIENT()) }
    } else {
        return Err(coded_type_error(
            cx,
            &format!(
                "Provided value cannot be bound to SQLite parameter {idx}: unsupported type {}",
                val.type_of()
            ),
            "ERR_INVALID_ARG_TYPE",
        ));
    };
    if rc != ffi::SQLITE_OK {
        return Err(sqlite_error(cx, db, rc));
    }
    Ok(())
}

fn bigint_to_i64(bi: &JsBigInt) -> Option<i64> {
    bi.to_string().parse::<i64>().ok()
}

fn bind_params(
    db: *mut ffi::sqlite3,
    stmt: *mut ffi::sqlite3_stmt,
    args: &[JsValue],
    allow_bare_named: bool,
    allow_unknown_named: bool,
    cx: &mut Context,
) -> JsResult<()> {
    reset_stmt(stmt);
    if args.is_empty() {
        return Ok(());
    }

    let mut arg_start = 0usize;
    if is_named_param_bag(&args[0], cx)? {
        arg_start = 1;
        let bag = args[0].as_object().expect("checked object");
        let keys = bag.own_property_keys(cx)?;
        // SAFETY: `stmt` is live.
        let param_count = unsafe { ffi::sqlite3_bind_parameter_count(stmt) };

        let mut bare_map: Option<std::collections::HashMap<String, Vec<c_int>>> = None;
        if allow_bare_named {
            let mut map: std::collections::HashMap<String, Vec<c_int>> =
                std::collections::HashMap::new();
            for i in 1..=param_count {
                // SAFETY: `stmt` is live and `1 <= i <= param_count`.
                let name_ptr = unsafe { ffi::sqlite3_bind_parameter_name(stmt, i) };
                if name_ptr.is_null() {
                    continue;
                }
                // SAFETY: NUL-terminated UTF-8 from SQLite.
                let full = unsafe { CStr::from_ptr(name_ptr) }.to_string_lossy();
                if let Some(bare) = full.strip_prefix([':', '@', '$']) {
                    map.entry(bare.to_owned()).or_default().push(i);
                }
            }
            bare_map = Some(map);
        }

        for key in keys {
            let PropertyKey::String(s) = key else {
                continue;
            };
            let desc = bag.get_own_property(PropertyKey::String(s.clone()), cx)?;
            if !desc.is_some_and(|d| d.enumerable().unwrap_or(false)) {
                continue;
            }
            let key_str = s.to_std_string_lossy();
            let val = bag.get(s, cx)?;

            let c_key = CString::new(key_str.as_str()).ok();
            // SAFETY: `stmt` is live and `c_key` is NUL-terminated.
            let exact_idx = c_key.as_ref().map_or(0, |k| unsafe {
                ffi::sqlite3_bind_parameter_index(stmt, k.as_ptr())
            });
            if exact_idx > 0 {
                bind_one_param(db, stmt, exact_idx, &val, cx)?;
                continue;
            }
            if let Some(map) = &bare_map
                && let Some(indices) = map.get(&key_str)
            {
                if indices.len() > 1 {
                    return Err(coded_error(
                        cx,
                        &format!(
                            "Cannot create bare named parameter '{key_str}' because of conflicting names"
                        ),
                        "ERR_INVALID_STATE",
                    ));
                }
                bind_one_param(db, stmt, indices[0], &val, cx)?;
                continue;
            }
            if !allow_unknown_named {
                return Err(coded_error(
                    cx,
                    &format!("Unknown named parameter '{key_str}'"),
                    "ERR_INVALID_STATE",
                ));
            }
        }
    }

    // Bind remaining positional parameters into anonymous slots (`sqlite3_bind_parameter_name == NULL`).
    if arg_start < args.len() {
        // SAFETY: `stmt` is live.
        let param_count = unsafe { ffi::sqlite3_bind_parameter_count(stmt) };
        let mut slot = 1;
        for val in &args[arg_start..] {
            while slot <= param_count {
                // SAFETY: `stmt` is live.
                let name_ptr = unsafe { ffi::sqlite3_bind_parameter_name(stmt, slot) };
                if name_ptr.is_null() {
                    break;
                }
                slot += 1;
            }
            if slot > param_count {
                break;
            }
            bind_one_param(db, stmt, slot, val, cx)?;
            slot += 1;
        }
    }
    Ok(())
}

// ─── Value Reading & Result Conversion ──────────────────────────────────────────────────────

fn int64_to_js(v: i64, read_bigints: bool) -> JsResult<JsValue> {
    if read_bigints {
        return Ok(JsValue::from(JsBigInt::from(v)));
    }
    if !(MIN_SAFE_INT..=MAX_SAFE_INT).contains(&v) {
        return Err(range_error(format!(
            "The value of column is too large to be represented as a JavaScript number: {v}"
        )));
    }
    Ok(JsValue::from(v as f64))
}

fn read_column(
    stmt: *mut ffi::sqlite3_stmt,
    col: c_int,
    read_bigints: bool,
    cx: &mut Context,
) -> JsResult<JsValue> {
    // SAFETY: `stmt` currently points at a valid SQLITE_ROW.
    let ty = unsafe { ffi::sqlite3_column_type(stmt, col) };
    match ty {
        ffi::SQLITE_NULL => Ok(JsValue::null()),
        ffi::SQLITE_INTEGER => {
            // SAFETY: `stmt` at valid row.
            let v = unsafe { ffi::sqlite3_column_int64(stmt, col) };
            int64_to_js(v, read_bigints)
        }
        ffi::SQLITE_FLOAT => {
            // SAFETY: `stmt` at valid row.
            let v = unsafe { ffi::sqlite3_column_double(stmt, col) };
            Ok(JsValue::from(v))
        }
        ffi::SQLITE_TEXT => {
            // SAFETY: `stmt` at valid row; length is exact byte count (supports embedded NUL).
            let ptr = unsafe { ffi::sqlite3_column_text(stmt, col) };
            let len = unsafe { ffi::sqlite3_column_bytes(stmt, col) } as usize;
            if ptr.is_null() || len == 0 {
                return Ok(js_text(""));
            }
            // SAFETY: `ptr` valid for `len` bytes until next step/reset.
            let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
            let s = String::from_utf8_lossy(slice);
            Ok(js_text(&s))
        }
        ffi::SQLITE_BLOB => {
            // SAFETY: `stmt` at valid row.
            let ptr = unsafe { ffi::sqlite3_column_blob(stmt, col) };
            let len = unsafe { ffi::sqlite3_column_bytes(stmt, col) } as usize;
            let bytes = if ptr.is_null() || len == 0 {
                &[]
            } else {
                // SAFETY: `ptr` valid for `len` bytes.
                unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
            };
            Ok(crate::encoding::uint8_array_from_slice(cx, bytes)?.into())
        }
        _ => Ok(JsValue::null()),
    }
}

/// Reads a `sqlite3_value*` passed into a custom JS SQL function.
pub(super) fn read_sqlite_value(
    val: *mut ffi::sqlite3_value,
    use_bigint: bool,
    cx: &mut Context,
) -> JsResult<JsValue> {
    // SAFETY: `val` is a valid SQLite value pointer from callback `argv`.
    let ty = unsafe { ffi::sqlite3_value_type(val) };
    match ty {
        ffi::SQLITE_NULL => Ok(JsValue::null()),
        ffi::SQLITE_INTEGER => {
            // SAFETY: `val` is valid.
            let v = unsafe { ffi::sqlite3_value_int64(val) };
            int64_to_js(v, use_bigint)
        }
        ffi::SQLITE_FLOAT => {
            // SAFETY: `val` is valid.
            let v = unsafe { ffi::sqlite3_value_double(val) };
            Ok(JsValue::from(v))
        }
        ffi::SQLITE_TEXT => {
            // SAFETY: `val` is valid.
            let ptr = unsafe { ffi::sqlite3_value_text(val) };
            let len = unsafe { ffi::sqlite3_value_bytes(val) } as usize;
            if ptr.is_null() || len == 0 {
                return Ok(js_text(""));
            }
            // SAFETY: `ptr` valid for `len` bytes.
            let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
            Ok(js_text(&String::from_utf8_lossy(slice)))
        }
        ffi::SQLITE_BLOB => {
            // SAFETY: `val` is valid.
            let ptr = unsafe { ffi::sqlite3_value_blob(val) };
            let len = unsafe { ffi::sqlite3_value_bytes(val) } as usize;
            let bytes = if ptr.is_null() || len == 0 {
                &[]
            } else {
                // SAFETY: `ptr` valid for `len` bytes.
                unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
            };
            Ok(crate::encoding::uint8_array_from_slice(cx, bytes)?.into())
        }
        _ => Ok(JsValue::null()),
    }
}

/// Sets the SQLite return value of a custom JS SQL function.
pub(super) fn bind_value_to_result(
    sql_ctx: *mut ffi::sqlite3_context,
    val: &JsValue,
    cx: &mut Context,
) -> JsResult<()> {
    if val.is_null_or_undefined() {
        // SAFETY: `sql_ctx` is valid.
        unsafe { ffi::sqlite3_result_null(sql_ctx) };
    } else if let Some(n) = val.as_number() {
        // SAFETY: `sql_ctx` is valid.
        unsafe { ffi::sqlite3_result_double(sql_ctx, n) };
    } else if let Some(bi) = val.as_bigint() {
        let Some(v) = bigint_to_i64(&bi) else {
            return Err(range_error(
                "BigInt return value exceeds SQLite int64 range",
            ));
        };
        // SAFETY: `sql_ctx` is valid.
        unsafe { ffi::sqlite3_result_int64(sql_ctx, v) };
    } else if let Some(s) = val.as_string() {
        let utf8 = s.to_std_string_lossy();
        let len = c_int::try_from(utf8.len())
            .map_err(|_| range_error("SQLite result text exceeds i32 length"))?;
        // SAFETY: `SQLITE_TRANSIENT` copies bytes immediately.
        unsafe {
            ffi::sqlite3_result_text(sql_ctx, utf8.as_ptr().cast(), len, ffi::SQLITE_TRANSIENT());
        }
    } else if let Some(bytes) = crate::encoding::bytes_of(val, cx)? {
        let len = c_int::try_from(bytes.len())
            .map_err(|_| range_error("SQLite result blob exceeds i32 length"))?;
        let ptr = if bytes.is_empty() {
            c"".as_ptr().cast::<c_void>()
        } else {
            bytes.as_ptr().cast::<c_void>()
        };
        // SAFETY: `SQLITE_TRANSIENT` copies bytes immediately.
        unsafe {
            ffi::sqlite3_result_blob(sql_ctx, ptr, len, ffi::SQLITE_TRANSIENT());
        }
    } else {
        return Err(type_error(format!(
            "Unsupported return type from SQLite user function: {}",
            val.type_of()
        )));
    }
    Ok(())
}

fn read_row(
    stmt: *mut ffi::sqlite3_stmt,
    col_names: &[JsString],
    read_bigints: bool,
    return_arrays: bool,
    cx: &mut Context,
) -> JsResult<JsValue> {
    if return_arrays {
        let arr = JsArray::new(cx)?;
        for i in 0..col_names.len() {
            let v = read_column(stmt, i as c_int, read_bigints, cx)?;
            arr.push(v, cx)?;
        }
        return Ok(arr.into());
    }
    // Node 22 `node:sqlite` returns null-prototype objects so column names like `__proto__` are safe.
    let row = JsObject::with_null_proto_in(cx.heap_mut());
    for (i, name) in col_names.iter().enumerate() {
        let v = read_column(stmt, i as c_int, read_bigints, cx)?;
        row.set(name.clone(), v, false, cx)?;
    }
    Ok(row.into())
}

fn column_names(stmt: *mut ffi::sqlite3_stmt) -> Vec<JsString> {
    // SAFETY: `stmt` is live.
    let count = unsafe { ffi::sqlite3_column_count(stmt) };
    let mut names = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for i in 0..count {
        // SAFETY: `stmt` is live and `0 <= i < count`.
        let raw = unsafe { ffi::sqlite3_column_name(stmt, i) };
        let name = if raw.is_null() {
            String::new()
        } else {
            // SAFETY: NUL-terminated UTF-8 string owned by `stmt`.
            unsafe { CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned()
        };
        names.push(JsString::from(name));
    }
    names
}

// ─── Statement Execution Methods ────────────────────────────────────────────────────────────

fn stmt_run(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (db, stmt, read_bigints, allow_bare, allow_unknown) = {
        let b = inner.borrow();
        let (db, stmt) = b.ptr(cx)?;
        (
            db,
            stmt,
            b.read_bigints,
            b.allow_bare_named,
            b.allow_unknown_named,
        )
    };
    bind_params(db, stmt, args, allow_bare, allow_unknown, cx)?;
    let rc = {
        let _guard = ActiveContextGuard::enter(cx);
        // SAFETY: `stmt` is live and bound.
        unsafe { ffi::sqlite3_step(stmt) }
    };
    let pending = take_pending_error();
    reset_stmt(stmt);
    if let Some(err) = pending {
        return Err(err);
    }
    if rc != ffi::SQLITE_DONE && rc != ffi::SQLITE_ROW {
        return Err(sqlite_error(cx, db, rc));
    }
    // SAFETY: `db` is open.
    let changes = unsafe { ffi::sqlite3_changes64(db) };
    let last_rowid = unsafe { ffi::sqlite3_last_insert_rowid(db) };
    let out = object(cx);
    out.set(
        js_string!("changes"),
        int64_to_js(changes, read_bigints)?,
        false,
        cx,
    )?;
    out.set(
        js_string!("lastInsertRowid"),
        int64_to_js(last_rowid, read_bigints)?,
        false,
        cx,
    )?;
    Ok(out.into())
}

fn stmt_get(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (db, stmt, read_bigints, return_arrays, allow_bare, allow_unknown) = {
        let b = inner.borrow();
        let (db, stmt) = b.ptr(cx)?;
        (
            db,
            stmt,
            b.read_bigints,
            b.return_arrays,
            b.allow_bare_named,
            b.allow_unknown_named,
        )
    };
    bind_params(db, stmt, args, allow_bare, allow_unknown, cx)?;
    let rc = {
        let _guard = ActiveContextGuard::enter(cx);
        // SAFETY: `stmt` is live and bound.
        unsafe { ffi::sqlite3_step(stmt) }
    };
    let pending = take_pending_error();
    if let Some(err) = pending {
        reset_stmt(stmt);
        return Err(err);
    }
    let result = match rc {
        ffi::SQLITE_ROW => {
            let names = column_names(stmt);
            read_row(stmt, &names, read_bigints, return_arrays, cx)
        }
        ffi::SQLITE_DONE => Ok(JsValue::undefined()),
        _ => Err(sqlite_error(cx, db, rc)),
    };
    reset_stmt(stmt);
    result
}

fn stmt_all(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (db, stmt, read_bigints, return_arrays, allow_bare, allow_unknown) = {
        let b = inner.borrow();
        let (db, stmt) = b.ptr(cx)?;
        (
            db,
            stmt,
            b.read_bigints,
            b.return_arrays,
            b.allow_bare_named,
            b.allow_unknown_named,
        )
    };
    bind_params(db, stmt, args, allow_bare, allow_unknown, cx)?;
    let names = column_names(stmt);
    let rows = JsArray::new(cx)?;
    loop {
        let rc = {
            let _guard = ActiveContextGuard::enter(cx);
            // SAFETY: `stmt` is live and bound.
            unsafe { ffi::sqlite3_step(stmt) }
        };
        if let Some(err) = take_pending_error() {
            reset_stmt(stmt);
            return Err(err);
        }
        match rc {
            ffi::SQLITE_ROW => match read_row(stmt, &names, read_bigints, return_arrays, cx) {
                Ok(row) => {
                    rows.push(row, cx)?;
                }
                Err(err) => {
                    reset_stmt(stmt);
                    return Err(err);
                }
            },
            ffi::SQLITE_DONE => break,
            _ => {
                reset_stmt(stmt);
                return Err(sqlite_error(cx, db, rc));
            }
        }
    }
    reset_stmt(stmt);
    Ok(rows.into())
}

#[derive(Trace, JsData)]
struct IterState {
    #[boa_heap(ignore)]
    inner: Rc<RefCell<StmtInner>>,
    #[boa_heap(ignore)]
    col_names: Vec<JsString>,
    #[boa_heap(ignore)]
    read_bigints: bool,
    #[boa_heap(ignore)]
    return_arrays: bool,
    #[boa_heap(ignore)]
    done: RefCell<bool>,
}

fn iter_result(value: JsValue, done: bool, cx: &mut Context) -> JsResult<JsValue> {
    let out = object(cx);
    out.set(js_string!("value"), value, false, cx)?;
    out.set(js_string!("done"), done, false, cx)?;
    Ok(out.into())
}

fn stmt_iterate(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let inner = stmt_inner_of(this, cx)?;
    let (db, stmt, read_bigints, return_arrays, allow_bare, allow_unknown) = {
        let b = inner.borrow();
        let (db, stmt) = b.ptr(cx)?;
        (
            db,
            stmt,
            b.read_bigints,
            b.return_arrays,
            b.allow_bare_named,
            b.allow_unknown_named,
        )
    };
    bind_params(db, stmt, args, allow_bare, allow_unknown, cx)?;
    let col_names = column_names(stmt);
    let state_obj = JsObject::from_proto_and_data_in(
        None,
        IterState {
            inner,
            col_names,
            read_bigints,
            return_arrays,
            done: RefCell::new(false),
        },
        cx.heap_mut(),
    );

    let iter = object(cx);
    hidden(&iter, js_string!("__iter"), state_obj, cx)?;
    let next_fn = crate::native::function(cx, "next", 0, |this, _, cx| {
        let holder = this
            .as_object()
            .ok_or_else(|| type_error("not an iterator"))?
            .get(js_string!("__iter"), cx)?
            .as_object()
            .ok_or_else(|| type_error("not an iterator"))?;
        let (inner, names, read_bigints, return_arrays, already_done) = {
            let st = holder
                .downcast_ref::<IterState>()
                .ok_or_else(|| type_error("not an iterator"))?;
            (
                Rc::clone(&st.inner),
                st.col_names.clone(),
                st.read_bigints,
                st.return_arrays,
                *st.done.borrow(),
            )
        };
        if already_done {
            return iter_result(JsValue::undefined(), true, cx);
        }
        let (db, stmt) = inner.borrow().ptr(cx)?;
        let rc = {
            let _guard = ActiveContextGuard::enter(cx);
            // SAFETY: `stmt` is live and active for this iterator.
            unsafe { ffi::sqlite3_step(stmt) }
        };
        if let Some(err) = take_pending_error() {
            reset_stmt(stmt);
            if let Some(st) = holder.downcast_ref::<IterState>() {
                *st.done.borrow_mut() = true;
            }
            return Err(err);
        }
        match rc {
            ffi::SQLITE_ROW => {
                let row = read_row(stmt, &names, read_bigints, return_arrays, cx)?;
                iter_result(row, false, cx)
            }
            ffi::SQLITE_DONE => {
                reset_stmt(stmt);
                if let Some(st) = holder.downcast_ref::<IterState>() {
                    *st.done.borrow_mut() = true;
                }
                iter_result(JsValue::undefined(), true, cx)
            }
            _ => {
                reset_stmt(stmt);
                if let Some(st) = holder.downcast_ref::<IterState>() {
                    *st.done.borrow_mut() = true;
                }
                Err(sqlite_error(cx, db, rc))
            }
        }
    });
    let return_fn = crate::native::function(cx, "return", 0, |this, _, cx| {
        let holder = this
            .as_object()
            .ok_or_else(|| type_error("not an iterator"))?
            .get(js_string!("__iter"), cx)?
            .as_object()
            .ok_or_else(|| type_error("not an iterator"))?;
        if let Some(st) = holder.downcast_ref::<IterState>()
            && !*st.done.borrow()
        {
            *st.done.borrow_mut() = true;
            if let Ok((_, stmt)) = st.inner.borrow().ptr(cx) {
                reset_stmt(stmt);
            }
        }
        iter_result(JsValue::undefined(), true, cx)
    });
    let self_iter =
        crate::native::function(cx, "[Symbol.iterator]", 0, |this, _, _| Ok(this.clone()));
    hidden(&iter, js_string!("next"), next_fn, cx)?;
    hidden(&iter, js_string!("return"), return_fn, cx)?;
    hidden(&iter, boa_engine::JsSymbol::iterator(), self_iter, cx)?;
    Ok(iter.into())
}
