//! `IDBObjectStore`, `IDBIndex`, `IDBCursor`, and `IDBCursorWithValue`.

use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer, object::builtins::JsArray,
};

use super::database::{string_list, tx_info, tx_of};
use super::key::{
    Key, KeyPath, extract_key, inject_key, key_path_of, key_path_value, key_value, range_of,
    require_key,
};
use super::request::{answer, new_request};
use super::storage::{
    Cursor, Index, Mode, Stored, Undo, entries_for, record, remember, restore_value, store_value,
    with_store,
};
use super::{DbKey, data_error, dom_error, hidden_number, hidden_text, idb, with_proto};
use crate::native::{arg, arg_text, hidden, js_text, text_of};

// ─── Object stores and indexes ──────────────────────────────────────────────────────────────

pub(super) fn store_object(
    context: &mut Context,
    tx: u32,
    store: &str,
    index: Option<&str>,
) -> JsResult<JsObject> {
    let object = with_proto(
        context,
        if index.is_some() {
            "IDBIndex"
        } else {
            "IDBObjectStore"
        },
    );
    hidden(&object, js_string!("__tx"), tx, context)?;
    hidden(&object, js_string!("__store"), js_text(store), context)?;
    let tx_object = idb(context)
        .idb
        .borrow()
        .transactions
        .get(&tx)
        .map(|t| t.object.clone());
    let (db, _, _) = tx_info(context, tx)?;
    let (key_path, auto, index_info) = {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        let s = state
            .database(&db)
            .and_then(|d| d.stores.get(store).cloned())
            .unwrap_or_default();
        let info = index.and_then(|i| s.indexes.get(i).cloned());
        (s.key_path.clone(), s.auto_increment, info)
    };
    match (index, index_info) {
        (Some(name), Some(info)) => {
            hidden(&object, js_string!("__index"), js_text(name), context)?;
            object.set(js_string!("name"), js_text(name), false, context)?;
            let path = key_path_value(&Some(info.key_path.clone()), context)?;
            object.set(js_string!("keyPath"), path, false, context)?;
            object.set(js_string!("unique"), info.unique, false, context)?;
            object.set(js_string!("multiEntry"), info.multi_entry, false, context)?;
            let parent = store_object(context, tx, store, None)?;
            object.set(js_string!("objectStore"), parent, false, context)?;
        }
        _ => {
            object.set(js_string!("name"), js_text(store), false, context)?;
            let path = key_path_value(&key_path, context)?;
            object.set(js_string!("keyPath"), path, false, context)?;
            object.set(js_string!("autoIncrement"), auto, false, context)?;
            if let Some(tx_object) = tx_object {
                object.set(js_string!("transaction"), tx_object, false, context)?;
            }
        }
    }
    Ok(object)
}

/// The store `this` is (or an index of), its transaction, its database — checked usable.
fn target_of(
    this: &JsValue,
    context: &mut Context,
    writes: bool,
) -> JsResult<(u32, DbKey, String, Option<String>)> {
    let tx = tx_of(this, context)?;
    let store = hidden_text(this, "__store", context)
        .ok_or_else(|| JsNativeError::typ().with_message("Illegal invocation"))?;
    let index = hidden_text(this, "__index", context);
    let (db, mode, _) = tx_info(context, tx)?;
    if writes && mode == Mode::ReadOnly {
        return Err(dom_error("ReadOnlyError", "The transaction is read-only."));
    }
    Ok((tx, db, store, index))
}

