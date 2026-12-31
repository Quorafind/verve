//! `IDBFactory`, `IDBDatabase`, `IDBTransaction`, and `IDBVersionChangeEvent`.

use std::cmp::Ordering;

use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction,
    heap::HeapObj,
    js_string,
    native_function::NativeFunctionPointer,
    object::{
        FunctionObjectBuilder,
        builtins::{JsArray, JsPromise},
    },
    property::PropertyDescriptor,
};

use super::key::{key_path_of, require_key};
use super::request::{abort, answer, check_done, fire, new_request, task};
use super::storage::{Job, Mode, Store, Transaction};
use super::store_cursor::store_object;
use super::{
    DbKey, current_origin, decode_origin, dom_error, encode_origin, hidden_number, hidden_text,
    idb, make_interface, with_proto,
};
use crate::native::{arg, arg_text, get, hidden, js_text, lazy_global, list_from, object, text_of};

// ─── IDBFactory and IDBVersionChangeEvent ───────────────────────────────────────────────────

fn open(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = arg_text(args, 0, context)?;
    let asked = arg(args, 1);
    let asked = if asked.is_undefined() {
        None
    } else {
        Some(asked.to_number(context)? as u64)
    };
    let request = new_request(context, JsValue::null(), None, "IDBOpenDBRequest")?;
    for handler in ["onupgradeneeded", "onblocked"] {
        request.set(JsString::from(handler), JsValue::null(), false, context)?;
    }
    let origin = current_origin(context);
    let key = DbKey::new(origin, name.clone());
    let current = {
        let holder = idb(context);
        let mut state = holder.idb.borrow_mut();
        state.refresh_from_backend(&key);
        state.database(&key).map(|db| db.version)
    };
    let version = asked.unwrap_or(current.unwrap_or(1)).max(1);
    if current.is_some_and(|c| version < c) {
        answer(
            context,
            &request,
            None,
            Err((
                "VersionError".into(),
                format!(
                    "The requested version ({version}) is less than the existing version ({}).",
                    current.unwrap_or(0)
                ),
            )),
        )?;
        return Ok(request.into());
    }
    let upgrade = current.is_none_or(|c| version > c);
    let old = current.unwrap_or(0);
    let db_object = database_object(context, &key)?;
    request.set(js_string!("result"), db_object.clone(), false, context)?;
    if !upgrade {
        answer(context, &request, None, Ok(db_object.into()))?;
        return Ok(request.into());
    }
    // A version change: the database made or brought up, inside an upgrade transaction.
    let (tx_id, before) = {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        let before = state.database(&key).cloned();
        let db = state.databases.entry(key.clone()).or_default();
        db.version = version;
        let id = state.id();
        (id, before)
    };
    let tx_object = transaction_object(context, tx_id, &db_object, "versionchange")?;
    idb(context).idb.borrow_mut().transactions.insert(
        tx_id,
        Transaction {
            db: key,
            mode: Mode::VersionChange,
            stores: Vec::new(),
            object: tx_object.clone(),
            pending: 1,
            finished: false,
            before: Some(before.unwrap_or_default()),
            undo: Vec::new(),
            open_request: Some(request.clone()),
            checking: false,
        },
    );
    request.set(js_string!("transaction"), tx_object, false, context)?;
    task(
        context,
        NativeFunction::from_copy_closure_with_captures(
            |_, _, (request, tx, old, new): &(HeapObj, f64, f64, f64), cx| {
                let request = &request.to_js_object();
                let tx = *tx as u32;
                request.set(js_string!("readyState"), js_string!("done"), false, cx)?;
                fire(
                    request,
                    "upgradeneeded",
                    &[("oldVersion", (*old).into()), ("newVersion", (*new).into())],
                    cx,
                );
                if let Some(t) = idb(cx).idb.borrow_mut().transactions.get_mut(&tx) {
                    t.pending = t.pending.saturating_sub(1);
                }
                check_done(cx, tx).map(|_| JsValue::undefined())
            },
            (
                HeapObj::from(request.clone()),
                f64::from(tx_id),
                old as f64,
                version as f64,
            ),
        ),
    )?;
    Ok(request.into())
}

