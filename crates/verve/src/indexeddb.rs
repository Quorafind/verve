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

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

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
use crate::origin::OriginValue;
use crate::shared;

/// Host storage backend for IndexedDB databases, partitioned by WHATWG origin.
///
/// Databases are serialized as JSON bytes matching Verve's [`Database`] representation.
pub trait IdbBackend: Send + Sync {
    /// Loads the serialized snapshot for `(origin, name)`, or `None` if absent or denied.
    fn load(&self, origin: &OriginValue, name: &str) -> Option<Vec<u8>>;
    /// Persists the serialized snapshot for `(origin, name)`. Returns `false` if rejected (for
    /// example on quota exceeded or Site Lock denial).
    fn save(&self, origin: &OriginValue, name: &str, data: Vec<u8>) -> bool;
    /// Deletes `(origin, name)` from persistent storage.
    fn delete(&self, origin: &OriginValue, name: &str);
    /// Lists persisted `(name, version)` pairs for `origin`.
    fn list(&self, origin: &OriginValue) -> Vec<(String, u64)>;
}

/// Identifies one IndexedDB database within an origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct DbKey {
    pub(super) origin: OriginValue,
    pub(super) name: String,
}

impl DbKey {
    pub(super) fn new(origin: OriginValue, name: String) -> Self {
        Self { origin, name }
    }
}

pub(super) fn current_origin(context: &mut Context) -> OriginValue {
    crate::origin::current_origin(context).unwrap_or(OriginValue::Opaque(0))
}

pub(super) fn encode_origin(origin: &OriginValue) -> String {
    match origin {
        OriginValue::Opaque(id) => format!("o:{id}"),
        OriginValue::Tuple { scheme, host, port } => format!("t:{scheme}\0{host}\0{port}"),
    }
}

pub(super) fn decode_origin(encoded: &str) -> Option<OriginValue> {
    if let Some(id) = encoded.strip_prefix("o:") {
        return id.parse::<u64>().ok().map(OriginValue::Opaque);
    }
    let rest = encoded.strip_prefix("t:")?;
    let mut parts = rest.split('\0');
    let scheme = parts.next()?.to_owned();
    let host = parts.next()?.to_owned();
    let port = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(OriginValue::Tuple { scheme, host, port })
}

// ─── Realm state and persistence lifecycle ──────────────────────────────────────────────────

