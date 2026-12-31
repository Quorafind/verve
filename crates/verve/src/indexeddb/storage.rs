//! IndexedDB structured storage model, persistence writer, and store/index data operations.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::{JsArray, JsArrayBuffer, JsDate, JsMap, JsSet, JsUint8Array},
};
use serde::{Deserialize, Serialize};

use super::key::{Key, KeyPath, Range, extract_key};
use super::{DbKey, dom_error, idb};
use crate::native::{js_text, list_from, object, text_of};

/// A value as it is kept: a structured clone, in Rust.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Stored {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    BigInt(String),
    Date(f64),
    Array(Vec<Stored>),
    Object(Vec<(String, Stored)>),
    Map(Vec<(Stored, Stored)>),
    Set(Vec<Stored>),
    /// Bytes, and what held them: `ArrayBuffer`, `Uint8Array`…
    Bytes(Vec<u8>, String),
}

/// A value as it is kept — the clone `put` takes.
pub(super) fn store_value(
    value: &JsValue,
    context: &mut Context,
    depth: usize,
) -> JsResult<Stored> {
    if depth > 200 {
        return Err(dom_error(
            "DataCloneError",
            "The value is nested too deeply (or holds a cycle).",
        ));
    }
    if value.is_undefined() {
        return Ok(Stored::Undefined);
    }
    if value.is_null() {
        return Ok(Stored::Null);
    }
    if let Some(b) = value.as_boolean() {
        return Ok(Stored::Bool(b));
    }
    if let Some(n) = value.as_number() {
        return Ok(Stored::Number(n));
    }
    if let Some(s) = value.as_string() {
        return Ok(Stored::String(s.to_std_string_escaped()));
    }
    if value.is_bigint() {
        return Ok(Stored::BigInt(text_of(value, context)?));
    }
    let Some(object) = value.as_object() else {
        return Err(dom_error(
            "DataCloneError",
            "The value could not be cloned.",
        ));
    };
    if object.is_callable() {
        return Err(dom_error(
            "DataCloneError",
            "A function could not be cloned.",
        ));
    }
    if let Ok(date) = JsDate::from_object(object.clone()) {
        return Ok(Stored::Date(date.get_time(context)?.to_number(context)?));
    }
    if JsArrayBuffer::from_object(object.clone()).is_ok() {
        let bytes = crate::encoding::bytes_of(value, context)?.unwrap_or_default();
        return Ok(Stored::Bytes(bytes, "ArrayBuffer".into()));
    }
    if let Some(bytes) = crate::encoding::bytes_of(value, context)? {
        let kind = object
            .get(js_string!("constructor"), context)
            .ok()
            .and_then(|c| c.as_object())
            .and_then(|c| c.get(js_string!("name"), context).ok())
            .and_then(|n| n.as_string().map(|s| s.to_std_string_escaped()))
            .unwrap_or_else(|| "Uint8Array".into());
        return Ok(Stored::Bytes(bytes, kind));
    }
    if let Ok(map) = JsMap::from_object(object.clone()) {
        let mut pairs = Vec::new();
        for pair in list_from(&map.entries(context)?.into(), context)? {
            let pair = list_from(&pair, context)?;
            let k = store_value(
                pair.first().unwrap_or(&JsValue::undefined()),
                context,
                depth + 1,
            )?;
            let v = store_value(
                pair.get(1).unwrap_or(&JsValue::undefined()),
                context,
                depth + 1,
            )?;
            pairs.push((k, v));
        }
        return Ok(Stored::Map(pairs));
    }
    if let Ok(set) = JsSet::from_object(object.clone()) {
        let mut items = Vec::new();
        for item in list_from(&set.values(context)?.into(), context)? {
            items.push(store_value(&item, context, depth + 1)?);
        }
        return Ok(Stored::Set(items));
    }
    if object.is_array() {
        let mut items = Vec::new();
        for item in list_from(value, context)? {
            items.push(store_value(&item, context, depth + 1)?);
        }
        return Ok(Stored::Array(items));
    }
    let keys_fn = context
        .intrinsics()
        .constructors()
        .object()
        .constructor()
        .get(js_string!("keys"), context)?;
    let keys = crate::call(
        context,
        &keys_fn,
        &JsValue::undefined(),
        std::slice::from_ref(value),
    )?;
    let mut fields = Vec::new();
    for key in list_from(&keys, context)? {
        let name = text_of(&key, context)?;
        let item = object.get(JsString::from(name.as_str()), context)?;
        fields.push((name, store_value(&item, context, depth + 1)?));
    }
    Ok(Stored::Object(fields))
}

