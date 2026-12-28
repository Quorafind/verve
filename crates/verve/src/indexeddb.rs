//! IndexedDB, native: databases of object stores, each a sorted map from key to a value
//! cloned as `structuredClone` clones, with indexes, cursors, key ranges and transactions —
//! what `localforage`, `idb` and Dexie are written against.
//!
//! An operation is done at once, in Rust, in the order it was asked for; its `success` (or
//! `error`) is heard as a task of its own, after the script that asked. A transaction commits
//! when a task finds it with nothing pending — so one that `await`s between its requests, as
//! the `idb` library does, lives on — and an aborted one is put back as it was. A database is
//! kept on disk, one JSON file each, in the folder the host names
//! ([`crate::Runtime::set_storage_dir`]); with none, in memory for the life of the runtime.

mod database;
mod key;
mod request;
mod storage;
mod store_cursor;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer,
};

#[allow(unused_imports)]
pub use key::{Key, KeyPath, Range};
#[allow(unused_imports)]
pub use storage::{Database, Index, Store, Stored};

use database::{
    DATABASE_GETTERS, DATABASE_METHODS, TRANSACTION_GETTERS, TRANSACTION_METHODS,
    install_factory_and_events,
};
use key::{RANGE_METHODS, RANGE_STATICS};
use request::TARGET_METHODS;
use storage::{Cursor, FLUSH_EVERY, Job, Transaction, Writer, write_database};
use store_cursor::{CURSOR_METHODS, STORE_GETTERS, STORE_METHODS};

use crate::native::{PlainClass, function, object, plain_class};
use crate::shared;

// ─── Realm state and persistence lifecycle ──────────────────────────────────────────────────

/// Everything IndexedDB keeps for a realm.
#[derive(Default)]
pub(crate) struct IdbState {
    databases: HashMap<String, Database>,
    transactions: HashMap<u32, Transaction>,
    cursors: HashMap<u32, Cursor>,
    next_id: u32,
    dir: Option<PathBuf>,
    /// Databases changed since they were last written, by name.
    dirty: BTreeSet<String>,
    /// When dirty databases were last written, on the realm's clock.
    flushed_at: f64,
    /// The thread that writes databases to disk, once one has been written.
    writer: Option<Writer>,
}

impl Drop for IdbState {
    /// Whatever has not been written yet is, as the realm goes: what the writer has, then the
    /// rest.
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            drop(writer.to);
            let _ = writer.thread.join();
        }
        self.flush();
    }
}

impl IdbState {
    /// Writes every changed database now.
    fn flush(&mut self) {
        for name in std::mem::take(&mut self.dirty) {
            self.save(&name);
        }
    }

    /// Hands the changed databases to the writer if they have waited long enough.
    pub(crate) fn flush_due(&mut self, now: f64) {
        if self.dirty.is_empty() {
            self.flushed_at = now;
            return;
        }
        if now - self.flushed_at < FLUSH_EVERY {
            return;
        }
        self.flushed_at = now;
        if self.writer.is_none() {
            self.writer = Writer::start();
        }
        for name in std::mem::take(&mut self.dirty) {
            let (Some(file), Some(db)) = (self.file(&name), self.databases.get(&name)) else {
                continue;
            };
            let copy = db.clone();
            let sent = self
                .writer
                .as_ref()
                .is_some_and(|writer| writer.to.send(Job::Write(file.clone(), copy)).is_ok());
            if !sent {
                // No thread to write it on: written here.
                self.save(&name);
            }
        }
    }

    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn file(&self, name: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Some(dir.join(format!("{safe}.idb.json")))
    }

    /// The database, read from disk the first time it is asked for.
    fn database(&mut self, name: &str) -> Option<&mut Database> {
        if !self.databases.contains_key(name)
            && let Some(file) = self.file(name)
            && let Ok(text) = std::fs::read_to_string(&file)
            && let Ok(db) = serde_json::from_str::<Database>(&text)
        {
            self.databases.insert(name.to_owned(), db);
        }
        self.databases.get_mut(name)
    }

    fn save(&self, name: &str) {
        let (Some(file), Some(db)) = (self.file(name), self.databases.get(name)) else {
            return;
        };
        write_database(&file, db);
    }
}

fn idb(context: &Context) -> std::rc::Rc<crate::Shared> {
    shared(context)
}

// ─── Shared helpers ─────────────────────────────────────────────────────────────────────────

