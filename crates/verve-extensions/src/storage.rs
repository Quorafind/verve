//! Per-extension isolated `chrome.storage` backend (`local`, `sync`, `session`, `managed`).
//!
//! Enforces Chrome quota limits (`QUOTA_BYTES`, `QUOTA_BYTES_PER_ITEM`, `MAX_ITEMS`), fires
//! structured change notifications (`chrome.storage.onChanged`), and atomically persists `local`
//! and `sync` areas under the profile's extension storage directory.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::ExtensionId;
use crate::ipc::{StorageOp, StorageReply};

/// Remote IPC backend allowing out-of-process content scripts and extension workers to proxy
/// `chrome.storage.*` operations to the authoritative host [`ExtensionStorage`].
pub trait RemoteStorageClient: Send + Sync {
    /// Executes one [`StorageOp`] on the host.
    fn execute(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String>;

    /// Updates `chrome.storage.session` access level on the host.
    fn set_session_access_level(
        &self,
        extension_id: &ExtensionId,
        level: StorageAccessLevel,
    ) -> Result<(), String>;
}

/// Chrome `storage.local` default quota (10 MiB, unlimited with `unlimitedStorage` permission).
pub const LOCAL_QUOTA_BYTES: usize = 10 * 1024 * 1024;
/// Chrome `storage.sync` total quota (100 KiB).
pub const SYNC_QUOTA_BYTES: usize = 102_400;
/// Chrome `storage.sync` per-item quota (8 KiB).
pub const SYNC_QUOTA_BYTES_PER_ITEM: usize = 8_192;
/// Chrome `storage.sync` max item count.
pub const SYNC_MAX_ITEMS: usize = 512;
/// Chrome `storage.session` quota (10 MiB).
pub const SESSION_QUOTA_BYTES: usize = 10 * 1024 * 1024;

/// Named storage area in `chrome.storage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageAreaKind {
    Local,
    Sync,
    Session,
    Managed,
}

impl StorageAreaKind {
    /// Area name passed as the second argument of `chrome.storage.onChanged`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Sync => "sync",
            Self::Session => "session",
            Self::Managed => "managed",
        }
    }
}

/// Access level for `chrome.storage.session.setAccessLevel`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageAccessLevel {
    #[default]
    TrustedContexts,
    TrustedAndUntrustedContexts,
}

/// One changed key entry delivered to `chrome.storage.onChanged`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_value: Option<Value>,
}

/// Batch of key changes for a single extension and storage area.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StorageChangedEvent {
    pub extension_id: ExtensionId,
    pub area: StorageAreaKind,
    pub changes: BTreeMap<String, StorageChange>,
}

/// Listener invoked when an extension's storage mutates.
pub type StorageChangeListener = Arc<dyn Fn(StorageChangedEvent) + Send + Sync>;

const COMPRESS_VALUE_THRESHOLD: usize = 1024;

#[derive(Clone)]
enum StoredValue {
    Inline {
        value: Value,
        serialized_len: usize,
    },
    Compressed {
        deflated: Box<[u8]>,
        serialized_len: usize,
    },
}