fn delete_database(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = arg_text(args, 0, context)?;
    let key = DbKey::new(current_origin(context), name);
    let request = new_request(context, JsValue::null(), None, "IDBOpenDBRequest")?;
    {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        state.databases.remove(&key);
        state.dirty.remove(&key);
        if let Some(backend) = state.backend.as_ref() {
            if !key.origin.is_opaque() {
                backend.delete(&key.origin, &key.name);
            }
        } else if let Some(file) = state.file(&key.name) {
            // Through the writer when there is one, so a write of it it has yet to do does not
            // put the file back.
            let queued = state
                .writer
                .as_ref()
                .is_some_and(|writer| writer.to.send(Job::Remove(file.clone())).is_ok());
            if !queued {
                let _ = std::fs::remove_file(file);
            }
        }
    }
    answer(context, &request, None, Ok(JsValue::undefined()))?;
    Ok(request.into())
}

fn build_version_change_event(context: &mut Context) -> JsResult<JsValue> {
    let classes = crate::dom_events::classes(context)?;
    let (event_ctor, event_proto) = classes.event;
    let prototype = object(context);
    prototype.set_prototype_in(Some(event_proto), context.heap_mut());
    let realm = context.realm().clone();
    let ctor: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, args, (event_ctor, prototype): &(HeapObj, HeapObj), cx| {
                let kind = arg_text(args, 0, cx)?;
                let init = arg(args, 1);
                let ev = event_ctor.to_js_object().construct(
                    &[js_text(&kind), init.clone()],
                    None,
                    cx,
                )?;
                ev.set_prototype_in(Some(prototype.to_js_object()), cx.heap_mut());
                let old_v = get(&init, "oldVersion", cx)?;
                let new_v = get(&init, "newVersion", cx)?;
                let old_num = if old_v.is_undefined() {
                    0.0
                } else {
                    old_v.to_number(cx)?
                };
                let new_val = if new_v.is_undefined() || new_v.is_null() {
                    JsValue::null()
                } else {
                    new_v.to_number(cx)?.into()
                };
                ev.set(js_string!("oldVersion"), old_num, false, cx)?;
                ev.set(js_string!("newVersion"), new_val, false, cx)?;
                Ok(ev.into())
            },
            (
                HeapObj::from(event_ctor.clone()),
                HeapObj::from(prototype.clone()),
            ),
        ),
    )
    .name(js_string!("IDBVersionChangeEvent"))
    .length(1)
    .constructor(true)
    .build_in(context.heap_mut())
    .into();
    ctor.set_prototype_in(Some(event_ctor), context.heap_mut());
    hidden(&prototype, js_string!("constructor"), ctor.clone(), context)?;
    ctor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    Ok(ctor.into())
}

/// Lazily installs `IDBVersionChangeEvent`, `IDBFactory`, and the global `indexedDB` instance.
pub(super) fn install_factory_and_events(context: &mut Context) -> JsResult<()> {
    lazy_global(context, "IDBVersionChangeEvent", build_version_change_event)?;
    lazy_global(context, "IDBFactory", |cx| {
        Ok(make_interface(cx, "IDBFactory", None, FACTORY_METHODS, &[])?.into())
    })?;
    lazy_global(context, "indexedDB", |cx| {
        Ok(with_proto(cx, "IDBFactory").into())
    })
}

