//! Profile 的可选站点存储。平台没有可用的用户密钥保护时，拒绝写明文。

use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use verve_dom::{StorageChange, StorageOperation};

use super::BrowserCookies;

#[cfg(windows)]
#[path = "persistence/dpapi.rs"]
mod vault;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "persistence/keychain.rs"]
mod vault;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
#[path = "persistence/unsupported.rs"]
mod vault;

mod store;
#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
mod tests;
mod writer;

pub(super) use writer::Saver;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BrowserCookies {
    /// 此平台能否加密保存站点数据（Windows DPAPI / macOS Keychain / Linux Secret Service & KWallet）。
    pub const CAN_PERSIST: bool = cfg!(any(windows, target_os = "macos", target_os = "linux"));

    #[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
    pub(crate) const SAVED_FILE: &str = vault::FILE_NAME;

    /// 显式打开用户选择的 Profile 目录。identity 是工作区保存的随机身份，和展示名无关。
    pub fn open_persistent(directory: &Path, identity: &[u8; 16]) -> io::Result<Self> {
        let cookies = Self::new();
        cookies.start_saving(directory, identity)?;
        Ok(cookies)
    }

    fn start_saving(&self, directory: &Path, identity: &[u8; 16]) -> io::Result<()> {
        if !Self::CAN_PERSIST {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Protected profile storage is not available on this system",
            ));
        }
        self.saver
            .start(directory, identity, &self.entries, &self.local, &self.idb)
    }

    /// 在使用中开始保存，当前的登录状态随即写入。
    pub fn keep_saved(&self, directory: &Path, identity: &[u8; 16]) -> io::Result<()> {
        self.start_saving(directory, identity)?;
        self.saver.changed();
        self.flush()
    }

    /// 停止保存并删除已有的文件，内存中的状态留到退出。
    pub fn forget_saved(&self, directory: &Path) -> io::Result<()> {
        self.saver
            .discard()
            .unwrap_or_else(|| store::Store::remove(directory))
    }

    pub fn is_saved(&self) -> bool {
        self.saver.is_running()
    }

    /// 删除所有 Cookie、localStorage 和 IndexedDB。打开的页面随即读到空的存储。
    pub fn clear_site_data(&self) -> io::Result<()> {
        lock(&self.entries).cookies.clear();
        let areas: Vec<_> = lock(&self.local).values().cloned().collect();
        for area in areas {
            lock(&area).access(StorageOperation::Change(StorageChange::Clear));
        }
        self.idb.clear();
        self.saver.changed();
        self.flush()
    }

    /// 等待此前已提交的站点数据写盘。普通网页操作只向后台发送变更通知。
    pub fn flush(&self) -> io::Result<()> {
        self.saver.flush()
    }

    /// 绑定接收后台错误的窗口，可在共享 Profile 从 Little 转入主窗口时重新绑定。
    pub fn set_persistence_wake(&self, wake: async_channel::Sender<()>) {
        self.saver.set_wake(wake);
    }

    /// 消费最近一次后台错误，错误消息不带站点或 Cookie 的具体内容。
    pub fn persistence_error(&self) -> Option<String> {
        self.saver.error()
    }
}

#[cfg(all(test, not(any(windows, target_os = "macos", target_os = "linux"))))]
#[test]
fn unsupported_platform_never_creates_plaintext_profiles() {
    let dir = tempfile::tempdir().expect("test directory");
    let root = dir.path().join("unsupported");
    assert!(matches!(
        BrowserCookies::open_persistent(&root, &[1; 16]),
        Err(e) if e.kind() == io::ErrorKind::Unsupported
    ));
    assert!(!root.exists());
}