impl StoredValue {
    fn from_value(value: Value) -> Self {
        let json = serde_json::to_vec(&value).unwrap_or_default();
        let serialized_len = json.len();
        if serialized_len >= COMPRESS_VALUE_THRESHOLD {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
            if enc.write_all(&json).is_ok()
                && let Ok(out) = enc.finish()
                && out.len() + 32 < serialized_len
            {
                return Self::Compressed {
                    deflated: out.into_boxed_slice(),
                    serialized_len,
                };
            }
        }
        Self::Inline {
            value,
            serialized_len,
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Inline { value, .. } => value.clone(),
            Self::Compressed { deflated, .. } => {
                let mut dec = DeflateDecoder::new(deflated.as_ref());
                let mut raw = Vec::new();
                if dec.read_to_end(&mut raw).is_ok() {
                    serde_json::from_slice(&raw).unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            }
        }
    }

    fn serialized_len(&self) -> usize {
        match self {
            Self::Inline { serialized_len, .. } | Self::Compressed { serialized_len, .. } => {
                *serialized_len
            }
        }
    }

    fn resident_bytes(&self) -> usize {
        match self {
            Self::Inline { value, .. } => size_of::<Self>() + json_value_heap_bytes(value),
            Self::Compressed { deflated, .. } => size_of::<Self>() + deflated.len(),
        }
    }
}

#[derive(Default)]
struct ExtensionBucket {
    local: BTreeMap<String, StoredValue>,
    sync: BTreeMap<String, StoredValue>,
    session: BTreeMap<String, StoredValue>,
    managed: BTreeMap<String, StoredValue>,
    session_access: StorageAccessLevel,
}

/// Thread-safe, per-profile extension storage service (or an IPC-backed client proxy).
#[derive(Clone)]
pub struct ExtensionStorage {
    root_dir: Option<PathBuf>,
    buckets: Arc<Mutex<BTreeMap<ExtensionId, ExtensionBucket>>>,
    listeners: Arc<Mutex<Vec<StorageChangeListener>>>,
    remote: Option<Arc<dyn RemoteStorageClient>>,
    hard_cap_bytes: Arc<AtomicU64>,
}

impl Default for ExtensionStorage {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl ExtensionStorage {
    /// Creates an in-memory storage backend (for ephemeral sessions and unit tests).
    pub fn in_memory() -> Self {
        Self {
            root_dir: None,
            buckets: Arc::default(),
            listeners: Arc::default(),
            remote: None,
            hard_cap_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Creates a disk-backed storage backend rooted at `<profile>/extension-storage`.
    pub fn persistent(root_dir: PathBuf) -> Self {
        Self {
            root_dir: Some(root_dir),
            buckets: Arc::default(),
            listeners: Arc::default(),
            remote: None,
            hard_cap_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Creates an IPC-backed proxy storage client delegating all operations to the host process.
    pub fn remote(client: Arc<dyn RemoteStorageClient>) -> Self {
        Self {
            root_dir: None,
            buckets: Arc::default(),
            listeners: Arc::default(),
            remote: Some(client),
            hard_cap_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Configures a hard per-extension host RAM ceiling (`0` disables the cap) enforced even when
    /// an extension declares `unlimitedStorage`.
    pub fn set_hard_memory_cap(&self, cap_bytes: u64) {
        self.hard_cap_bytes.store(cap_bytes, Ordering::Relaxed);
    }

    /// Estimates resident host heap bytes currently held in memory across all storage areas for
    /// `extension_id` without triggering disk loads.
    pub fn estimated_bytes_for_extension(&self, extension_id: &ExtensionId) -> usize {
        let buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = buckets.get(extension_id) else {
            return 0;
        };
        bucket_resident_bytes(bucket)
    }

    /// Executes a [`StorageOp`] against either the remote IPC proxy or the local authoritative
    /// store (enforcing `session_access_level`, quotas, persistence, and `onChanged`).
    pub fn execute_op(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
        unlimited_storage: bool,
        is_content_script: bool,
    ) -> Result<StorageReply, String> {
        if let Some(remote) = &self.remote {
            return remote.execute(extension_id, area, op);
        }
        if area == StorageAreaKind::Session
            && is_content_script
            && self.session_access_level(extension_id)
                != StorageAccessLevel::TrustedAndUntrustedContexts
        {
            return Err(
                "Access to chrome.storage.session is not allowed from untrusted contexts."
                    .to_owned(),
            );
        }
        match op {
            StorageOp::Get(keys) => Ok(StorageReply::Items(self.read_items(
                extension_id,
                area,
                keys.as_ref(),
            ))),
            StorageOp::GetBytesInUse(keys) => Ok(StorageReply::Bytes(self.bytes_in_use(
                extension_id,
                area,
                keys.as_deref(),
            ))),
            StorageOp::Set(items) => {
                self.write_items(extension_id, area, items, unlimited_storage)?;
                Ok(StorageReply::Ok)
            }
            StorageOp::Remove(keys) => {
                self.remove_items(extension_id, area, &keys)?;
                Ok(StorageReply::Ok)
            }
            StorageOp::Clear => {
                self.clear_area(extension_id, area)?;
                Ok(StorageReply::Ok)
            }
        }
    }

    /// Subscribes to `chrome.storage.onChanged` notifications.
    pub fn subscribe(&self, listener: StorageChangeListener) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    /// Configures read-only enterprise/managed storage values for an extension.
    pub fn set_managed(&self, extension_id: &ExtensionId, items: BTreeMap<String, Value>) {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = self.ensure_loaded(&mut buckets, extension_id);
        bucket.managed = items
            .into_iter()
            .map(|(k, v)| (k, StoredValue::from_value(v)))
            .collect();
    }

    /// Sets session storage access level (`TRUSTED_CONTEXTS` vs `TRUSTED_AND_UNTRUSTED_CONTEXTS`).
    pub fn set_session_access_level(&self, extension_id: &ExtensionId, level: StorageAccessLevel) {
        if let Some(remote) = &self.remote {
            let _ = remote.set_session_access_level(extension_id, level);
            return;
        }
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = self.ensure_loaded(&mut buckets, extension_id);
        bucket.session_access = level;
    }

    /// Returns the current session storage access level for `extension_id`.
    pub fn session_access_level(&self, extension_id: &ExtensionId) -> StorageAccessLevel {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_loaded(&mut buckets, extension_id)
            .session_access
    }

    /// Reads keys (`None` = all keys; `Some(defaults)` = only specified keys with fallback values).
    pub fn read_items(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        keys: Option<&BTreeMap<String, Option<Value>>>,
    ) -> BTreeMap<String, Value> {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = self.ensure_loaded(&mut buckets, extension_id);
        let map = area_map(bucket, area);
        match keys {
            None => map.iter().map(|(k, v)| (k.clone(), v.to_value())).collect(),
            Some(requested) => {
                let mut out = BTreeMap::new();
                for (key, default_val) in requested {
                    if let Some(found) = map.get(key) {
                        out.insert(key.clone(), found.to_value());
                    } else if let Some(def) = default_val {
                        out.insert(key.clone(), def.clone());
                    }
                }
                out
            }
        }
    }

    /// Computes serialized byte usage matching Chrome's `getBytesInUse`.
    pub fn bytes_in_use(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        keys: Option<&[String]>,
    ) -> usize {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = self.ensure_loaded(&mut buckets, extension_id);
        let map = area_map(bucket, area);
        match keys {
            None => map.iter().map(|(k, v)| k.len() + v.serialized_len()).sum(),
            Some(list) => list
                .iter()
                .filter_map(|k| map.get(k).map(|v| k.len() + v.serialized_len()))
                .sum(),
        }
    }

    /// Writes `items` into `area`, enforcing Chrome quotas and notifying `onChanged` listeners.
    pub fn write_items(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        items: BTreeMap<String, Value>,
        unlimited_storage: bool,
    ) -> Result<(), String> {
        if area == StorageAreaKind::Managed {
            return Err("chrome.storage.managed is read-only.".to_owned());
        }
        let event = {
            let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
            let bucket = self.ensure_loaded(&mut buckets, extension_id);
            let total_serialized_before = bucket_serialized_bytes(bucket);
            let map = area_map_mut(bucket, area);
            let current_area_serialized = map_serialized_bytes(map);
            let mut candidate = map.clone();
            let mut changes = BTreeMap::new();
            for (k, v) in items {
                let stored = StoredValue::from_value(v.clone());
                let old = candidate.insert(k.clone(), stored).map(|sv| sv.to_value());
                if old.as_ref() != Some(&v) {
                    changes.insert(
                        k,
                        StorageChange {
                            old_value: old,
                            new_value: Some(v),
                        },
                    );
                }
            }
            enforce_quota(area, &candidate, unlimited_storage)?;
            let hard_cap = self.hard_cap_bytes.load(Ordering::Relaxed);
            if hard_cap > 0 {
                let candidate_serialized = map_serialized_bytes(&candidate);
                let other_serialized =
                    total_serialized_before.saturating_sub(current_area_serialized);
                if (other_serialized + candidate_serialized) as u64 > hard_cap {
                    return Err("Extension host storage memory cap exceeded.".to_owned());
                }
            }
            *map = candidate;
            self.persist_area(extension_id, area, map)?;
            (!changes.is_empty()).then(|| StorageChangedEvent {
                extension_id: extension_id.clone(),
                area,
                changes,
            })
        };
        if let Some(ev) = event {
            self.notify(ev);
        }
        Ok(())
    }

    /// Removes `keys` from `area` and notifies `onChanged`.
    pub fn remove_items(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        keys: &[String],
    ) -> Result<(), String> {
        if area == StorageAreaKind::Managed {
            return Err("chrome.storage.managed is read-only.".to_owned());
        }
        let event = {
            let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
            let bucket = self.ensure_loaded(&mut buckets, extension_id);
            let map = area_map_mut(bucket, area);
            let mut changes = BTreeMap::new();
            for k in keys {
                if let Some(old) = map.remove(k) {
                    changes.insert(
                        k.clone(),
                        StorageChange {
                            old_value: Some(old.to_value()),
                            new_value: None,
                        },
                    );
                }
            }
            if !changes.is_empty() {
                self.persist_area(extension_id, area, map)?;
            }
            (!changes.is_empty()).then(|| StorageChangedEvent {
                extension_id: extension_id.clone(),
                area,
                changes,
            })
        };
        if let Some(ev) = event {
            self.notify(ev);
        }
        Ok(())
    }

    /// Clears all keys in `area` and notifies `onChanged`.
    pub fn clear_area(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
    ) -> Result<(), String> {
        if area == StorageAreaKind::Managed {
            return Err("chrome.storage.managed is read-only.".to_owned());
        }
        let event = {
            let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
            let bucket = self.ensure_loaded(&mut buckets, extension_id);
            let map = area_map_mut(bucket, area);
            let mut changes = BTreeMap::new();
            for (k, old) in std::mem::take(map) {
                changes.insert(
                    k,
                    StorageChange {
                        old_value: Some(old.to_value()),
                        new_value: None,
                    },
                );
            }
            if !changes.is_empty() {
                self.persist_area(extension_id, area, map)?;
            }
            (!changes.is_empty()).then(|| StorageChangedEvent {
                extension_id: extension_id.clone(),
                area,
                changes,
            })
        };
        if let Some(ev) = event {
            self.notify(ev);
        }
        Ok(())
    }

    /// Removes all persisted and in-memory storage for an uninstalled extension.
    pub fn purge_extension(&self, extension_id: &ExtensionId) {
        self.buckets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(extension_id);
        if let Some(root) = &self.root_dir {
            let _ = fs::remove_dir_all(root.join(extension_id.as_str()));
        }
    }

    fn ensure_loaded<'a>(
        &self,
        buckets: &'a mut BTreeMap<ExtensionId, ExtensionBucket>,
        extension_id: &ExtensionId,
    ) -> &'a mut ExtensionBucket {
        buckets.entry(extension_id.clone()).or_insert_with(|| {
            let mut bucket = ExtensionBucket::default();
            if let Some(root) = &self.root_dir {
                let dir = root.join(extension_id.as_str());
                bucket.local = load_json_map(&dir.join("local.json"));
                bucket.sync = load_json_map(&dir.join("sync.json"));
            }
            bucket
        })
    }

    fn persist_area(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        map: &BTreeMap<String, StoredValue>,
    ) -> Result<(), String> {
        if !matches!(area, StorageAreaKind::Local | StorageAreaKind::Sync) {
            return Ok(());
        }
        let Some(root) = &self.root_dir else {
            return Ok(());
        };
        let dir = root.join(extension_id.as_str());
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = dir.join(format!("{}.json", area.as_str()));
        let tmp = dir.join(format!("{}.{}.tmp", area.as_str(), std::process::id()));
        let plain: BTreeMap<&String, Value> = map.iter().map(|(k, v)| (k, v.to_value())).collect();
        let data = serde_json::to_vec(&plain).map_err(|e| e.to_string())?;
        fs::write(&tmp, &data).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &file).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })
    }

    fn notify(&self, event: StorageChangedEvent) {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(event.clone());
        }
    }
}

fn area_map(bucket: &ExtensionBucket, area: StorageAreaKind) -> &BTreeMap<String, StoredValue> {
    match area {
        StorageAreaKind::Local => &bucket.local,
        StorageAreaKind::Sync => &bucket.sync,
        StorageAreaKind::Session => &bucket.session,
        StorageAreaKind::Managed => &bucket.managed,
    }
}

fn area_map_mut(
    bucket: &mut ExtensionBucket,
    area: StorageAreaKind,
) -> &mut BTreeMap<String, StoredValue> {
    match area {
        StorageAreaKind::Local => &mut bucket.local,
        StorageAreaKind::Sync => &mut bucket.sync,
        StorageAreaKind::Session => &mut bucket.session,
        StorageAreaKind::Managed => &mut bucket.managed,
    }
}

fn map_resident_bytes(map: &BTreeMap<String, StoredValue>) -> usize {
    map.iter()
        .map(|(k, v)| size_of::<String>() + k.len() + v.resident_bytes())
        .sum()
}

fn map_serialized_bytes(map: &BTreeMap<String, StoredValue>) -> usize {
    map.iter().map(|(k, v)| k.len() + v.serialized_len()).sum()
}

fn bucket_resident_bytes(bucket: &ExtensionBucket) -> usize {
    map_resident_bytes(&bucket.local)
        + map_resident_bytes(&bucket.sync)
        + map_resident_bytes(&bucket.session)
        + map_resident_bytes(&bucket.managed)
}

fn bucket_serialized_bytes(bucket: &ExtensionBucket) -> usize {
    map_serialized_bytes(&bucket.local)
        + map_serialized_bytes(&bucket.sync)
        + map_serialized_bytes(&bucket.session)
        + map_serialized_bytes(&bucket.managed)
}

fn json_value_heap_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.len(),
        Value::Array(arr) => {
            arr.len() * size_of::<Value>() + arr.iter().map(json_value_heap_bytes).sum::<usize>()
        }
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| size_of::<(String, Value)>() + k.len() + json_value_heap_bytes(v))
            .sum(),
    }
}