fn put(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    no_overwrite: bool,
) -> JsResult<JsValue> {
    let (tx, db, store, _) = target_of(this, context, true)?;
    let mut value = store_value(&arg(args, 0), context, 0)?;
    let given = arg(args, 1);
    let given = if given.is_undefined() {
        None
    } else {
        Some(require_key(&given, context)?)
    };
    let outcome = with_store(
        context,
        &db,
        &store,
        |s| -> Result<(Key, Option<Stored>, f64), (String, String)> {
            let next_key = s.next_key;
            let key = match (&s.key_path, given) {
                (Some(_), Some(_)) => {
                    return Err((
                        "DataError".into(),
                        "A key was given to a store that takes its keys from its values.".into(),
                    ));
                }
                (Some(path), None) => match extract_key(&value, path) {
                    Some(key) => key,
                    None if s.auto_increment => {
                        let key = Key::Number(s.next_key);
                        if let KeyPath::One(p) = path {
                            inject_key(&mut value, p, &key);
                        }
                        key
                    }
                    None => {
                        return Err((
                            "DataError".into(),
                            "The value has no key at the store's key path.".into(),
                        ));
                    }
                },
                (None, Some(key)) => key,
                (None, None) if s.auto_increment => Key::Number(s.next_key),
                (None, None) => {
                    return Err((
                        "DataError".into(),
                        "The store needs a key for this value.".into(),
                    ));
                }
            };
            if let Key::Number(n) = key
                && s.auto_increment
                && n >= s.next_key
            {
                s.next_key = n.floor() + 1.;
            }
            if no_overwrite && s.records.contains_key(&key) {
                return Err((
                    "ConstraintError".into(),
                    "A record with that key already exists.".into(),
                ));
            }
            if let Some(index) = s.breaks_unique(&key, &value) {
                return Err((
                    "ConstraintError".into(),
                    format!("The value breaks the unique index {index}."),
                ));
            }
            let was = s.records.insert(key.clone(), value);
            Ok((key, was, next_key))
        },
    )?;
    if let Ok((key, was, next_key)) = &outcome {
        remember(
            context,
            tx,
            [
                Undo::NextKey {
                    store: store.clone(),
                    was: *next_key,
                },
                Undo::Record {
                    store: store.clone(),
                    key: key.clone(),
                    was: was.clone(),
                },
            ],
        );
    }
    let request = new_request(context, this.clone(), Some(tx), "IDBRequest")?;
    let outcome = match outcome {
        Ok((key, ..)) => Ok(key_value(&key, context)?),
        Err(error) => Err(error),
    };
    answer(context, &request, Some(tx), outcome)?;
    Ok(request.into())
}

/// How a store or index answers a ranged read (`getAll`, `getAllKeys`, `count`…).
type Reader = fn(&mut Context, &DbKey, &str, Vec<(Key, Key)>, Option<usize>) -> JsResult<JsValue>;

/// One read: the request answered with what `read` made of the entries in range.
fn read(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    read: Reader,
) -> JsResult<JsValue> {
    let (tx, db, store, index) = target_of(this, context, false)?;
    let range = range_of(&arg(args, 0), context)?;
    let count = match arg(args, 1) {
        c if c.is_undefined() => None,
        c => Some(c.to_number(context)? as usize).filter(|c| *c > 0),
    };
    let entries = entries_for(context, &db, &store, index.as_deref(), &range)?;
    let result = read(context, &db, &store, entries, count)?;
    let request = new_request(context, this.clone(), Some(tx), "IDBRequest")?;
    answer(context, &request, Some(tx), Ok(result))?;
    Ok(request.into())
}