const FACTORY_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("open", 2, open),
    ("deleteDatabase", 1, delete_database),
    ("cmp", 2, |_, args, cx| {
        let a = require_key(&arg(args, 0), cx)?;
        let b = require_key(&arg(args, 1), cx)?;
        Ok(match a.cmp(&b) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
        .into())
    }),
    ("databases", 0, |_, _, cx| {
        let origin = current_origin(cx);
        let names: Vec<(String, u64)> = {
            let holder = idb(cx);
            let mut state = holder.idb.borrow_mut();
            let mut listed = std::collections::BTreeMap::<String, u64>::new();
            if let Some(backend) = state.backend.as_ref() {
                if !origin.is_opaque() {
                    for (name, version) in backend.list(&origin) {
                        listed.insert(name, version);
                    }
                    for tx in state.transactions.values() {
                        if !tx.finished
                            && tx.mode == Mode::VersionChange
                            && tx.db.origin == origin
                            && let Some(db) = state.databases.get(&tx.db)
                        {
                            listed.insert(tx.db.name.clone(), db.version);
                        }
                    }
                } else {
                    for (k, d) in &state.databases {
                        if k.origin == origin {
                            listed.insert(k.name.clone(), d.version);
                        }
                    }
                }
            } else {
                if let Some(dir) = state.dir.clone()
                    && let Ok(entries) = std::fs::read_dir(dir)
                {
                    for entry in entries.flatten() {
                        let file = entry.file_name().to_string_lossy().into_owned();
                        if let Some(name) = file.strip_suffix(".idb.json") {
                            let key = DbKey::new(origin.clone(), name.to_owned());
                            state.database(&key);
                        }
                    }
                }
                for (k, d) in &state.databases {
                    if k.origin == origin {
                        listed.insert(k.name.clone(), d.version);
                    }
                }
            }
            listed.into_iter().collect()
        };
        let mut out = Vec::new();
        for (name, version) in names {
            let info = object(cx);
            info.set(js_string!("name"), js_text(&name), false, cx)?;
            info.set(js_string!("version"), version as f64, false, cx)?;
            out.push(info.into());
        }
        let list = JsArray::from_iter(out, cx);
        Ok(JsPromise::resolve(list, cx)?.into())
    }),
];

// ─── IDBDatabase ────────────────────────────────────────────────────────────────────────────

fn database_object(context: &mut Context, key: &DbKey) -> JsResult<JsObject> {
    let db = with_proto(context, "IDBDatabase");
    db.set(js_string!("name"), js_text(&key.name), false, context)?;
    hidden(&db, js_string!("__db"), js_text(&key.name), context)?;
    hidden(
        &db,
        js_string!("__db_origin"),
        js_text(&encode_origin(&key.origin)),
        context,
    )?;
    for handler in ["onversionchange", "onclose", "onerror", "onabort"] {
        db.set(JsString::from(handler), JsValue::null(), false, context)?;
    }
    Ok(db)
}

pub(super) fn string_list(context: &mut Context, names: Vec<String>) -> JsValue {
    let items: Vec<JsValue> = names.iter().map(|n| js_text(n)).collect();
    let list = JsArray::from_iter(items, context);
    let realm = context.realm().clone();
    let contains = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|this, args, cx| {
            let wanted = arg_text(args, 0, cx)?;
            Ok(list_from(this, cx)?
                .iter()
                .any(|v| {
                    v.as_string()
                        .is_some_and(|s| s.to_std_string_escaped() == wanted)
                })
                .into())
        }),
    )
    .build_in(context.heap_mut());
    let item = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|this, args, cx| {
            let at = arg(args, 0).to_number(cx)? as usize;
            Ok(list_from(this, cx)?
                .get(at)
                .cloned()
                .unwrap_or(JsValue::null()))
        }),
    )
    .build_in(context.heap_mut());
    let _ = list.set(js_string!("contains"), contains, false, context);
    let _ = list.set(js_string!("item"), item, false, context);
    list.into()
}

fn db_key(this: &JsValue, context: &mut Context) -> JsResult<DbKey> {
    let name = hidden_text(this, "__db", context).ok_or_else(|| {
        boa_engine::JsError::from(
            JsNativeError::typ().with_message("Illegal invocation: not an IDBDatabase"),
        )
    })?;
    let origin = hidden_text(this, "__db_origin", context)
        .and_then(|raw| decode_origin(&raw))
        .unwrap_or_else(|| current_origin(context));
    Ok(DbKey::new(origin, name))
}