/// A kept value, made again in the realm.
pub(super) fn restore_value(stored: &Stored, context: &mut Context) -> JsResult<JsValue> {
    Ok(match stored {
        Stored::Undefined => JsValue::undefined(),
        Stored::Null => JsValue::null(),
        Stored::Bool(b) => (*b).into(),
        Stored::Number(n) => (*n).into(),
        Stored::String(s) => js_text(s),
        Stored::BigInt(s) => {
            boa_engine::JsBigInt::from_string(s).map_or(JsValue::undefined(), JsValue::from)
        }
        Stored::Date(t) => {
            let date = JsDate::new(context);
            date.set_time(*t, context)?;
            date.into()
        }
        Stored::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                out.push(restore_value(item, context)?);
            }
            JsArray::from_iter(out, context).into()
        }
        Stored::Object(fields) => {
            let object = object(context);
            for (name, item) in fields {
                let item = restore_value(item, context)?;
                object.set(JsString::from(name.as_str()), item, false, context)?;
            }
            object.into()
        }
        Stored::Map(pairs) => {
            let map = JsMap::new(context);
            for (k, v) in pairs {
                let k = restore_value(k, context)?;
                let v = restore_value(v, context)?;
                map.set(k, v, context)?;
            }
            map.into()
        }
        Stored::Set(items) => {
            let set = JsSet::new(context);
            for item in items {
                let item = restore_value(item, context)?;
                set.add(item, context)?;
            }
            set.into()
        }
        Stored::Bytes(bytes, kind) => {
            let array = JsUint8Array::from_iter(bytes.clone(), context)?;
            if kind == "ArrayBuffer" {
                array.buffer(context)?
            } else if kind == "Uint8Array" {
                array.into()
            } else {
                // Another view: made by its constructor over the bytes' buffer.
                let buffer = array.buffer(context)?;
                let class = context
                    .global_object()
                    .get(JsString::from(kind.as_str()), context)?;
                match class.as_object() {
                    Some(class) if class.is_constructor() => {
                        class.construct(&[buffer], None, context)?.into()
                    }
                    _ => array.into(),
                }
            }
        }
    })
}

// ─── Databases, stores, indexes ─────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub(super) key_path: Option<KeyPath>,
    pub(super) auto_increment: bool,
    pub(super) next_key: f64,
    #[serde(with = "pairs")]
    pub(super) records: BTreeMap<Key, Stored>,
    pub(super) indexes: BTreeMap<String, Index>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Index {
    pub(super) key_path: KeyPath,
    pub(super) unique: bool,
    pub(super) multi_entry: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub(super) version: u64,
    pub(super) stores: BTreeMap<String, Store>,
}

impl Store {
    /// The index's entries: each record's index key (each item of it, for a multi-entry
    /// index) and its primary key, in order.
    pub(super) fn index_entries(&self, index: &Index) -> Vec<(Key, Key)> {
        let mut out = Vec::new();
        for (primary, value) in &self.records {
            let Some(key) = extract_key(value, &index.key_path) else {
                continue;
            };
            match (index.multi_entry, key) {
                (true, Key::Array(items)) => {
                    let mut items = items;
                    items.sort();
                    items.dedup();
                    for item in items {
                        out.push((item, primary.clone()));
                    }
                }
                (_, key) => out.push((key, primary.clone())),
            }
        }
        out.sort();
        out
    }

    /// Whether putting `value` at `primary` would break a unique index.
    pub(super) fn breaks_unique(&self, primary: &Key, value: &Stored) -> Option<String> {
        for (name, index) in &self.indexes {
            if !index.unique {
                continue;
            }
            let Some(key) = extract_key(value, &index.key_path) else {
                continue;
            };
            let clash = self.records.iter().any(|(pk, other)| {
                pk != primary && extract_key(other, &index.key_path).as_ref() == Some(&key)
            });
            if clash {
                return Some(name.clone());
            }
        }
        None
    }
}

/// Records kept as a list of pairs: JSON's object keys are only strings.
mod pairs {
    use super::{Key, Stored};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(
        records: &BTreeMap<Key, Stored>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let list: Vec<(&Key, &Stored)> = records.iter().collect();
        list.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<Key, Stored>, D::Error> {
        Ok(Vec::<(Key, Stored)>::deserialize(d)?.into_iter().collect())
    }
}

// ─── Transactions, cursors, and background persistence ──────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    ReadOnly,
    ReadWrite,
    VersionChange,
}

/// One write a transaction made, as what it replaced.
pub(super) enum Undo {
    /// The record at `key` was `was` (`None`: there was none).
    Record {
        store: String,
        key: Key,
        was: Option<Stored>,
    },
    /// The store's next generated key was `was`.
    NextKey { store: String, was: f64 },
    /// The store's records were all of these (`clear`).
    Records {
        store: String,
        was: BTreeMap<Key, Stored>,
    },
}

