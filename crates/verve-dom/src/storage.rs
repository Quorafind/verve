//! Where `localStorage` lives between runs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use verve::origin::OriginValue;

/// Where `localStorage` lives between runs.
pub trait StorageBackend {
    fn load(&self) -> BTreeMap<String, String>;
    fn save(&self, items: &BTreeMap<String, String>);

    /// 浏览器按当前文档源选取共享区域。文件后端仍使用安装时加载的文档副本。
    fn shared_area(
        &self,
        _origin: OriginValue,
        _session: bool,
    ) -> Option<Arc<Mutex<WebStorageArea>>> {
        None
    }

    /// 一次操作只访问当前源的一个区域。文件后端交回原操作，由文档读写自己的副本。
    fn access(
        &self,
        origin: OriginValue,
        session: bool,
        op: StorageOperation,
    ) -> Result<StorageReply, StorageOperation> {
        let Some(area) = self.shared_area(origin, session) else {
            return Err(op);
        };
        Ok(area.lock().unwrap_or_else(|e| e.into_inner()).access(op))
    }

    /// 带当前文档 URL 的存储操作，便于宿主向同源兄弟标签派发 `StorageEvent`。
    fn access_with_url(
        &self,
        origin: OriginValue,
        session: bool,
        _url: &str,
        op: StorageOperation,
    ) -> Result<StorageReply, StorageOperation> {
        self.access(origin, session, op)
    }
}