pub(super) const DATABASE_GETTERS: &[(&str, NativeFunctionPointer)] = &[
    ("version", |this, _, cx| {
        let key = db_key(this, cx)?;
        Ok((idb(cx)
            .idb
            .borrow_mut()
            .database(&key)
            .map_or(0, |d| d.version) as f64)
            .into())
    }),
    ("objectStoreNames", |this, _, cx| {
        let key = db_key(this, cx)?;
        let names: Vec<String> = idb(cx)
            .idb
            .borrow_mut()
            .database(&key)
            .map(|d| d.stores.keys().cloned().collect())
            .unwrap_or_default();
        Ok(string_list(cx, names))
    }),
];

/// The version change transaction open on database `key`, if one is.
fn upgrading(context: &Context, key: &DbKey) -> Option<u32> {
    idb(context)
        .idb
        .borrow()
        .transactions
        .iter()
        .find(|(_, t)| t.db == *key && t.mode == Mode::VersionChange && !t.finished)
        .map(|(id, _)| *id)
}

pub(super) const DATABASE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("createObjectStore", 2, |this, args, cx| {
        let key = db_key(this, cx)?;
        let tx = upgrading(cx, &key).ok_or_else(|| {
            dom_error(
                "InvalidStateError",
                "createObjectStore is only allowed in a version change.",
            )
        })?;
        let store = arg_text(args, 0, cx)?;
        let options = arg(args, 1);
        let (key_path, auto) = match options.as_object() {
            Some(o) => (
                key_path_of(&o.get(js_string!("keyPath"), cx)?, cx)?,
                o.get(js_string!("autoIncrement"), cx)?.to_boolean(),
            ),
            None => (None, false),
        };
        {
            let state = idb(cx);
            let mut state = state.idb.borrow_mut();
            let db = state
                .database(&key)
                .ok_or_else(|| dom_error("InvalidStateError", "The database is not open."))?;
            if db.stores.contains_key(&store) {
                return Err(dom_error(
                    "ConstraintError",
                    "An object store with that name already exists.",
                ));
            }
            db.stores.insert(
                store.clone(),
                Store {
                    key_path,
                    auto_increment: auto,
                    next_key: 1.,
                    ..Store::default()
                },
            );
        }
        Ok(store_object(cx, tx, &store, None)?.into())
    }),
    ("deleteObjectStore", 1, |this, args, cx| {
        let key = db_key(this, cx)?;
        upgrading(cx, &key).ok_or_else(|| {
            dom_error(
                "InvalidStateError",
                "deleteObjectStore is only allowed in a version change.",
            )
        })?;
        let store = arg_text(args, 0, cx)?;
        if let Some(db) = idb(cx).idb.borrow_mut().database(&key) {
            db.stores.remove(&store);
        }
        Ok(JsValue::undefined())
    }),
    ("transaction", 2, |this, args, cx| {
        let key = db_key(this, cx)?;
        let names = arg(args, 0);
        let stores: Vec<String> = if names.is_string() {
            vec![text_of(&names, cx)?]
        } else {
            list_from(&names, cx)?
                .iter()
                .map(|n| text_of(n, cx))
                .collect::<JsResult<_>>()?
        };
        let mode = match arg(args, 1) {
            m if m.is_undefined() => Mode::ReadOnly,
            m => match text_of(&m, cx)?.as_str() {
                "readwrite" => Mode::ReadWrite,
                _ => Mode::ReadOnly,
            },
        };
        {
            let state = idb(cx);
            let mut state = state.idb.borrow_mut();
            let db = state
                .database(&key)
                .ok_or_else(|| dom_error("InvalidStateError", "The database is not open."))?;
            if let Some(missing) = stores.iter().find(|s| !db.stores.contains_key(*s)) {
                return Err(dom_error(
                    "NotFoundError",
                    &format!("No object store named {missing}."),
                ));
            }
        }
        let id = idb(cx).idb.borrow_mut().id();
        let db_object = this.as_object().expect("a database");
        let object = transaction_object(
            cx,
            id,
            &db_object,
            if mode == Mode::ReadWrite {
                "readwrite"
            } else {
                "readonly"
            },
        )?;
        idb(cx).idb.borrow_mut().transactions.insert(
            id,
            Transaction {
                db: key,
                mode,
                stores,
                object: object.clone(),
                pending: 0,
                finished: false,
                before: None,
                undo: Vec::new(),
                open_request: None,
                checking: false,
            },
        );
        // One that is never asked anything commits on its own.
        check_done(cx, id)?;
        Ok(object.into())
    }),
    ("close", 0, |_, _, _| Ok(JsValue::undefined())),
];