/// Everything IndexedDB keeps for a realm.
#[derive(Default)]
pub(crate) struct IdbState {
    databases: HashMap<DbKey, Database>,
    transactions: HashMap<u32, Transaction>,
    cursors: HashMap<u32, Cursor>,
    next_id: u32,
    dir: Option<PathBuf>,
    backend: Option<Arc<dyn IdbBackend>>,
    /// Databases changed since they were last written, by key.
    dirty: HashSet<DbKey>,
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
        for key in std::mem::take(&mut self.dirty) {
            let _ = self.save(&key);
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
        if self.backend.is_some() {
            self.flush();
            return;
        }
        if self.writer.is_none() {
            self.writer = Writer::start();
        }
        for key in std::mem::take(&mut self.dirty) {
            let (Some(file), Some(db)) = (self.file(&key.name), self.databases.get(&key)) else {
                continue;
            };
            let copy = db.clone();
            let sent = self
                .writer
                .as_ref()
                .is_some_and(|writer| writer.to.send(Job::Write(file.clone(), copy)).is_ok());
            if !sent {
                // No thread to write it on: written here.
                let _ = self.save(&key);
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

    /// Refreshes `key` from the host backend when no local transaction is active on it, so
    /// newly opened handles observe commits and deletes made in sibling tabs/processes.
    pub(super) fn refresh_from_backend(&mut self, key: &DbKey) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        if key.origin.is_opaque()
            || self
                .transactions
                .values()
                .any(|t| !t.finished && t.db == *key)
        {
            return;
        }
        match backend.load(&key.origin, &key.name) {
            Some(bytes) => {
                if let Ok(db) = serde_json::from_slice::<Database>(&bytes) {
                    self.databases.insert(key.clone(), db);
                }
            }
            None => {
                self.databases.remove(key);
            }
        }
    }

    /// The database, read from the host backend or disk the first time it is asked for.
    fn database(&mut self, key: &DbKey) -> Option<&mut Database> {
        if !self.databases.contains_key(key) {
            if let Some(backend) = self.backend.as_ref() {
                if !key.origin.is_opaque()
                    && let Some(bytes) = backend.load(&key.origin, &key.name)
                    && let Ok(db) = serde_json::from_slice::<Database>(&bytes)
                {
                    self.databases.insert(key.clone(), db);
                }
            } else if let Some(file) = self.file(&key.name)
                && let Ok(text) = std::fs::read_to_string(&file)
                && let Ok(db) = serde_json::from_str::<Database>(&text)
            {
                self.databases.insert(key.clone(), db);
            }
        }
        self.databases.get_mut(key)
    }

    /// Persists `key` to the host backend (if installed for a non-opaque origin) or to `dir`.
    pub(super) fn save(&self, key: &DbKey) -> bool {
        let Some(db) = self.databases.get(key) else {
            return true;
        };
        if let Some(backend) = self.backend.as_ref() {
            if key.origin.is_opaque() {
                return true;
            }
            let Ok(bytes) = serde_json::to_vec(db) else {
                return false;
            };
            return backend.save(&key.origin, &key.name, bytes);
        }
        if let Some(file) = self.file(&key.name) {
            write_database(&file, db);
        }
        true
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

/// Installs or clears the host-managed origin-partitioned IndexedDB backend.
pub(crate) fn set_backend(context: &Context, backend: Option<Arc<dyn IdbBackend>>) {
    let holder = idb(context);
    let mut state = holder.idb.borrow_mut();
    state.backend = backend;
    state.databases.clear();
    state.dirty.clear();
}

pub(crate) fn backend_of(context: &Context) -> Option<Arc<dyn IdbBackend>> {
    idb(context).idb.borrow().backend.clone()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::Runtime;

    struct MemoryIdbBackend {
        quota: usize,
        store: Mutex<HashMap<(OriginValue, String), Vec<u8>>>,
    }

    impl MemoryIdbBackend {
        fn new(quota: usize) -> Arc<Self> {
            Arc::new(Self {
                quota,
                store: Mutex::default(),
            })
        }
    }

    impl IdbBackend for MemoryIdbBackend {
        fn load(&self, origin: &OriginValue, name: &str) -> Option<Vec<u8>> {
            self.store
                .lock()
                .expect("lock")
                .get(&(origin.clone(), name.to_owned()))
                .cloned()
        }

        fn save(&self, origin: &OriginValue, name: &str, data: Vec<u8>) -> bool {
            if data.len() > self.quota {
                return false;
            }
            self.store
                .lock()
                .expect("lock")
                .insert((origin.clone(), name.to_owned()), data);
            true
        }

        fn delete(&self, origin: &OriginValue, name: &str) {
            self.store
                .lock()
                .expect("lock")
                .remove(&(origin.clone(), name.to_owned()));
        }

        fn list(&self, origin: &OriginValue) -> Vec<(String, u64)> {
            let map = self.store.lock().expect("lock");
            map.iter()
                .filter(|((o, _), _)| o == origin)
                .filter_map(|((_, name), bytes)| {
                    serde_json::from_slice::<Database>(bytes)
                        .ok()
                        .map(|db| (name.clone(), db.version))
                })
                .collect()
        }
    }

    fn drain(rt: &mut Runtime) {
        for _ in 0..20 {
            rt.run_due();
            rt.run_microtasks();
        }
    }

    fn app_origin(_: &boa_engine::JsValue, _: &mut Context) -> JsResult<Option<OriginValue>> {
        Ok(OriginValue::parse("https://notes.example"))
    }

    fn other_origin(_: &boa_engine::JsValue, _: &mut Context) -> JsResult<Option<OriginValue>> {
        Ok(OriginValue::parse("https://other.example"))
    }

    #[test]
    fn idb_backend_shares_committed_data_across_runtimes_and_enforces_origin_and_quota() {
        let backend = MemoryIdbBackend::new(4096);

        let mut rt_a = Runtime::new_web();
        crate::origin::set_host_origin_extractor(rt_a.context(), app_origin);
        rt_a.set_idb_backend(Some(backend.clone()));

        rt_a.eval(
            r#"
            globalThis.doneA = false;
            const req = indexedDB.open('vault', 2);
            req.onupgradeneeded = (e) => {
                const db = e.target.result;
                db.createObjectStore('items');
            };
            req.onsuccess = (e) => {
                const db = e.target.result;
                const tx = db.transaction('items', 'readwrite');
                tx.objectStore('items').put({ title: 'hello' }, 'k1');
                tx.oncomplete = () => { globalThis.doneA = true; };
            };
            "#,
        )
        .expect("write in rt_a");
        drain(&mut rt_a);
        assert_eq!(
            crate::print(&rt_a.eval("globalThis.doneA").unwrap()),
            "true"
        );

        // Second runtime on same origin reads committed data and lists the DB.
        let mut rt_b = Runtime::new_web();
        crate::origin::set_host_origin_extractor(rt_b.context(), app_origin);
        rt_b.set_idb_backend(Some(backend.clone()));
        rt_b.eval(
            r#"
            globalThis.readB = null;
            globalThis.listedB = null;
            indexedDB.databases().then((dbs) => { globalThis.listedB = JSON.stringify(dbs); });
            const req = indexedDB.open('vault');
            req.onsuccess = (e) => {
                const db = e.target.result;
                const tx = db.transaction('items', 'readonly');
                tx.objectStore('items').get('k1').onsuccess = (ev) => {
                    globalThis.readB = ev.target.result ? ev.target.result.title : 'missing';
                };
            };
            "#,
        )
        .expect("read in rt_b");
        drain(&mut rt_b);
        assert_eq!(
            crate::print(&rt_b.eval("globalThis.readB").unwrap()),
            "hello"
        );
        let listed = crate::print(&rt_b.eval("globalThis.listedB").unwrap());
        assert!(
            listed.contains(r#""name":"vault""#) && listed.contains(r#""version":2"#),
            "{listed}"
        );

        // Third runtime on a different origin must not see 'vault'.
        let mut rt_c = Runtime::new_web();
        crate::origin::set_host_origin_extractor(rt_c.context(), other_origin);
        rt_c.set_idb_backend(Some(backend.clone()));
        rt_c.eval(
            r#"
            globalThis.listedC = null;
            indexedDB.databases().then((dbs) => { globalThis.listedC = JSON.stringify(dbs); });
            "#,
        )
        .expect("list in rt_c");
        drain(&mut rt_c);
        assert_eq!(
            crate::print(&rt_c.eval("globalThis.listedC").unwrap()),
            "[]"
        );

        // Oversized write exceeding backend quota aborts transaction and preserves previous data.
        rt_b.eval(
            r#"
            globalThis.aborted = false;
            const req2 = indexedDB.open('vault');
            req2.onsuccess = (e) => {
                const db = e.target.result;
                const tx = db.transaction('items', 'readwrite');
                tx.objectStore('items').put('x'.repeat(8192), 'huge');
                tx.onabort = () => { globalThis.aborted = true; };
            };
            "#,
        )
        .expect("oversized write");
        drain(&mut rt_b);
        assert_eq!(
            crate::print(&rt_b.eval("globalThis.aborted").unwrap()),
            "true"
        );

        // Deleting removes from backend so a fresh open sees empty list.
        rt_b.eval("indexedDB.deleteDatabase('vault');")
            .expect("delete");
        drain(&mut rt_b);
        rt_a.eval(
            r#"
            globalThis.afterDelete = null;
            indexedDB.databases().then((dbs) => { globalThis.afterDelete = JSON.stringify(dbs); });
            "#,
        )
        .expect("list after delete");
        drain(&mut rt_a);
        assert_eq!(
            crate::print(&rt_a.eval("globalThis.afterDelete").unwrap()),
            "[]"
        );
    }
}
