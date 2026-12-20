//! Native `node:sqlite` implementation backed by bundled SQLite (`libsqlite3-sys`).
//!
//! Provides Node 22 compatible `DatabaseSync`, `StatementSync`, `SQLTagStore`, `backup()`, and
//! `constants`, integrated with Verve's zero-trust `Permissions` sandbox and `.asar` VFS.

mod functions;
mod statement;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_int};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use boa_engine::heap::HeapObj;
use boa_engine::{
    Context, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;
use libsqlite3_sys as ffi;

use crate::native::{
    ClassSpec, NewOnly, arg, class, coded_error, hidden, invalid_arg_type, invalid_arg_value,
    js_text, object, range_error, settled, text_of, type_error,
};
use crate::vfs::View;

use self::functions::{
    ActiveContextGuard, RegisteredFn, db_aggregate, db_create_tag_store, db_function,
    take_pending_error,
};
use self::statement::{StmtData, StmtInner, make_statement_class};

pub(super) type DbHandle = Rc<RefCell<DbInner>>;

/// Shared mutable state of a `DatabaseSync` instance.
pub(super) struct DbInner {
    db: *mut ffi::sqlite3,
    stmt_proto: HeapObj,
    location: String,
    is_memory: bool,
    read_only: bool,
    enable_fk: bool,
    enable_dqs: bool,
    allow_extension: bool,
    defensive: bool,
    timeout_ms: c_int,
    read_bigints: bool,
    return_arrays: bool,
    allow_bare_named: bool,
    allow_unknown_named: bool,
    stmts: Vec<Weak<RefCell<StmtInner>>>,
    callbacks: Vec<RegisteredFn>,
    accounted_bytes: usize,
}

impl DbInner {
    /// Syncs this connection's live SQLite native memory usage (page cache, prepared statements,
    /// schema, and lookaside) into `boa_heap`'s thread-local external memory accounting.
    pub(super) fn sync_external_memory(&mut self) {
        let now = if self.db.is_null() {
            0
        } else {
            let mut total = 0usize;
            for op in [
                ffi::SQLITE_DBSTATUS_CACHE_USED,
                ffi::SQLITE_DBSTATUS_STMT_USED,
                ffi::SQLITE_DBSTATUS_SCHEMA_USED,
                ffi::SQLITE_DBSTATUS_LOOKASIDE_USED,
            ] {
                let mut cur: c_int = 0;
                let mut hiw: c_int = 0;
                // SAFETY: `self.db` is an open SQLite handle and out pointers are valid.
                let rc = unsafe { ffi::sqlite3_db_status(self.db, op, &mut cur, &mut hiw, 0) };
                if rc == ffi::SQLITE_OK && cur > 0 {
                    total = total.saturating_add(cur as usize);
                }
            }
            total
        };
        if now > self.accounted_bytes {
            boa_engine::heap::record_external_alloc(now - self.accounted_bytes);
        } else if now < self.accounted_bytes {
            boa_engine::heap::record_external_free(self.accounted_bytes - now);
        }
        self.accounted_bytes = now;
    }
    pub(super) fn open_ptr(&self, cx: &mut Context) -> JsResult<*mut ffi::sqlite3> {
        if self.db.is_null() {
            return Err(coded_error(cx, "database is not open", "ERR_INVALID_STATE"));
        }
        Ok(self.db)
    }

    fn open(&mut self, cx: &mut Context) -> JsResult<()> {
        if !self.db.is_null() {
            return Err(coded_error(
                cx,
                "database is already open",
                "ERR_INVALID_STATE",
            ));
        }
        let open_target = if self.is_memory {
            self.location.clone()
        } else {
            resolve_and_authorize_path(&self.location, self.read_only, cx)?
        };
        let c_path = CString::new(open_target.as_str()).map_err(|_| {
            coded_error(
                cx,
                "Database path must not contain NUL bytes",
                "ERR_INVALID_ARG_VALUE",
            )
        })?;
        let flags = if self.read_only {
            ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_URI
        } else {
            ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_URI
        };
        let mut raw: *mut ffi::sqlite3 = std::ptr::null_mut();
        // SAFETY: `c_path` is NUL-terminated UTF-8 and `raw` receives the opened handle.
        let rc =
            unsafe { ffi::sqlite3_open_v2(c_path.as_ptr(), &mut raw, flags, std::ptr::null()) };
        if rc != ffi::SQLITE_OK {
            let err = sqlite_error(cx, raw, rc);
            if !raw.is_null() {
                // SAFETY: clean up failed handle returned by `sqlite3_open_v2`.
                unsafe {
                    ffi::sqlite3_close(raw);
                }
            }
            return Err(err);
        }
        self.db = raw;

        // Configure connection defaults to match Node 22 `node:sqlite`.
        // SAFETY: `raw` is a freshly opened SQLite handle.
        unsafe {
            ffi::sqlite3_extended_result_codes(raw, 1);
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_ENABLE_FKEY,
                c_int::from(self.enable_fk),
                std::ptr::null_mut::<c_int>(),
            );
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_DQS_DML,
                c_int::from(self.enable_dqs),
                std::ptr::null_mut::<c_int>(),
            );
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_DQS_DDL,
                c_int::from(self.enable_dqs),
                std::ptr::null_mut::<c_int>(),
            );
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_DEFENSIVE,
                c_int::from(self.defensive),
                std::ptr::null_mut::<c_int>(),
            );
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION,
                c_int::from(self.allow_extension),
                std::ptr::null_mut::<c_int>(),
            );
            if self.timeout_ms > 0 {
                ffi::sqlite3_busy_timeout(raw, self.timeout_ms);
            }
        }
        self.sync_external_memory();
        Ok(())
    }

    fn close_internal(&mut self) {
        if self.db.is_null() {
            self.sync_external_memory();
            return;
        }
        for weak in self.stmts.drain(..) {
            if let Some(stmt) = weak.upgrade() {
                stmt.borrow_mut().finalize();
            }
        }
        // SAFETY: all live statements owned by this connection have been finalized above.
        unsafe {
            ffi::sqlite3_close(self.db);
        }
        self.db = std::ptr::null_mut();
        self.callbacks.clear();
        self.sync_external_memory();
    }
}