// ─── IDBTransaction ─────────────────────────────────────────────────────────────────────────

fn transaction_object(
    context: &mut Context,
    id: u32,
    db: &JsObject,
    mode: &str,
) -> JsResult<JsObject> {
    let tx = with_proto(context, "IDBTransaction");
    hidden(&tx, js_string!("__tx"), id, context)?;
    tx.set(js_string!("db"), db.clone(), false, context)?;
    tx.set(js_string!("mode"), js_text(mode), false, context)?;
    tx.set(js_string!("error"), JsValue::null(), false, context)?;
    tx.set(
        js_string!("durability"),
        js_string!("default"),
        false,
        context,
    )?;
    for handler in ["oncomplete", "onerror", "onabort"] {
        tx.set(JsString::from(handler), JsValue::null(), false, context)?;
    }
    Ok(tx)
}

pub(super) fn tx_of(this: &JsValue, context: &mut Context) -> JsResult<u32> {
    hidden_number(this, "__tx", context).ok_or_else(|| {
        JsNativeError::typ()
            .with_message("Illegal invocation")
            .into()
    })
}

/// The transaction, its database, and whether it may still be asked things.
pub(super) fn tx_info(context: &Context, tx: u32) -> JsResult<(DbKey, Mode, Vec<String>)> {
    let state = idb(context);
    let state = state.idb.borrow();
    let t = state
        .transactions
        .get(&tx)
        .filter(|t| !t.finished)
        .ok_or_else(|| dom_error("TransactionInactiveError", "The transaction has finished."))?;
    Ok((t.db.clone(), t.mode, t.stores.clone()))
}

pub(super) const TRANSACTION_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("objectStore", 1, |this, args, cx| {
        let tx = tx_of(this, cx)?;
        let name = arg_text(args, 0, cx)?;
        let (db, mode, stores) = tx_info(cx, tx)?;
        let known = idb(cx)
            .idb
            .borrow_mut()
            .database(&db)
            .is_some_and(|d| d.stores.contains_key(&name));
        if !known || (mode != Mode::VersionChange && !stores.contains(&name)) {
            return Err(dom_error(
                "NotFoundError",
                &format!("No object store named {name} in this transaction."),
            ));
        }
        Ok(store_object(cx, tx, &name, None)?.into())
    }),
    ("abort", 0, |this, _, cx| {
        let tx = tx_of(this, cx)?;
        abort(cx, tx)?;
        Ok(JsValue::undefined())
    }),
    ("commit", 0, |this, _, cx| {
        let tx = tx_of(this, cx)?;
        check_done(cx, tx)?;
        Ok(JsValue::undefined())
    }),
];

pub(super) const TRANSACTION_GETTERS: &[(&str, NativeFunctionPointer)] =
    &[("objectStoreNames", |this, _, cx| {
        let tx = tx_of(this, cx)?;
        let names = idb(cx)
            .idb
            .borrow()
            .transactions
            .get(&tx)
            .map(|t| t.stores.clone())
            .unwrap_or_default();
        Ok(string_list(cx, names))
    })];