pub(super) const STORE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("put", 2, |this, args, cx| put(this, args, cx, false)),
    ("add", 2, |this, args, cx| put(this, args, cx, true)),
    ("get", 1, |this, args, cx| {
        read(this, args, cx, |cx, db, store, entries, _| {
            match entries.first() {
                Some((_, primary)) => match record(cx, db, store, primary)? {
                    Some(value) => restore_value(&value, cx),
                    None => Ok(JsValue::undefined()),
                },
                None => Ok(JsValue::undefined()),
            }
        })
    }),
    ("getKey", 1, |this, args, cx| {
        read(this, args, cx, |cx, _, _, entries, _| {
            match entries.first() {
                Some((_, primary)) => key_value(primary, cx),
                None => Ok(JsValue::undefined()),
            }
        })
    }),
    ("getAll", 2, |this, args, cx| {
        read(this, args, cx, |cx, db, store, entries, count| {
            let mut out = Vec::new();
            for (_, primary) in entries.iter().take(count.unwrap_or(usize::MAX)) {
                if let Some(value) = record(cx, db, store, primary)? {
                    out.push(restore_value(&value, cx)?);
                }
            }
            Ok(JsArray::from_iter(out, cx).into())
        })
    }),
    ("getAllKeys", 2, |this, args, cx| {
        read(this, args, cx, |cx, _, _, entries, count| {
            let mut out = Vec::new();
            for (_, primary) in entries.iter().take(count.unwrap_or(usize::MAX)) {
                out.push(key_value(primary, cx)?);
            }
            Ok(JsArray::from_iter(out, cx).into())
        })
    }),
    ("count", 1, |this, args, cx| {
        read(this, args, cx, |_, _, _, entries, _| {
            Ok((entries.len() as f64).into())
        })
    }),
    ("delete", 1, |this, args, cx| {
        let (tx, db, store, _) = target_of(this, cx, true)?;
        let range = range_of(&arg(args, 0), cx)?;
        let gone: Vec<(Key, Stored)> = with_store(cx, &db, &store, |s| {
            let keys: Vec<Key> = s
                .records
                .keys()
                .filter(|k| range.contains(k))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| s.records.remove(&k).map(|v| (k, v)))
                .collect()
        })?;
        remember(
            cx,
            tx,
            gone.into_iter().map(|(key, was)| Undo::Record {
                store: store.clone(),
                key,
                was: Some(was),
            }),
        );
        let request = new_request(cx, this.clone(), Some(tx), "IDBRequest")?;
        answer(cx, &request, Some(tx), Ok(JsValue::undefined()))?;
        Ok(request.into())
    }),
    ("clear", 0, |this, _, cx| {
        let (tx, db, store, _) = target_of(this, cx, true)?;
        let was = with_store(cx, &db, &store, |s| std::mem::take(&mut s.records))?;
        remember(
            cx,
            tx,
            [Undo::Records {
                store: store.clone(),
                was,
            }],
        );
        let request = new_request(cx, this.clone(), Some(tx), "IDBRequest")?;
        answer(cx, &request, Some(tx), Ok(JsValue::undefined()))?;
        Ok(request.into())
    }),
    ("openCursor", 2, |this, args, cx| {
        open_cursor(this, args, cx, false)
    }),
    ("openKeyCursor", 2, |this, args, cx| {
        open_cursor(this, args, cx, true)
    }),
    ("createIndex", 3, |this, args, cx| {
        let (tx, db, store, _) = target_of(this, cx, true)?;
        let (_, mode, _) = tx_info(cx, tx)?;
        if mode != Mode::VersionChange {
            return Err(dom_error(
                "InvalidStateError",
                "createIndex is only allowed in a version change.",
            ));
        }
        let name = arg_text(args, 0, cx)?;
        let key_path = key_path_of(&arg(args, 1), cx)?
            .ok_or_else(|| data_error("An index needs a key path."))?;
        let options = arg(args, 2);
        let flag = |key: &str, cx: &mut Context| -> JsResult<bool> {
            Ok(options
                .as_object()
                .map(|o| o.get(JsString::from(key), cx))
                .transpose()?
                .is_some_and(|v| v.to_boolean()))
        };
        let (unique, multi_entry) = (flag("unique", cx)?, flag("multiEntry", cx)?);
        with_store(cx, &db, &store, |s| {
            s.indexes.insert(
                name.clone(),
                Index {
                    key_path,
                    unique,
                    multi_entry,
                },
            )
        })?;
        Ok(store_object(cx, tx, &store, Some(&name))?.into())
    }),
    ("deleteIndex", 1, |this, args, cx| {
        let (_, db, store, _) = target_of(this, cx, true)?;
        let name = arg_text(args, 0, cx)?;
        with_store(cx, &db, &store, |s| s.indexes.remove(&name))?;
        Ok(JsValue::undefined())
    }),
    ("index", 1, |this, args, cx| {
        let (tx, db, store, _) = target_of(this, cx, false)?;
        let name = arg_text(args, 0, cx)?;
        let known = with_store(cx, &db, &store, |s| s.indexes.contains_key(&name))?;
        if !known {
            return Err(dom_error(
                "NotFoundError",
                &format!("No index named {name}."),
            ));
        }
        Ok(store_object(cx, tx, &store, Some(&name))?.into())
    }),
];