impl Drop for DbInner {
    fn drop(&mut self) {
        self.close_internal();
    }
}

/// GC-traced wrapper owning the [`DbHandle`] attached to a `DatabaseSync` JS instance.
#[derive(JsData)]
pub(super) struct DbData {
    inner: DbHandle,
}

// SAFETY: traces every GC handle stored inside `DbInner` (`stmt_proto` and user callbacks).
impl Trace for DbData {
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        let inner = self.inner.borrow();
        inner.stmt_proto.trace(visitor);
        for cb in &inner.callbacks {
            cb.trace(visitor);
        }
    }
}

trait DbHandleExt {
    fn open_ptr(&self, cx: &mut Context) -> JsResult<*mut ffi::sqlite3>;
    fn push_callback(&self, cb: RegisteredFn);
}

impl DbHandleExt for DbHandle {
    fn open_ptr(&self, cx: &mut Context) -> JsResult<*mut ffi::sqlite3> {
        self.borrow().open_ptr(cx)
    }

    fn push_callback(&self, cb: RegisteredFn) {
        self.borrow_mut().callbacks.push(cb);
    }
}

/// Builds a Node 22 compatible `ERR_SQLITE_ERROR` carrying `errcode` and `errstr`.
pub(super) fn sqlite_error(cx: &mut Context, db: *mut ffi::sqlite3, fallback_rc: c_int) -> JsError {
    let (errcode, msg) = if !db.is_null() {
        // SAFETY: `db` is a valid SQLite handle.
        let code = unsafe { ffi::sqlite3_extended_errcode(db) };
        let ptr = unsafe { ffi::sqlite3_errmsg(db) };
        let text = if ptr.is_null() {
            sqlite_errstr(code)
        } else {
            // SAFETY: NUL-terminated UTF-8 owned by `db`.
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        };
        (if code != 0 { code } else { fallback_rc }, text)
    } else {
        (fallback_rc, sqlite_errstr(fallback_rc))
    };
    let errstr = sqlite_errstr(errcode);
    let err = JsNativeError::error().with_message(msg).into_opaque(cx);
    let _ = err.set(js_string!("code"), js_text("ERR_SQLITE_ERROR"), false, cx);
    let _ = err.set(js_string!("errcode"), f64::from(errcode), false, cx);
    let _ = err.set(js_string!("errstr"), js_text(&errstr), false, cx);
    JsError::from_opaque(err.into())
}

