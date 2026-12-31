//! Profile 级跨进程消息与存储代理：
//! - `EventBroker<T>`：用于同 Profile 跨渲染进程广播 `localStorage` `StorageEvent` 与 `BroadcastChannel`；
//! - `IdbStore`：用于零文件系统沙箱渲染进程经宿主共享、隔离并持久化 IndexedDB。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use verve::IdbBackend;
use verve::origin::OriginValue;
use verve_dom::StorageDelta;

use super::persistable_origin;

/// 单个 IndexedDB 数据库名的最大字节数。
pub(crate) const MAX_IDB_NAME_BYTES: usize = 4 * 1024;
/// 单个 IndexedDB 数据库快照的最大字节数（16 MiB）。
pub(crate) const MAX_IDB_DB_BYTES: usize = 16 * 1024 * 1024;
/// 单个源的 IndexedDB 总配额（64 MiB）。
pub(crate) const MAX_IDB_ORIGIN_BYTES: usize = 64 * 1024 * 1024;
/// 单个源最多保存的 IndexedDB 数据库个数。
pub(crate) const MAX_IDB_DATABASES_PER_ORIGIN: usize = 128;

#[derive(Clone, Debug)]
pub(crate) struct StorageNotice {
    pub origin: OriginValue,
    pub delta: StorageDelta,
    pub url: String,
}

#[derive(Clone, Debug)]
pub(crate) struct BroadcastNotice {
    pub origin: OriginValue,
    pub name: String,
    pub payload: Vec<u8>,
}

type Listener<T> = Arc<dyn Fn(T) + Send + Sync>;

struct BrokerInner<T> {
    next_id: u64,
    listeners: Vec<(u64, Listener<T>)>,
}

impl<T> Default for BrokerInner<T> {
    fn default() -> Self {
        Self {
            next_id: 0,
            listeners: Vec::new(),
        }
    }
}

/// 同 Profile 内的非阻塞发布-订阅代理，订阅由 [`Subscription`] RAII 自动注销。
pub(crate) struct EventBroker<T> {
    inner: Arc<Mutex<BrokerInner<T>>>,
}

impl<T> Clone for EventBroker<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Default for EventBroker<T> {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
        }
    }
}

/// 持有期间保持订阅，释放时自动从 [`EventBroker`] 移除，避免退役标签页泄漏回调。
pub(crate) struct Subscription<T> {
    id: u64,
    inner: Arc<Mutex<BrokerInner<T>>>,
}

impl<T> Subscription<T> {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.listeners.retain(|(id, _)| *id != self.id);
    }
}

impl<T: Clone + Send + Sync + 'static> EventBroker<T> {
    pub(crate) fn subscribe(&self, listener: Listener<T>) -> Subscription<T> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.next_id = inner.next_id.saturating_add(1);
        let id = inner.next_id;
        inner.listeners.push((id, listener));
        Subscription {
            id,
            inner: Arc::clone(&self.inner),
        }
    }

    /// 向除 `sender_id` 以外的所有订阅者广播通知。派发前释放锁，避免重入死锁。
    pub(crate) fn publish(&self, sender_id: u64, notice: T) {
        let targets: Vec<Listener<T>> = {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner
                .listeners
                .iter()
                .filter(|(id, _)| *id != sender_id)
                .map(|(_, cb)| Arc::clone(cb))
                .collect()
        };
        for cb in targets {
            cb(notice.clone());
        }
    }
}

#[derive(serde::Deserialize)]
struct DbVersionProbe {
    version: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct IdbEntry {
    pub version: u64,
    pub data: Vec<u8>,
}

impl IdbEntry {
    pub(crate) fn parse(data: Vec<u8>) -> Option<Self> {
        if data.len() > MAX_IDB_DB_BYTES || std::str::from_utf8(&data).is_err() {
            return None;
        }
        let probe: DbVersionProbe = serde_json::from_slice(&data).ok()?;
        Some(Self {
            version: probe.version,
            data,
        })
    }
}

type OriginDbs = HashMap<String, IdbEntry>;

/// Profile 级按源分区的 IndexedDB 宿主存储，与加密 Profile 持久化共用生命周期。
#[derive(Clone, Default)]
pub(crate) struct IdbStore {
    origins: Arc<Mutex<HashMap<OriginValue, OriginDbs>>>,
}

impl IdbStore {
    pub(crate) fn load(&self, origin: &OriginValue, name: &str) -> Option<Vec<u8>> {
        if origin.is_opaque() || name.len() > MAX_IDB_NAME_BYTES {
            return None;
        }
        let guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(origin)
            .and_then(|dbs| dbs.get(name))
            .map(|entry| entry.data.clone())
    }