pub(super) struct Transaction {
    pub(super) db: DbKey,
    pub(super) mode: Mode,
    pub(super) stores: Vec<String>,
    pub(super) object: JsObject,
    pub(super) pending: usize,
    pub(super) finished: bool,
    /// The database as it was when a version change began, to put back on abort.
    pub(super) before: Option<Database>,
    /// What a read-write transaction's writes replaced, oldest first, to put back on abort. A
    /// copy of the whole database for each transaction made a cache written note by note copy
    /// everything cached so far once a note.
    pub(super) undo: Vec<Undo>,
    /// The open request a version change belongs to: it succeeds once the change is done.
    pub(super) open_request: Option<JsObject>,
    /// Whether its `complete` has been looked for once already this time round.
    pub(super) checking: bool,
}

pub(super) struct Cursor {
    pub(super) tx: u32,
    pub(super) store: String,
    pub(super) request: JsObject,
    pub(super) object: JsObject,
    /// What it walks: (key, primary key), in its direction.
    pub(super) entries: Vec<(Key, Key)>,
    pub(super) at: usize,
    pub(super) keys_only: bool,
}

/// A thread that serialises databases and writes them, in the order they are handed to it, so
/// the realm's own thread spends a copy on a write rather than the write.
pub(super) struct Writer {
    pub(super) to: std::sync::mpsc::Sender<Job>,
    pub(super) thread: std::thread::JoinHandle<()>,
}

/// What the writer is asked to do with a database's file.
pub(super) enum Job {
    Write(PathBuf, Database),
    /// Removed — after any write of it handed over before.
    Remove(PathBuf),
}

impl Writer {
    pub(super) fn start() -> Option<Self> {
        let (to, from) = std::sync::mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("indexeddb writer".into())
            .spawn(move || {
                for job in from {
                    match job {
                        Job::Write(file, db) => write_database(&file, &db),
                        Job::Remove(file) => {
                            let _ = std::fs::remove_file(file);
                        }
                    }
                }
            })
            .ok()?;
        Some(Self { to, thread })
    }
}

pub(super) fn write_database(file: &Path, db: &Database) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string(db) {
        let _ = std::fs::write(file, text);
    }
}

/// How often changed databases are written, at most, in milliseconds. A database is one file,
/// written whole: writing it at every commit made a cache that grows note by note cost a write
/// of everything cached so far for each note — the window's beat spent on the disk.
pub(super) const FLUSH_EVERY: f64 = 3_000.;

// ─── Store and undo helpers ─────────────────────────────────────────────────────────────────

/// Replays a transaction's undo log onto `db`, newest write first.
pub(super) fn apply_undo(db: &mut Database, undo: Vec<Undo>) {
    for entry in undo.into_iter().rev() {
        match entry {
            Undo::Record { store, key, was } => {
                if let Some(s) = db.stores.get_mut(&store) {
                    match was {
                        Some(value) => {
                            s.records.insert(key, value);
                        }
                        None => {
                            s.records.remove(&key);
                        }
                    }
                }
            }
            Undo::NextKey { store, was } => {
                if let Some(s) = db.stores.get_mut(&store) {
                    s.next_key = was;
                }
            }
            Undo::Records { store, was } => {
                if let Some(s) = db.stores.get_mut(&store) {
                    s.records = was;
                }
            }
        }
    }
}

/// Keeps what a write replaced on its transaction, to put back if it aborts.
pub(super) fn remember(context: &Context, tx: u32, undo: impl IntoIterator<Item = Undo>) {
    let state = idb(context);
    let mut state = state.idb.borrow_mut();
    if let Some(t) = state.transactions.get_mut(&tx)
        && t.before.is_none()
    {
        t.undo.extend(undo);
    }
}

pub(super) fn with_store<R>(
    context: &Context,
    db: &DbKey,
    store: &str,
    f: impl FnOnce(&mut Store) -> R,
) -> JsResult<R> {
    let state = idb(context);
    let mut state = state.idb.borrow_mut();
    let store = state
        .database(db)
        .and_then(|d| d.stores.get_mut(store))
        .ok_or_else(|| dom_error("NotFoundError", "The object store is gone."))?;
    Ok(f(store))
}

/// The entries a read walks: (key, primary key) in order, of the store or the index.
pub(super) fn entries_for(
    context: &Context,
    db: &DbKey,
    store: &str,
    index: Option<&str>,
    range: &Range,
) -> JsResult<Vec<(Key, Key)>> {
    with_store(context, db, store, |s| {
        match index.and_then(|i| s.indexes.get(i)) {
            Some(index) => s
                .index_entries(index)
                .into_iter()
                .filter(|(k, _)| range.contains(k))
                .collect(),
            None => s
                .records
                .keys()
                .filter(|k| range.contains(k))
                .map(|k| (k.clone(), k.clone()))
                .collect(),
        }
    })
}

pub(super) fn record(
    context: &Context,
    db: &DbKey,
    store: &str,
    primary: &Key,
) -> JsResult<Option<Stored>> {
    with_store(context, db, store, |s| s.records.get(primary).cloned())
}