pub(super) const STORE_GETTERS: &[(&str, NativeFunctionPointer)] =
    &[("indexNames", |this, _, cx| {
        let (_, db, store, _) = target_of(this, cx, false)?;
        let names = with_store(cx, &db, &store, |s| s.indexes.keys().cloned().collect())?;
        Ok(string_list(cx, names))
    })];

// ─── Cursors ────────────────────────────────────────────────────────────────────────────────

fn open_cursor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    keys_only: bool,
) -> JsResult<JsValue> {
    let (tx, db, store, index) = target_of(this, context, false)?;
    let range = range_of(&arg(args, 0), context)?;
    let direction = match arg(args, 1) {
        d if d.is_undefined() => "next".to_owned(),
        d => text_of(&d, context)?,
    };
    let mut entries = entries_for(context, &db, &store, index.as_deref(), &range)?;
    if direction.starts_with("prev") {
        entries.reverse();
    }
    if direction.ends_with("unique") {
        entries.dedup_by(|a, b| a.0 == b.0);
    }
    let request = new_request(context, this.clone(), Some(tx), "IDBRequest")?;
    let cursor_id = idb(context).idb.borrow_mut().id();
    let cursor = with_proto(
        context,
        if keys_only {
            "IDBCursor"
        } else {
            "IDBCursorWithValue"
        },
    );
    hidden(&cursor, js_string!("__cursor"), cursor_id, context)?;
    cursor.set(js_string!("direction"), js_text(&direction), false, context)?;
    cursor.set(js_string!("source"), this.clone(), false, context)?;
    cursor.set(js_string!("request"), request.clone(), false, context)?;
    idb(context).idb.borrow_mut().cursors.insert(
        cursor_id,
        Cursor {
            tx,
            store,
            request: request.clone(),
            object: cursor,
            entries,
            at: 0,
            keys_only,
        },
    );
    step_cursor(context, cursor_id, 0)?;
    Ok(request.into())
}

/// Moves the cursor on by `by` and answers its request: with the cursor at its new place,
/// or `null` past the end.
fn step_cursor(context: &mut Context, id: u32, by: usize) -> JsResult<()> {
    let found = {
        let state = idb(context);
        let mut state = state.idb.borrow_mut();
        let Some(c) = state.cursors.get_mut(&id) else {
            return Ok(());
        };
        c.at += by;
        (
            c.tx,
            c.request.clone(),
            c.object.clone(),
            c.entries.get(c.at).cloned(),
            c.store.clone(),
            c.keys_only,
        )
    };
    let (tx, request, cursor, entry, store, keys_only) = found;
    let result = match entry {
        Some((key, primary)) => {
            let key_js = key_value(&key, context)?;
            let primary_js = key_value(&primary, context)?;
            cursor.set(js_string!("key"), key_js, false, context)?;
            cursor.set(js_string!("primaryKey"), primary_js, false, context)?;
            if !keys_only {
                let db = tx_info(context, tx)?.0;
                let value = match record(context, &db, &store, &primary)? {
                    Some(value) => restore_value(&value, context)?,
                    None => JsValue::undefined(),
                };
                cursor.set(js_string!("value"), value, false, context)?;
            }
            JsValue::from(cursor)
        }
        None => {
            idb(context).idb.borrow_mut().cursors.remove(&id);
            JsValue::null()
        }
    };
    // The request is answered again for each step.
    if by > 0
        && let Some(t) = idb(context).idb.borrow_mut().transactions.get_mut(&tx)
    {
        t.pending += 1;
    }
    request.set(
        js_string!("readyState"),
        js_string!("pending"),
        false,
        context,
    )?;
    answer(context, &request, Some(tx), Ok(result))
}

fn cursor_of(this: &JsValue, context: &mut Context) -> JsResult<u32> {
    hidden_number(this, "__cursor", context).ok_or_else(|| {
        JsNativeError::typ()
            .with_message("Illegal invocation: not a cursor")
            .into()
    })
}