fn enforce_quota(
    area: StorageAreaKind,
    map: &BTreeMap<String, StoredValue>,
    unlimited: bool,
) -> Result<(), String> {
    match area {
        StorageAreaKind::Local => {
            if unlimited {
                return Ok(());
            }
            let total = map_serialized_bytes(map);
            if total > LOCAL_QUOTA_BYTES {
                return Err("QUOTA_BYTES quota exceeded".to_owned());
            }
        }
        StorageAreaKind::Sync => {
            if map.len() > SYNC_MAX_ITEMS {
                return Err("MAX_ITEMS quota exceeded".to_owned());
            }
            let mut total = 0usize;
            for (k, v) in map {
                let sz = k.len() + v.serialized_len();
                if sz > SYNC_QUOTA_BYTES_PER_ITEM {
                    return Err("QUOTA_BYTES_PER_ITEM quota exceeded".to_owned());
                }
                total += sz;
            }
            if total > SYNC_QUOTA_BYTES {
                return Err("QUOTA_BYTES quota exceeded".to_owned());
            }
        }
        StorageAreaKind::Session => {
            let total = map_serialized_bytes(map);
            if total > SESSION_QUOTA_BYTES {
                return Err("QUOTA_BYTES quota exceeded".to_owned());
            }
        }
        StorageAreaKind::Managed => return Err("chrome.storage.managed is read-only.".to_owned()),
    }
    Ok(())
}

fn load_json_map(path: &Path) -> BTreeMap<String, StoredValue> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BTreeMap<String, Value>>(&text).ok())
        .map(|raw| {
            raw.into_iter()
                .map(|(k, v)| (k, StoredValue::from_value(v)))
                .collect()
        })
        .unwrap_or_default()
}