    pub(crate) fn save(&self, origin: &OriginValue, name: &str, data: Vec<u8>) -> bool {
        if origin.is_opaque() || name.len() > MAX_IDB_NAME_BYTES {
            return false;
        }
        let Some(entry) = IdbEntry::parse(data) else {
            return false;
        };
        let mut guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        let dbs = guard.entry(origin.clone()).or_default();
        if !dbs.contains_key(name) && dbs.len() >= MAX_IDB_DATABASES_PER_ORIGIN {
            return false;
        }
        let existing_total: usize = dbs
            .iter()
            .filter(|(k, _)| k.as_str() != name)
            .map(|(k, v)| k.len() + v.data.len())
            .sum();
        if existing_total
            .saturating_add(name.len())
            .saturating_add(entry.data.len())
            > MAX_IDB_ORIGIN_BYTES
        {
            return false;
        }
        dbs.insert(name.to_owned(), entry);
        true
    }

    pub(crate) fn delete(&self, origin: &OriginValue, name: &str) -> bool {
        if origin.is_opaque() || name.len() > MAX_IDB_NAME_BYTES {
            return false;
        }
        let mut guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(dbs) = guard.get_mut(origin) else {
            return false;
        };
        let removed = dbs.remove(name).is_some();
        if dbs.is_empty() {
            guard.remove(origin);
        }
        removed
    }

    pub(crate) fn list(&self, origin: &OriginValue) -> Vec<(String, u64)> {
        if origin.is_opaque() {
            return Vec::new();
        }
        let guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(dbs) = guard.get(origin) else {
            return Vec::new();
        };
        let mut out: Vec<(String, u64)> = dbs
            .iter()
            .map(|(name, entry)| (name.clone(), entry.version))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub(crate) fn clear(&self) {
        self.origins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// 提取可持久化 HTTP(S) 源的快照（JSON 文本），供加密 Profile 写入器序列化。
    pub(crate) fn snapshot_persistable(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        let guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = BTreeMap::new();
        for (origin, dbs) in guard.iter() {
            if !persistable_origin(origin) || dbs.is_empty() {
                continue;
            }
            let mut per_origin = BTreeMap::new();
            for (name, entry) in dbs {
                if let Ok(text) = std::str::from_utf8(&entry.data) {
                    per_origin.insert(name.clone(), text.to_owned());
                }
            }
            if !per_origin.is_empty() {
                out.insert(origin.serialize(), per_origin);
            }
        }
        out
    }

    /// 从加密 Profile 恢复已保存数据库；内存中同源同名库优先，避免覆盖新写入。
    pub(crate) fn restore(&self, saved: HashMap<OriginValue, OriginDbs>) {
        let mut guard = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        for (origin, dbs) in saved {
            let slot = guard.entry(origin).or_default();
            for (name, entry) in dbs {
                slot.entry(name).or_insert(entry);
            }
        }
    }
}

/// 绑定持久化信号器的 [`IdbBackend`] 适配器，供同进程与跨进程统一复用。
pub(crate) struct ProfileIdbBackend {
    store: IdbStore,
    saver: Arc<super::persistence::Saver>,
}

impl ProfileIdbBackend {
    pub(super) fn new(store: IdbStore, saver: Arc<super::persistence::Saver>) -> Self {
        Self { store, saver }
    }
}

impl IdbBackend for ProfileIdbBackend {
    fn load(&self, origin: &OriginValue, name: &str) -> Option<Vec<u8>> {
        self.store.load(origin, name)
    }

    fn save(&self, origin: &OriginValue, name: &str, data: Vec<u8>) -> bool {
        let saved = self.store.save(origin, name, data);
        if saved && persistable_origin(origin) {
            self.saver.changed();
        }
        saved
    }

    fn delete(&self, origin: &OriginValue, name: &str) {
        if self.store.delete(origin, name) && persistable_origin(origin) {
            self.saver.changed();
        }
    }

    fn list(&self, origin: &OriginValue) -> Vec<(String, u64)> {
        self.store.list(origin)
    }
}