/// 一次 `localStorage` 实质变更的差异，用于向同 Profile 其他同源窗口广播 `StorageEvent`。
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct StorageDelta {
    pub key: Option<String>,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

/// 同一源的实时存储。按键维护已用字节数，写入和配额检查在同一把锁内完成。
#[derive(Default)]
pub struct WebStorageArea {
    pub(crate) items: BTreeMap<String, String>,
    bytes: usize,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum StorageChange {
    Set(String, String),
    Remove(String),
    Clear,
}

/// 保留操作的粒度：读单键时不复制整个区域，写入时也不覆盖其他标签的并发修改。
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum StorageOperation {
    Read(StorageRead),
    Change(StorageChange),
}

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum StorageRead {
    Get(String),
    Has(String),
    Key(usize),
    Length,
    Keys,
}

#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum StorageReply {
    Value(Option<String>),
    Flag(bool),
    Length(usize),
    Keys(Vec<String>),
}

#[cfg(feature = "renderer-process")]
impl StorageOperation {
    /// 超过整个区域配额的键不可能存在。超大写入也应返回配额错误，不能撑爆进程通道。
    pub fn over_quota_reply(&self) -> Option<StorageReply> {
        let limit = WebStorageArea::LIMIT;
        match self {
            Self::Change(StorageChange::Set(k, v)) if k.len() + v.len() > limit => {
                Some(StorageReply::Flag(false))
            }
            Self::Change(StorageChange::Remove(k)) if k.len() > limit => {
                Some(StorageReply::Flag(true))
            }
            Self::Read(StorageRead::Get(k)) if k.len() > limit => Some(StorageReply::Value(None)),
            Self::Read(StorageRead::Has(k)) if k.len() > limit => Some(StorageReply::Flag(false)),
            _ => None,
        }
    }
}

impl StorageRead {
    pub(crate) fn read(self, items: &BTreeMap<String, String>) -> StorageReply {
        match self {
            Self::Get(key) => StorageReply::Value(items.get(&key).cloned()),
            Self::Has(key) => StorageReply::Flag(items.contains_key(&key)),
            Self::Key(index) => StorageReply::Value(items.keys().nth(index).cloned()),
            Self::Length => StorageReply::Length(items.len()),
            Self::Keys => StorageReply::Keys(items.keys().cloned().collect()),
        }
    }
}

impl StorageChange {
    pub(crate) fn apply(self, items: &mut BTreeMap<String, String>) {
        match self {
            Self::Set(key, value) => {
                items.insert(key, value);
            }
            Self::Remove(key) => {
                items.remove(&key);
            }
            Self::Clear => items.clear(),
        }
    }
}

impl WebStorageArea {
    const LIMIT: usize = 5 * 1024 * 1024;

    pub fn access(&mut self, op: StorageOperation) -> StorageReply {
        self.access_with_delta(op).0
    }

    /// 执行一次存储操作，并在写入实际改变了键值时返回对应的 [`StorageDelta`]。
    pub fn access_with_delta(
        &mut self,
        op: StorageOperation,
    ) -> (StorageReply, Option<StorageDelta>) {
        match op {
            StorageOperation::Read(read) => (read.read(&self.items), None),
            StorageOperation::Change(change) => {
                let (ok, delta) = self.change_with_delta(change);
                (StorageReply::Flag(ok), delta)
            }
        }
    }

    /// 从宿主快照恢复，沿用脚本写入时的配额，拒绝部分还原。
    pub fn restore(items: BTreeMap<String, String>) -> Option<Self> {
        let bytes = items.iter().map(|(k, v)| k.len() + v.len()).sum();
        (bytes <= Self::LIMIT).then_some(Self {
            items,
            bytes,
            notify: None,
        })
    }

    /// 在变更完成后仅用于发出非阻塞通知，回调不能再访问本区域。
    pub fn on_change(&mut self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.notify = Some(notify);
    }

    /// 供宿主在后台读取快照。
    pub fn items(&self) -> &BTreeMap<String, String> {
        &self.items
    }

    #[cfg(test)]
    pub(crate) fn change(&mut self, change: StorageChange) -> bool {
        self.change_with_delta(change).0
    }

    /// 应用一次变更并在状态实际变化时返回 `(true, Some(StorageDelta))`；未变化返回 `(true, None)`；超配额返回 `(false, None)`。
    pub fn change_with_delta(&mut self, change: StorageChange) -> (bool, Option<StorageDelta>) {
        let (bytes, delta) = match &change {
            StorageChange::Set(key, value) => match self.items.get(key) {
                Some(old) if old == value => return (true, None),
                Some(old) => (
                    self.bytes - old.len() + value.len(),
                    StorageDelta {
                        key: Some(key.clone()),
                        old_value: Some(old.clone()),
                        new_value: Some(value.clone()),
                    },
                ),
                None => (
                    self.bytes + key.len() + value.len(),
                    StorageDelta {
                        key: Some(key.clone()),
                        old_value: None,
                        new_value: Some(value.clone()),
                    },
                ),
            },
            StorageChange::Remove(key) => match self.items.get(key) {
                Some(old) => (
                    self.bytes - key.len() - old.len(),
                    StorageDelta {
                        key: Some(key.clone()),
                        old_value: Some(old.clone()),
                        new_value: None,
                    },
                ),
                None => return (true, None),
            },
            StorageChange::Clear if self.items.is_empty() => return (true, None),
            StorageChange::Clear => (
                0,
                StorageDelta {
                    key: None,
                    old_value: None,
                    new_value: None,
                },
            ),
        };
        if bytes > Self::LIMIT {
            return (false, None);
        }
        change.apply(&mut self.items);
        self.bytes = bytes;
        if let Some(notify) = &self.notify {
            notify();
        }
        (true, Some(delta))
    }
}

/// `localStorage` kept as one JSON file.
pub struct FileStorage(pub PathBuf);

impl StorageBackend for FileStorage {
    fn load(&self) -> BTreeMap<String, String> {
        std::fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, items: &BTreeMap<String, String>) {
        if let Some(parent) = self.0.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(items) {
            let _ = std::fs::write(&self.0, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StorageChange::{Clear, Remove, Set};
    use super::WebStorageArea;

    #[test]
    fn restored_storage_notifies_only_on_successful_changes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let changes = Arc::new(AtomicUsize::new(0));
        let signal = changes.clone();
        let mut area = WebStorageArea::restore([("key".into(), "value".into())].into())
            .expect("small snapshot");
        area.on_change(Arc::new(move || {
            signal.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(area.change(Set("key".into(), "value".into())));
        assert!(area.change(Remove("missing".into())));
        assert_eq!(changes.load(Ordering::Relaxed), 0);
        assert!(area.change(Set("key".into(), "new".into())));
        assert_eq!(area.items()["key"], "new");
        assert!(area.change(Clear));
        assert_eq!(changes.load(Ordering::Relaxed), 2);
        let oversized = [("x".into(), "a".repeat(WebStorageArea::LIMIT))].into();
        assert!(WebStorageArea::restore(oversized).is_none());
    }

    #[test]
    fn shared_storage_limit_is_atomic_and_reclaimed_on_replace_remove_and_clear() {
        let mut area = WebStorageArea::default();
        let limit = WebStorageArea::LIMIT;
        assert!(area.change(Set("a".into(), "x".repeat(limit - 1))));
        assert!(!area.change(Set("b".into(), String::new())));
        assert!(!area.change(Set("a".into(), "x".repeat(limit))));
        assert_eq!(area.items["a"].len(), limit - 1);
        assert_eq!(area.bytes, limit);
        assert!(area.change(Set("a".into(), "界".into())));
        assert_eq!(area.bytes, 4);
        assert!(area.change(Remove("missing".into())));
        assert_eq!(area.bytes, 4);
        assert!(area.change(Remove("a".into())));
        assert_eq!(area.bytes, 0);
        assert!(area.change(Set("key".into(), "value".into())));
        assert!(area.change(Clear));
        assert_eq!(area.bytes, 0);
        assert!(area.items.is_empty());
    }
}
