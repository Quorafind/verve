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
}

/// 同一源的实时存储。按键维护已用字节数，写入和配额检查在同一把锁内完成。
#[derive(Default)]
pub struct WebStorageArea {
    pub(crate) items: BTreeMap<String, String>,
    bytes: usize,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub(crate) enum StorageChange {
    Set(String, String),
    Remove(String),
    Clear,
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

    pub(crate) fn change(&mut self, change: StorageChange) -> bool {
        let bytes = match &change {
            StorageChange::Set(key, value) => match self.items.get(key) {
                Some(old) if old == value => return true,
                Some(old) => self.bytes - old.len() + value.len(),
                None => self.bytes + key.len() + value.len(),
            },
            StorageChange::Remove(key) => match self.items.get(key) {
                Some(old) => self.bytes - key.len() - old.len(),
                None => return true,
            },
            StorageChange::Clear if self.items.is_empty() => return true,
            StorageChange::Clear => 0,
        };
        if bytes > Self::LIMIT {
            return false;
        }
        change.apply(&mut self.items);
        self.bytes = bytes;
        if let Some(notify) = &self.notify {
            notify();
        }
        true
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