fn data_error(message: &str) -> JsError {
    dom_error("DataError", message)
}

fn dom_error(name: &str, message: &str) -> JsError {
    JsNativeError::error()
        .with_message(format!("{name}: {message}"))
        .into()
}

fn dom_exception(context: &mut Context, name: &str, message: &str) -> JsValue {
    let error = JsNativeError::error()
        .with_message(message.to_owned())
        .into_opaque(context);
    let _ = error.set(js_string!("name"), JsString::from(name), false, context);
    error.into()
}

fn with_proto(context: &mut Context, class: &str) -> JsObject {
    let made = object(context);
    if let Ok(class) = context.global_object().get(JsString::from(class), context)
        && let Some(class) = class.as_object()
        && let Ok(prototype) = class.get(js_string!("prototype"), context)
    {
        made.set_prototype_in(prototype.as_object(), context.heap_mut());
    }
    made
}

fn hidden_number(target: &JsValue, name: &str, context: &mut Context) -> Option<u32> {
    target
        .as_object()?
        .get(JsString::from(name), context)
        .ok()?
        .as_number()
        .map(|n| n as u32)
}

fn hidden_text(target: &JsValue, name: &str, context: &mut Context) -> Option<String> {
    let value = target
        .as_object()?
        .get(JsString::from(name), context)
        .ok()?;
    value.as_string().map(|s| s.to_std_string_escaped())
}

// ─── Installing it ──────────────────────────────────────────────────────────────────────────

/// Prototype of an existing (or lazily initialized) global interface `name`.
fn proto_of(context: &mut Context, name: &str) -> JsResult<Option<JsObject>> {
    let class = context.global_object().get(JsString::from(name), context)?;
    let Some(class) = class.as_object() else {
        return Ok(None);
    };
    Ok(class.get(js_string!("prototype"), context)?.as_object())
}

/// An `IDB*` interface constructor that cannot be constructed, inheriting from `parent_name`.
fn make_interface(
    context: &mut Context,
    name: &str,
    parent_name: Option<&str>,
    methods: &[(&str, usize, NativeFunctionPointer)],
    getters: &[(&str, NativeFunctionPointer)],
) -> JsResult<JsObject> {
    let parent = match parent_name {
        Some(p) => proto_of(context, p)?,
        None => None,
    };
    let (class, _) = plain_class(
        context,
        PlainClass {
            name,
            construct: crate::native::illegal_constructor,
            length: 0,
            parent,
            methods,
            getters,
        },
    )?;
    Ok(class)
}

pub fn install(context: &mut Context) -> JsResult<()> {
    macro_rules! reg {
        ($n:expr, $p:expr, $m:expr, $g:expr) => {
            crate::native::lazy_global(context, $n, |cx| {
                Ok(make_interface(cx, $n, $p, $m, $g)?.into())
            })?;
        };
    }
    reg!("IDBEventTarget", None, TARGET_METHODS, &[]);
    reg!("IDBRequest", Some("IDBEventTarget"), &[], &[]);
    reg!("IDBOpenDBRequest", Some("IDBRequest"), &[], &[]);
    reg!(
        "IDBDatabase",
        Some("IDBEventTarget"),
        DATABASE_METHODS,
        DATABASE_GETTERS
    );
    reg!(
        "IDBTransaction",
        Some("IDBEventTarget"),
        TRANSACTION_METHODS,
        TRANSACTION_GETTERS
    );
    reg!("IDBObjectStore", None, STORE_METHODS, STORE_GETTERS);
    reg!("IDBIndex", Some("IDBObjectStore"), &[], &[]);
    reg!("IDBCursor", None, CURSOR_METHODS, &[]);
    reg!("IDBCursorWithValue", Some("IDBCursor"), &[], &[]);
    crate::native::lazy_global(context, "IDBKeyRange", |cx| {
        let class = make_interface(cx, "IDBKeyRange", None, RANGE_METHODS, &[])?;
        for &(n, l, f) in RANGE_STATICS {
            class.set(JsString::from(n), function(cx, n, l, f), false, cx)?;
        }
        Ok(class.into())
    })?;
    install_factory_and_events(context)
}

/// Where the databases are kept from now on.
pub(crate) fn set_dir(context: &Context, dir: Option<PathBuf>) {
    let holder = idb(context);
    let mut state = holder.idb.borrow_mut();
    state.dir = dir;
    state.databases.clear();
}