fn sqlite_errstr(rc: c_int) -> String {
    // SAFETY: `sqlite3_errstr` always returns a static NUL-terminated ASCII string.
    let ptr = unsafe { ffi::sqlite3_errstr(rc) };
    if ptr.is_null() {
        format!("SQLite error {rc}")
    } else {
        // SAFETY: static NUL-terminated string from SQLite.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Extracts a filesystem path string from a `string`, `URL` (`file:`), or `Buffer`/`Uint8Array`.
fn location_from_js(val: &JsValue, arg_name: &str, cx: &mut Context) -> JsResult<String> {
    if val.is_string() {
        return text_of(val, cx);
    }
    if let Some(bytes) = crate::encoding::bytes_of(val, cx)? {
        return String::from_utf8(bytes)
            .map_err(|_| invalid_arg_value(cx, arg_name, val, "must be valid UTF-8"));
    }
    if let Some(obj) = val.as_object() {
        let href = obj.get(js_string!("href"), cx)?;
        if href.is_string() {
            let href_str = text_of(&href, cx)?;
            let parsed = url::Url::parse(&href_str)
                .map_err(|_| invalid_arg_value(cx, arg_name, val, "must be a valid file: URL"))?;
            if parsed.scheme() != "file" {
                return Err(coded_error(
                    cx,
                    "The URL must be of scheme file",
                    "ERR_INVALID_URL_SCHEME",
                ));
            }
            let path = parsed
                .to_file_path()
                .map_err(|()| invalid_arg_value(cx, arg_name, val, "cannot convert URL to path"))?;
            return Ok(path.to_string_lossy().into_owned());
        }
    }
    Err(invalid_arg_type(
        cx,
        arg_name,
        "of type string, Buffer, or URL",
        val,
    ))
}

fn is_memory_location(loc: &str) -> bool {
    loc.is_empty()
        || loc == ":memory:"
        || (loc.starts_with("file:")
            && (loc.contains("mode=memory") || loc.starts_with("file::memory:")))
}

/// Enforces Verve's filesystem permissions and `.asar` VFS semantics before SQLite opens a file.
fn resolve_and_authorize_path(
    location: &str,
    read_only: bool,
    cx: &mut Context,
) -> JsResult<String> {
    let raw_path = if location.starts_with("file:") {
        let parsed = url::Url::parse(location)
            .map_err(|_| coded_error(cx, "Invalid SQLite file URI", "ERR_INVALID_ARG_VALUE"))?;
        parsed
            .to_file_path()
            .map_err(|()| coded_error(cx, "Invalid SQLite file URI", "ERR_INVALID_ARG_VALUE"))?
    } else {
        PathBuf::from(location)
    };

    crate::permission::read(cx, &raw_path)?;
    if !read_only {
        crate::permission::write(cx, &raw_path)?;
    }

    let view = View::of(cx);
    if !read_only && let Some(err) = view.write_denied(&raw_path) {
        return Err(coded_error(
            cx,
            &format!("Cannot open read-write SQLite database inside archive: {err}"),
            "ERR_SQLITE_ERROR",
        ));
    }
    if let Some(materialized) = view.materialize(&raw_path) {
        let real = materialized.map_err(|err| {
            coded_error(
                cx,
                &format!(
                    "Cannot access SQLite database '{}': {err}",
                    raw_path.display()
                ),
                "ERR_SQLITE_ERROR",
            )
        })?;
        return Ok(real.to_string_lossy().into_owned());
    }
    Ok(location.to_owned())
}

pub(super) fn db_data_of(this: &JsValue, cx: &mut Context) -> JsResult<DbHandle> {
    let Some(obj) = this.as_object() else {
        return Err(type_error("receiver is not a DatabaseSync"));
    };
    let handle = obj.get(js_string!("__db"), cx)?;
    let Some(holder) = handle.as_object() else {
        return Err(type_error("receiver is not a DatabaseSync"));
    };
    let data = holder
        .downcast_ref::<DbData>()
        .ok_or_else(|| type_error("receiver is not a DatabaseSync"))?;
    Ok(Rc::clone(&data.inner))
}

pub(super) fn prepare_statement_object(
    db: &DbHandle,
    sql: &str,
    cx: &mut Context,
) -> JsResult<JsObject> {
    let (raw_db, stmt_proto, read_bigints, return_arrays, allow_bare, allow_unknown) = {
        let b = db.borrow();
        let raw_db = b.open_ptr(cx)?;
        (
            raw_db,
            b.stmt_proto.to_js_object(),
            b.read_bigints,
            b.return_arrays,
            b.allow_bare_named,
            b.allow_unknown_named,
        )
    };
    let bytes = sql.as_bytes();
    let len = c_int::try_from(bytes.len())
        .map_err(|_| range_error("SQL statement exceeds i32 length"))?;
    let mut raw_stmt: *mut ffi::sqlite3_stmt = std::ptr::null_mut();
    // SAFETY: `raw_db` is open and `bytes` is valid UTF-8 for `len` bytes.
    let rc = unsafe {
        ffi::sqlite3_prepare_v2(
            raw_db,
            bytes.as_ptr().cast(),
            len,
            &mut raw_stmt,
            std::ptr::null_mut(),
        )
    };
    if rc != ffi::SQLITE_OK {
        return Err(sqlite_error(cx, raw_db, rc));
    }
    if raw_stmt.is_null() {
        return Err(coded_error(
            cx,
            "SQL statement is empty",
            "ERR_SQLITE_ERROR",
        ));
    }

    let inner = Rc::new(RefCell::new(StmtInner::new(
        Rc::clone(db),
        raw_stmt,
        read_bigints,
        return_arrays,
        allow_bare,
        allow_unknown,
    )));
    {
        let mut b = db.borrow_mut();
        // Prune dropped statements opportunistically to keep the list bounded.
        if b.stmts.len() >= 64 {
            b.stmts.retain(|w| w.strong_count() > 0);
        }
        b.stmts.push(Rc::downgrade(&inner));
        b.sync_external_memory();
    }

    let stmt_obj = JsObject::from_proto_and_data_in(None, StmtData::new(inner), cx.heap_mut());
    let wrapper = object(cx);
    wrapper.set_prototype_in(Some(stmt_proto), cx.heap_mut());
    hidden(&wrapper, js_string!("__stmt"), stmt_obj, cx)?;
    Ok(wrapper)
}

fn opt_bool(opts: &JsValue, key: &str, default: bool, cx: &mut Context) -> JsResult<bool> {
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

fn opt_timeout(opts: &JsValue, cx: &mut Context) -> JsResult<c_int> {
    let Some(obj) = opts.as_object() else {
        return Ok(0);
    };
    let val = obj.get(js_string!("timeout"), cx)?;
    if val.is_undefined() {
        return Ok(0);
    }
    let Some(n) = val.as_number() else {
        return Err(invalid_arg_type(
            cx,
            "options.timeout",
            "of type number",
            &val,
        ));
    };
    if !n.is_finite() || n.fract() != 0.0 || n < 0.0 || n > f64::from(c_int::MAX) {
        return Err(range_error(
            "options.timeout must be a non-negative 32-bit integer",
        ));
    }
    Ok(n as c_int)
}

// ─── DatabaseSync Methods ───────────────────────────────────────────────────────────────────

fn db_open(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    db.borrow_mut().open(cx)?;
    Ok(JsValue::undefined())
}

fn db_close(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    if db.borrow().db.is_null() {
        return Err(coded_error(cx, "database is not open", "ERR_INVALID_STATE"));
    }
    db.borrow_mut().close_internal();
    Ok(JsValue::undefined())
}

fn db_dispose(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    if let Ok(db) = db_data_of(this, cx) {
        db.borrow_mut().close_internal();
    }
    Ok(JsValue::undefined())
}

fn db_is_open(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    Ok(JsValue::from(!db.borrow().db.is_null()))
}

fn db_is_transaction(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let raw = db.open_ptr(cx)?;
    // SAFETY: `raw` is open; `sqlite3_get_autocommit` returns 0 when inside an explicit txn.
    let in_tx = unsafe { ffi::sqlite3_get_autocommit(raw) } == 0;
    Ok(JsValue::from(in_tx))
}

fn db_location(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let raw = db.open_ptr(cx)?;
    let name_val = arg(args, 0);
    let db_name = if name_val.is_undefined() {
        "main".to_owned()
    } else if name_val.is_string() {
        text_of(&name_val, cx)?
    } else {
        return Err(invalid_arg_type(cx, "dbName", "of type string", &name_val));
    };
    let c_name = CString::new(db_name)
        .map_err(|_| invalid_arg_value(cx, "dbName", &name_val, "must not contain NUL bytes"))?;
    // SAFETY: `raw` is open and `c_name` is NUL-terminated.
    let ptr = unsafe { ffi::sqlite3_db_filename(raw, c_name.as_ptr()) };
    if ptr.is_null() {
        return Ok(JsValue::null());
    }
    // SAFETY: NUL-terminated UTF-8 string owned by SQLite.
    let path = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    if path.is_empty() {
        Ok(JsValue::null())
    } else {
        Ok(js_text(&path))
    }
}

fn db_exec(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let sql_val = arg(args, 0);
    if !sql_val.is_string() {
        return Err(invalid_arg_type(cx, "sql", "of type string", &sql_val));
    }
    let sql = text_of(&sql_val, cx)?;
    let c_sql = CString::new(sql)
        .map_err(|_| invalid_arg_value(cx, "sql", &sql_val, "must not contain NUL bytes"))?;
    let raw = db.open_ptr(cx)?;
    let mut err_msg: *mut std::ffi::c_char = std::ptr::null_mut();
    let rc = {
        let _guard = ActiveContextGuard::enter(cx);
        // SAFETY: `raw` is open and `c_sql` is NUL-terminated.
        unsafe {
            ffi::sqlite3_exec(
                raw,
                c_sql.as_ptr(),
                None,
                std::ptr::null_mut(),
                &mut err_msg,
            )
        }
    };
    if !err_msg.is_null() {
        // SAFETY: error string allocated by `sqlite3_exec` must be freed via `sqlite3_free`.
        unsafe {
            ffi::sqlite3_free(err_msg.cast());
        }
    }
    if let Some(err) = take_pending_error() {
        return Err(err);
    }
    if rc != ffi::SQLITE_OK {
        db.borrow_mut().sync_external_memory();
        return Err(sqlite_error(cx, raw, rc));
    }
    db.borrow_mut().sync_external_memory();
    Ok(JsValue::undefined())
}

fn db_prepare(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let sql_val = arg(args, 0);
    if !sql_val.is_string() {
        return Err(invalid_arg_type(cx, "sql", "of type string", &sql_val));
    }
    let sql = text_of(&sql_val, cx)?;
    let stmt = prepare_statement_object(&db, &sql, cx)?;
    Ok(stmt.into())
}

fn db_enable_defensive(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let val = arg(args, 0);
    let Some(active) = val.as_boolean() else {
        return Err(invalid_arg_type(cx, "active", "of type boolean", &val));
    };
    let raw = db.open_ptr(cx)?;
    // SAFETY: `raw` is open.
    let rc = unsafe {
        ffi::sqlite3_db_config(
            raw,
            ffi::SQLITE_DBCONFIG_DEFENSIVE,
            c_int::from(active),
            std::ptr::null_mut::<c_int>(),
        )
    };
    if rc != ffi::SQLITE_OK {
        return Err(sqlite_error(cx, raw, rc));
    }
    db.borrow_mut().defensive = active;
    Ok(JsValue::undefined())
}

fn db_enable_load_extension(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    let val = arg(args, 0);
    let Some(allow) = val.as_boolean() else {
        return Err(invalid_arg_type(cx, "allow", "of type boolean", &val));
    };
    if allow && !db.borrow().allow_extension {
        return Err(coded_error(
            cx,
            "Cannot enable extension loading because allowExtension was not enabled when opening the database",
            "ERR_INVALID_STATE",
        ));
    }
    if allow && !crate::addon::allowed(cx) {
        return Err(coded_error(
            cx,
            "Cannot load SQLite extensions without --allow-addons permission",
            "ERR_ACCESS_DENIED",
        ));
    }
    let raw = db.open_ptr(cx)?;
    // SAFETY: `raw` is open.
    let rc = unsafe {
        ffi::sqlite3_db_config(
            raw,
            ffi::SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION,
            c_int::from(allow),
            std::ptr::null_mut::<c_int>(),
        )
    };
    if rc != ffi::SQLITE_OK {
        db.borrow_mut().sync_external_memory();
        return Err(sqlite_error(cx, raw, rc));
    }
    db.borrow_mut().sync_external_memory();
    Ok(JsValue::undefined())
}

fn db_load_extension(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let db = db_data_of(this, cx)?;
    if !db.borrow().allow_extension {
        return Err(coded_error(
            cx,
            "Cannot load extension because allowExtension is disabled",
            "ERR_INVALID_STATE",
        ));
    }
    if !crate::addon::allowed(cx) {
        return Err(coded_error(
            cx,
            "Cannot load SQLite extensions without --allow-addons permission",
            "ERR_ACCESS_DENIED",
        ));
    }
    let path_val = arg(args, 0);
    let path_str = location_from_js(&path_val, "path", cx)?;
    crate::permission::read(cx, Path::new(&path_str))?;
    let c_path = CString::new(path_str)
        .map_err(|_| invalid_arg_value(cx, "path", &path_val, "must not contain NUL bytes"))?;
    let raw = db.open_ptr(cx)?;
    let mut err_msg: *mut std::ffi::c_char = std::ptr::null_mut();
    // SAFETY: `raw` is open and `c_path` is NUL-terminated.
    let rc = unsafe {
        ffi::sqlite3_load_extension(raw, c_path.as_ptr(), std::ptr::null(), &mut err_msg)
    };
    if rc != ffi::SQLITE_OK {
        let msg = if err_msg.is_null() {
            sqlite_errstr(rc)
        } else {
            // SAFETY: NUL-terminated error allocated by SQLite.
            let s = unsafe { CStr::from_ptr(err_msg) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: freeing SQLite-allocated error string.
            unsafe { ffi::sqlite3_free(err_msg.cast()) };
            s
        };
        return Err(coded_error(cx, &msg, "ERR_SQLITE_ERROR"));
    }
    Ok(JsValue::undefined())
}

fn db_session_unavailable(_: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Err(coded_error(
        cx,
        "SQLite Session/changeset API is not enabled in this build",
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
    ))
}

// ─── backup(sourceDb, destination[, options]) ───────────────────────────────────────────────

fn backup_fn(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let outcome = backup_impl(args, cx);
    settled(outcome, cx)
}

fn backup_impl(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let src_val = arg(args, 0);
    let src_db = db_data_of(&src_val, cx)
        .map_err(|_| invalid_arg_type(cx, "sourceDb", "an instance of DatabaseSync", &src_val))?;
    let src_raw = src_db.open_ptr(cx)?;

    let dest_val = arg(args, 1);
    let dest_loc = location_from_js(&dest_val, "path", cx)?;
    let dest_open = if is_memory_location(&dest_loc) {
        dest_loc
    } else {
        resolve_and_authorize_path(&dest_loc, false, cx)?
    };
    let c_dest = CString::new(dest_open.as_str())
        .map_err(|_| invalid_arg_value(cx, "path", &dest_val, "must not contain NUL bytes"))?;

    let opts = arg(args, 2);
    let mut rate: c_int = 100;
    let mut source_name = "main".to_owned();
    let mut target_name = "main".to_owned();
    let mut progress_cb: Option<JsObject> = None;

    if let Some(opts_obj) = opts.as_object() {
        let rate_v = opts_obj.get(js_string!("rate"), cx)?;
        if !rate_v.is_undefined() {
            let Some(n) = rate_v.as_number() else {
                return Err(invalid_arg_type(
                    cx,
                    "options.rate",
                    "of type number",
                    &rate_v,
                ));
            };
            if !n.is_finite() || n.fract() != 0.0 || n < 1.0 || n > f64::from(c_int::MAX) {
                return Err(range_error(
                    "options.rate must be a positive 32-bit integer",
                ));
            }
            rate = n as c_int;
        }
        let src_n = opts_obj.get(js_string!("source"), cx)?;
        if !src_n.is_undefined() {
            if !src_n.is_string() {
                return Err(invalid_arg_type(
                    cx,
                    "options.source",
                    "of type string",
                    &src_n,
                ));
            }
            source_name = text_of(&src_n, cx)?;
        }
        let tgt_n = opts_obj.get(js_string!("target"), cx)?;
        if !tgt_n.is_undefined() {
            if !tgt_n.is_string() {
                return Err(invalid_arg_type(
                    cx,
                    "options.target",
                    "of type string",
                    &tgt_n,
                ));
            }
            target_name = text_of(&tgt_n, cx)?;
        }
        let prog_v = opts_obj.get(js_string!("progress"), cx)?;
        if !prog_v.is_undefined() {
            progress_cb = Some(prog_v.as_object().filter(|o| o.is_callable()).ok_or_else(
                || invalid_arg_type(cx, "options.progress", "of type function", &prog_v),
            )?);
        }
    }

    let c_src_name = CString::new(source_name).map_err(|_| {
        coded_error(
            cx,
            "options.source must not contain NUL bytes",
            "ERR_INVALID_ARG_VALUE",
        )
    })?;
    let c_tgt_name = CString::new(target_name).map_err(|_| {
        coded_error(
            cx,
            "options.target must not contain NUL bytes",
            "ERR_INVALID_ARG_VALUE",
        )
    })?;

    let mut dest_raw: *mut ffi::sqlite3 = std::ptr::null_mut();
    // SAFETY: opening destination SQLite database for backup.
    let open_rc = unsafe {
        ffi::sqlite3_open_v2(
            c_dest.as_ptr(),
            &mut dest_raw,
            ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_URI,
            std::ptr::null(),
        )
    };
    if open_rc != ffi::SQLITE_OK {
        let err = sqlite_error(cx, dest_raw, open_rc);
        if !dest_raw.is_null() {
            // SAFETY: clean up failed handle.
            unsafe { ffi::sqlite3_close(dest_raw) };
        }
        return Err(err);
    }

    // SAFETY: both `dest_raw` and `src_raw` are open SQLite connections.
    let backup = unsafe {
        ffi::sqlite3_backup_init(dest_raw, c_tgt_name.as_ptr(), src_raw, c_src_name.as_ptr())
    };
    if backup.is_null() {
        let err = sqlite_error(cx, dest_raw, ffi::SQLITE_ERROR);
        // SAFETY: close destination connection before returning.
        unsafe { ffi::sqlite3_close(dest_raw) };
        return Err(err);
    }

    let mut total_pages: c_int;
    let mut step_err: Option<JsError> = None;
    loop {
        // SAFETY: `backup` is valid until `sqlite3_backup_finish`.
        let rc = unsafe { ffi::sqlite3_backup_step(backup, rate) };
        // SAFETY: valid while `backup` is open.
        total_pages = unsafe { ffi::sqlite3_backup_pagecount(backup) };
        let remaining = unsafe { ffi::sqlite3_backup_remaining(backup) };

        if rc == ffi::SQLITE_OK
            || rc == ffi::SQLITE_BUSY
            || rc == ffi::SQLITE_LOCKED
            || rc == ffi::SQLITE_DONE
        {
            if let Some(cb) = &progress_cb {
                let info = object(cx);
                let _ = info.set(js_string!("totalPages"), f64::from(total_pages), false, cx);
                let _ = info.set(
                    js_string!("remainingPages"),
                    f64::from(remaining),
                    false,
                    cx,
                );
                if let Err(err) = cb.call(&JsValue::undefined(), &[info.into()], cx) {
                    step_err = Some(err);
                    break;
                }
            }
            if rc == ffi::SQLITE_DONE {
                break;
            }
            if rc == ffi::SQLITE_BUSY || rc == ffi::SQLITE_LOCKED {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        } else {
            step_err = Some(sqlite_error(cx, dest_raw, rc));
            break;
        }
    }

    // SAFETY: always finish backup and close destination database.
    let finish_rc = unsafe { ffi::sqlite3_backup_finish(backup) };
    let final_err = step_err.or_else(|| {
        if finish_rc != ffi::SQLITE_OK {
            Some(sqlite_error(cx, dest_raw, finish_rc))
        } else {
            None
        }
    });
    // SAFETY: `backup` has been finished above.
    unsafe { ffi::sqlite3_close(dest_raw) };

    if let Some(err) = final_err {
        return Err(err);
    }
    Ok(JsValue::from(f64::from(total_pages)))
}

// ─── Module Entry ───────────────────────────────────────────────────────────────────────────

const DB_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("open", 0, db_open),
    ("close", 0, db_close),
    ("exec", 1, db_exec),
    ("prepare", 1, db_prepare),
    ("location", 0, db_location),
    ("function", 2, db_function),
    ("aggregate", 2, db_aggregate),
    ("createTagStore", 0, db_create_tag_store),
    ("enableDefensive", 1, db_enable_defensive),
    ("enableLoadExtension", 1, db_enable_load_extension),
    ("loadExtension", 1, db_load_extension),
    ("createSession", 0, db_session_unavailable),
    ("applyChangeset", 1, db_session_unavailable),
];

const DB_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    ("isOpen", db_is_open, None),
    ("isTransaction", db_is_transaction, None),
];

/// Builds the `node:sqlite` module object.
pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let (stmt_class, stmt_proto) = make_statement_class(context)?;
    let stmt_proto_holder = HeapObj::from_js_object(stmt_proto);

    let (db_class, db_proto) = class(
        context,
        ClassSpec {
            name: "DatabaseSync",
            length: 1,
            init: |target, args, cx| {
                let loc_val = arg(args, 0);
                let location = location_from_js(&loc_val, "location", cx)?;
                let opts = arg(args, 1);
                if !opts.is_undefined() && !opts.is_object() {
                    return Err(invalid_arg_type(
                        cx,
                        "options",
                        "an instance of Object",
                        &opts,
                    ));
                }
                let open_now = opt_bool(&opts, "open", true, cx)?;
                let read_only = opt_bool(&opts, "readOnly", false, cx)?;
                let enable_fk = opt_bool(&opts, "enableForeignKeyConstraints", true, cx)?;
                let enable_dqs = opt_bool(&opts, "enableDoubleQuotedStringLiterals", false, cx)?;
                let allow_extension = opt_bool(&opts, "allowExtension", false, cx)?;
                let defensive = opt_bool(&opts, "defensive", true, cx)?;
                let timeout_ms = opt_timeout(&opts, cx)?;
                let read_bigints = opt_bool(&opts, "readBigInts", false, cx)?;
                let return_arrays = opt_bool(&opts, "returnArrays", false, cx)?;
                let allow_bare_named = opt_bool(&opts, "allowBareNamedParameters", true, cx)?;
                let allow_unknown_named =
                    opt_bool(&opts, "allowUnknownNamedParameters", false, cx)?;

                if allow_extension && !crate::addon::allowed(cx) {
                    return Err(coded_error(
                        cx,
                        "Cannot enable SQLite allowExtension without --allow-addons permission",
                        "ERR_ACCESS_DENIED",
                    ));
                }

                let proto_val = target.get(js_string!("__stmt_proto"), cx)?;
                let stmt_proto = proto_val
                    .as_object()
                    .ok_or_else(|| type_error("missing StatementSync prototype"))?;

                let is_memory = is_memory_location(&location);
                let mut inner = DbInner {
                    db: std::ptr::null_mut(),
                    stmt_proto: HeapObj::from_js_object(stmt_proto),
                    location,
                    is_memory,
                    read_only,
                    enable_fk,
                    enable_dqs,
                    allow_extension,
                    defensive,
                    timeout_ms,
                    read_bigints,
                    return_arrays,
                    allow_bare_named,
                    allow_unknown_named,
                    stmts: Vec::new(),
                    callbacks: Vec::new(),
                    accounted_bytes: 0,
                };
                if open_now {
                    inner.open(cx)?;
                }
                let handle = Rc::new(RefCell::new(inner));
                let holder =
                    JsObject::from_proto_and_data_in(None, DbData { inner: handle }, cx.heap_mut());
                hidden(target, js_string!("__db"), holder, cx)?;
                Ok(())
            },
            methods: DB_METHODS,
            accessors: DB_ACCESSORS,
            new_only: Some(NewOnly::Class),
            ..ClassSpec::default()
        },
    )?;

    hidden(
        &db_proto,
        js_string!("__stmt_proto"),
        stmt_proto_holder.to_js_object(),
        context,
    )?;
    let dispose_fn = crate::native::function(context, "[Symbol.dispose]", 0, db_dispose);
    hidden(
        &db_proto,
        boa_engine::JsSymbol::dispose(),
        dispose_fn,
        context,
    )?;

    let (session_class, _) = class(
        context,
        ClassSpec {
            name: "Session",
            length: 0,
            init: |_, _, _| Err(type_error("Illegal constructor")),
            new_only: Some(NewOnly::Class),
            ..ClassSpec::default()
        },
    )?;

    let out = object(context);
    out.set(js_string!("DatabaseSync"), db_class, false, context)?;
    out.set(js_string!("StatementSync"), stmt_class, false, context)?;
    out.set(js_string!("Session"), session_class, false, context)?;
    let backup = crate::native::function(context, "backup", 2, backup_fn);
    out.set(js_string!("backup"), backup, false, context)?;

    let constants = object(context);
    for (name, value) in [
        ("SQLITE_CHANGESET_OMIT", 0),
        ("SQLITE_CHANGESET_REPLACE", 1),
        ("SQLITE_CHANGESET_ABORT", 2),
        ("SQLITE_CHANGESET_DATA", 1),
        ("SQLITE_CHANGESET_NOTFOUND", 2),
        ("SQLITE_CHANGESET_CONFLICT", 3),
        ("SQLITE_CHANGESET_CONSTRAINT", 4),
        ("SQLITE_CHANGESET_FOREIGN_KEY", 5),
    ] {
        constants.set(JsString::from(name), value, false, context)?;
    }
    out.set(js_string!("constants"), constants, false, context)?;
    Ok(out.into())
}
