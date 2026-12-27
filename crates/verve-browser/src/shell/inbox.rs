//! A per-data-directory, URL-only handoff for external application launches.
//! The main window holds the owner lock. Short inbox locks serialize concurrent
//! writers and the reader, without opening a port or enabling DevTools.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

use url::Url;

use crate::url_bar::START_URL;

const MAX_URL: usize = 16 * 1024;
const MAX_BYTES: u64 = 128 * 1024;
pub const MAX_LINKS: usize = 16;
const HEADER: &[u8] = b"Verve Little 1\n";
pub const POLL: Duration = Duration::from_millis(180);

/// Treat URLs sent by the OS as links, never as omnibox searches or switches.
pub fn external_url(raw: &str) -> Option<String> {
    if raw.len() > MAX_URL || raw.chars().any(char::is_control) {
        return None;
    }
    let (scheme, authority) = raw.split_once("://")?;
    if (!scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http"))
        || authority.starts_with(['/', '\\'])
    {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (url.has_host() && !url.authority().contains('@') && url.as_str().len() <= MAX_URL)
        .then(|| url.into())
}

fn request(raw: &str) -> Option<String> {
    if raw == START_URL {
        Some(START_URL.to_owned())
    } else {
        external_url(raw)
    }
}

fn private_file(path: &Path, create: bool) -> io::Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_file()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(file)
}

/// Forward only if a running main window owns this directory. Otherwise the
/// caller starts a normal standalone Little window, including on I/O failure.
pub fn forward(dir: &Path, raw: &str) -> bool {
    let Some(url) = request(raw) else {
        return false;
    };
    enqueue(dir, &url).unwrap_or(false)
}

fn enqueue(dir: &Path, url: &str) -> io::Result<bool> {
    let mut file = private_file(&dir.join("little.inbox"), false)?;
    let owner = private_file(&dir.join("little.owner"), false)?;
    for _ in 0..12 {
        match file.try_lock() {
            Ok(()) => {
                if !matches!(owner.try_lock(), Err(TryLockError::WouldBlock)) {
                    return Ok(false);
                }
                if file.metadata()?.len() + url.len() as u64 + 1 > MAX_BYTES {
                    return Ok(false);
                }
                let mut queued = Vec::new();
                (&mut file).take(MAX_BYTES).read_to_end(&mut queued)?;
                if !queued.starts_with(HEADER)
                    || !queued.ends_with(b"\n")
                    || queued.iter().filter(|&&b| b == b'\n').count() > MAX_LINKS
                {
                    return Ok(false);
                }
                writeln!(file, "{url}")?;
                return Ok(true);
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
    Ok(false)
}

/// 主窗口持有目录所有权，释放实例时自动释放文件锁。
pub struct Inbox {
    _owner: File,
    file: File,
}

impl Inbox {
    /// 接管当前数据目录，清理上一次运行留下的请求。
    pub fn open(dir: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fs::metadata(dir)?.mode() & 0o022 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let mut file = private_file(&dir.join("little.inbox"), true)?;
        // 先锁收件箱再接管，确保没有写入者能在清理旧进程的请求时插入新链接。
        file.try_lock()?;
        let owner = private_file(&dir.join("little.owner"), true)?;
        owner.try_lock()?;
        if file.metadata()?.len() == 0 {
            file.write_all(HEADER)?;
        } else {
            let mut header = [0; HEADER.len()];
            file.read_exact(&mut header)?;
            if header != HEADER {
                return Err(io::ErrorKind::InvalidData.into());
            }
            file.set_len(HEADER.len() as u64)?;
        }
        file.unlock()?;
        Ok(Self {
            _owner: owner,
            file,
        })
    }

    /// 读取本轮完整且通过校验的链接。写入方持锁时留到下轮处理。
    pub fn drain(&mut self) -> io::Result<Vec<String>> {
        let file = &mut self.file;
        if file.metadata()?.len() <= HEADER.len() as u64 {
            return Ok(Vec::new());
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Vec::new()),
            Err(TryLockError::Error(err)) => return Err(err),
        }
        let result = Self::read_locked(file);
        file.unlock()?;
        result
    }

    fn read_locked(file: &mut File) -> io::Result<Vec<String>> {
        file.rewind()?;
        let mut body = Vec::new();
        (&mut *file).take(MAX_BYTES + 1).read_to_end(&mut body)?;
        let Some(links) = body.strip_prefix(HEADER) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        file.set_len(HEADER.len() as u64)?;
        if body.len() as u64 > MAX_BYTES {
            return Ok(Vec::new());
        }
        // 写入方异常退出可能留下半行，不能连带丢弃已完整写入的前几条。
        let complete = links
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |end| end + 1);
        Ok(links[..complete]
            .split(|&b| b == b'\n')
            .take(MAX_LINKS)
            .filter_map(|line| request(std::str::from_utf8(line).ok()?))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_urls_require_a_web_scheme_and_no_user_information() {
        for bad in [
            "about:blank",
            START_URL,
            "--control",
            "data:text/plain,hi",
            "file:///local",
            "javascript:alert(0)",
            "https:///path",
            "https://",
            "https://example.org/\nhttps://example.net/",
            "https://user@example.org/",
            "https://example.org:bad/",
        ] {
            assert!(external_url(bad).is_none(), "{bad:?}");
        }
        assert!(external_url(&format!("https://example.org/{}", "a".repeat(MAX_URL))).is_none());
        assert_eq!(
            external_url("HTTPS://EXAMPLE.ORG/abc?x=1#part").as_deref(),
            Some("https://example.org/abc?x=1#part")
        );
        assert_eq!(
            external_url("http://[::1]:8080/a@b").as_deref(),
            Some("http://[::1]:8080/a@b")
        );
    }

    #[test]
    fn ownership_is_exclusive_and_pending_links_do_not_replay_after_restart() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        assert!(!forward(dir, START_URL));
        let mut inbox = Inbox::open(dir)?;
        assert!(Inbox::open(dir).is_err());
        assert!(!forward(dir, "file:///local"));
        assert!(forward(dir, "https://example.org/"));
        assert!(forward(dir, START_URL));
        assert_eq!(inbox.drain()?, ["https://example.org/", START_URL]);
        assert!(inbox.drain()?.is_empty());
        assert!(forward(dir, "https://example.org/stale"));
        drop(inbox);
        assert!(!forward(dir, START_URL));
        assert!(Inbox::open(dir)?.drain()?.is_empty());
        Ok(())
    }

    #[test]
    fn concurrent_handoffs_do_not_overwrite_each_other() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let mut inbox = Inbox::open(dir)?;
        let urls = (0..5)
            .map(|i| format!("https://example.org/{i}"))
            .collect::<Vec<_>>();
        std::thread::scope(|scope| {
            for url in &urls {
                scope.spawn(move || assert!(forward(dir, url)));
            }
        });
        let mut received = inbox.drain()?;
        received.sort();
        assert_eq!(received, urls);
        Ok(())
    }

    #[test]
    fn unrelated_inbox_file_is_preserved() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("little.inbox");
        fs::write(&file, b"unrelated data")?;
        assert!(Inbox::open(root.path()).is_err());
        assert_eq!(fs::read(file)?, b"unrelated data");
        Ok(())
    }

    #[test]
    fn inbox_is_bounded_and_validates_links_again_on_read() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let mut inbox = Inbox::open(dir)?;
        for _ in 0..MAX_LINKS {
            assert!(forward(dir, START_URL));
        }
        assert!(!forward(dir, START_URL));
        assert_eq!(inbox.drain()?.len(), MAX_LINKS);
        let mut file = OpenOptions::new()
            .append(true)
            .open(dir.join("little.inbox"))?;
        writeln!(file, "https://example.org/\nfile:///local\n--control")?;
        assert_eq!(inbox.drain()?, ["https://example.org/"]);
        file.write_all(b"https://example.org/full\nhttps://example.org/partial")?;
        assert_eq!(inbox.drain()?, ["https://example.org/full"]);
        Ok(())
    }
}