pub(super) const CURSOR_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("continue", 1, |this, args, cx| {
        let id = cursor_of(this, cx)?;
        let target = arg(args, 0);
        if target.is_undefined() {
            step_cursor(cx, id, 1)?;
            return Ok(JsValue::undefined());
        }
        // On to the first entry at or past the key asked for, in the cursor's direction.
        let wanted = require_key(&target, cx)?;
        let by = {
            let state = idb(cx);
            let state = state.idb.borrow();
            let Some(c) = state.cursors.get(&id) else {
                return Ok(JsValue::undefined());
            };
            let backwards =
                c.entries.len() > 1 && c.entries[0].0 > c.entries[c.entries.len() - 1].0;
            c.entries[c.at + 1..]
                .iter()
                .position(|(k, _)| {
                    if backwards {
                        *k <= wanted
                    } else {
                        *k >= wanted
                    }
                })
                .map_or(c.entries.len() - c.at, |p| p + 1)
        };
        step_cursor(cx, id, by)?;
        Ok(JsValue::undefined())
    }),
    ("advance", 1, |this, args, cx| {
        let id = cursor_of(this, cx)?;
        let by = arg(args, 0).to_number(cx)? as usize;
        step_cursor(cx, id, by.max(1))?;
        Ok(JsValue::undefined())
    }),
    ("continuePrimaryKey", 2, |this, _, cx| {
        let id = cursor_of(this, cx)?;
        step_cursor(cx, id, 1)?;
        Ok(JsValue::undefined())
    }),
    ("update", 1, |this, args, cx| {
        let id = cursor_of(this, cx)?;
        let (tx, store, primary) = {
            let state = idb(cx);
            let state = state.idb.borrow();
            let c = state
                .cursors
                .get(&id)
                .ok_or_else(|| dom_error("InvalidStateError", "The cursor is done."))?;
            (
                c.tx,
                c.store.clone(),
                c.entries.get(c.at).map(|e| e.1.clone()),
            )
        };
        let primary =
            primary.ok_or_else(|| dom_error("InvalidStateError", "The cursor is done."))?;
        let (db, mode, _) = tx_info(cx, tx)?;
        if mode == Mode::ReadOnly {
            return Err(dom_error("ReadOnlyError", "The transaction is read-only."));
        }
        let value = store_value(&arg(args, 0), cx, 0)?;
        let was = with_store(cx, &db, &store, |s| {
            s.records.insert(primary.clone(), value)
        })?;
        remember(
            cx,
            tx,
            [Undo::Record {
                store: store.clone(),
                key: primary.clone(),
                was,
            }],
        );
        let source = this.as_object().map_or(JsValue::null(), JsValue::from);
        let request = new_request(cx, source, Some(tx), "IDBRequest")?;
        let key = key_value(&primary, cx)?;
        answer(cx, &request, Some(tx), Ok(key))?;
        Ok(request.into())
    }),
    ("delete", 0, |this, _, cx| {
        let id = cursor_of(this, cx)?;
        let (tx, store, primary) = {
            let state = idb(cx);
            let state = state.idb.borrow();
            let c = state
                .cursors
                .get(&id)
                .ok_or_else(|| dom_error("InvalidStateError", "The cursor is done."))?;
            (
                c.tx,
                c.store.clone(),
                c.entries.get(c.at).map(|e| e.1.clone()),
            )
        };
        let primary =
            primary.ok_or_else(|| dom_error("InvalidStateError", "The cursor is done."))?;
        let (db, mode, _) = tx_info(cx, tx)?;
        if mode == Mode::ReadOnly {
            return Err(dom_error("ReadOnlyError", "The transaction is read-only."));
        }
        let was = with_store(cx, &db, &store, |s| s.records.remove(&primary))?;
        remember(
            cx,
            tx,
            [Undo::Record {
                store: store.clone(),
                key: primary.clone(),
                was,
            }],
        );
        let source = this.as_object().map_or(JsValue::null(), JsValue::from);
        let request = new_request(cx, source, Some(tx), "IDBRequest")?;
        answer(cx, &request, Some(tx), Ok(JsValue::undefined()))?;
        Ok(request.into())
    }),
];
