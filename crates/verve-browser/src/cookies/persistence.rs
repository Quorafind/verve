//! Profile 的可选站点存储。平台没有可用的用户密钥保护时，拒绝写明文。

use std::io;
use std::path::Path;

use super::BrowserCookies;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::Writer;

impl BrowserCookies {
    /// 显式打开用户选择的 Profile 目录。identity 是工作区保存的随机身份，和展示名无关。
    pub fn open_persistent(directory: &Path, identity: &[u8; 16]) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Writer::open(directory, identity)
        }
        #[cfg(not(windows))]
        {
            let _ = (directory, identity);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Protected profile storage is only available on Windows",
            ))
        }
    }

    /// 等待此前已提交的站点数据写盘。普通网页操作只向后台发送变更通知。
    pub fn flush(&self) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(writer) = &self.persistence {
            return writer.flush();
        }
        Ok(())
    }

    /// 绑定接收后台错误的窗口，可在共享 Profile 从 Little 转入主窗口时重新绑定。
    pub fn set_persistence_wake(&self, wake: async_channel::Sender<()>) {
        #[cfg(windows)]
        if let Some(writer) = &self.persistence {
            writer.set_wake(wake);
        }
        #[cfg(not(windows))]
        let _ = wake;
    }

    /// 消费最近一次后台错误，错误消息不带站点或 Cookie 的具体内容。
    pub fn persistence_error(&self) -> Option<String> {
        #[cfg(windows)]
        if let Some(writer) = &self.persistence {
            return writer.error();
        }
        None
    }
}

#[cfg(all(test, not(windows)))]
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
