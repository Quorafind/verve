//! 独立于标签前进、后退栈的本地访问记录。每个 Profile 单独保存追加式日志，
//! 不合并重复访问，也不因标签归档、关闭或浏览器重启而移除旧条目。
//!
//! 快照只在用户主动保存时写入。索引跟随快照目录，暂停或改址访问记录不影响回看。
//! 浏览器自身读取本地 PNG，网页无需获得文件权限。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

#[cfg(feature = "gpui")]
mod glyphs;
mod snapshot;
mod worker;

#[cfg(feature = "gpui")]
pub use glyphs::{SnapshotFonts, SystemGlyphs};
pub use snapshot::SnapshotFrame;
pub use worker::{TimelineEvent, TimelineWorker};

/// 日志逐块逆读。异常长的单行不会让读者把整个损坏文件载入内存。
const BLOCK: usize = 64 * 1024;
const MAX_RECORD: usize = 1024 * 1024;

/// 触发这一次访问的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisitKind {
    Open,
    Navigate,
    Back,
    Forward,
    Reload,
    Redirect,
    SameDocument,
    Restore,
    Snapshot,
}

/// 一次访问的时间和归属在事件产生时确定，后台写盘时不会读取当前工作区。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visit {
    pub unix_ms: u64,
    pub profile: u64,
    pub space: u64,
    pub tab: u64,
    pub kind: VisitKind,
    pub url: String,
    pub title: String,
    /// 只保存目录标识，绝不把网页标题或站点 URL 作为文件名。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

impl Visit {
    /// 地址中的用户名、口令与 data: 正文不属于历史记录。
    pub fn new(
        profile: u64,
        space: u64,
        tab: u64,
        kind: VisitKind,
        url: &str,
        title: &str,
    ) -> Self {
        // 时间取自窗口观察到事件的时刻，避免解析长 URL 或后台写入排队造成偏移。
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let url = url.trim();
        let address = history_url(url);
        let title = title.trim();
        // 回退标题可能保留重定向前的完整地址，或与已规范化的提交地址写法不同。
        let sanitized;
        let title = if title == url || title.is_empty() {
            match address.as_str() {
                "data:" => "Data page",
                _ => address.as_str(),
            }
        } else if address == "data:"
            && title
                .get(..5)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
            && title.contains(',')
        {
            "Data page"
        } else if title.contains('@')
            && !title.contains(char::is_whitespace)
            && let Ok(parsed) = Url::parse(title)
            && matches!(parsed.scheme(), "https" | "http")
            && (!parsed.username().is_empty() || parsed.password().is_some())
        {
            sanitized = history_url(title);
            &sanitized
        } else {
            title
        };
        Self {
            unix_ms,
            profile,
            space,
            tab,
            kind,
            title: title[..title.floor_char_boundary(4096)].to_owned(),
            url: address,
            snapshot: None,
        }
    }

    /// 内置页、空白页和内联文档不自动生成访问记录。显式保存的快照可离线打开。
    pub fn is_recordable(&self) -> bool {
        self.kind == VisitKind::Snapshot
            || self.url.starts_with("https://")
            || self.url.starts_with("http://")
    }

    fn valid_snapshot(&self) -> bool {
        match &self.snapshot {
            Some(id) => {
                self.kind == VisitKind::Snapshot
                    && id.len() == 32
                    && id.bytes().all(|b| b.is_ascii_hexdigit())
            }
            None => self.kind != VisitKind::Snapshot,
        }
    }
}

fn history_url(url: &str) -> String {
    if url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return "data:".to_owned();
    }
    let Ok(mut parsed) = Url::parse(url) else {
        return String::new();
    };
    match parsed.scheme() {
        "http" | "https" => {
            let _ = parsed.set_password(None);
            let _ = parsed.set_username("");
            parsed.into()
        }
        "data" => "data:".to_owned(),
        _ if url == crate::url_bar::START_URL || url == "about:blank" => url.to_owned(),
        _ => String::new(),
    }
}

/// `next` 是日志字节边界。查询后再追加一批访问，也不会让翻页重复或跳过旧记录。
#[derive(Clone, Debug, Default, Serialize)]
pub struct HistoryPage {
    pub entries: Vec<Visit>,
    pub next: Option<u64>,
    /// 本次扫描遇到的损坏记录数量。
    pub skipped: usize,
}

/// 同步存储接口。窗口通过 [`TimelineWorker`] 将其调度到后台。
#[derive(Clone, Debug)]
pub struct Timeline {
    history: PathBuf,
    snapshots: PathBuf,
    profiles: Arc<RwLock<HashMap<u64, String>>>,
}

impl Timeline {
    /// 仅保存目录位置。首次查询不会构建索引、创建文件或读取全表。
    pub fn new(root: PathBuf) -> Self {
        Self::with_dirs(root.join("history"), root.join("snapshots"))
    }

    /// 目录可以在不同卷，也可指向同一位置。更换任一目录不移动已有数据。
    pub fn with_dirs(history: PathBuf, snapshots: PathBuf) -> Self {
        Self {
            history,
            snapshots,
            profiles: Arc::default(),
        }
    }

    /// 数字编号只在一个工作区内唯一。共享外部目录时，用持久身份隔离不同工作区。
    /// 在该 Profile 第一次读写前调用，已有绑定不可被覆盖。
    pub fn bind_profile(&self, profile: u64, identity: [u8; 16]) -> io::Result<()> {
        let key = format!("{:032x}", u128::from_be_bytes(identity));
        let mut profiles = self
            .profiles
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if profiles.get(&profile) == Some(&key) {
            return Ok(());
        }
        if profiles.contains_key(&profile) || profiles.values().any(|entry| entry == &key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Conflicting history profile",
            ));
        }
        profiles.insert(profile, key);
        Ok(())
    }

    fn profile_dir(&self, profile: u64, snapshots_only: bool) -> io::Result<PathBuf> {
        let root = if snapshots_only {
            &self.snapshots
        } else {
            &self.history
        };
        let profiles = self.profiles.read().unwrap_or_else(PoisonError::into_inner);
        // 独立调用方可自行保证数字编号唯一。浏览器启用身份绑定后拒绝未知编号。
        if profiles.is_empty() {
            return Ok(root.join(profile.to_string()));
        }
        profiles
            .get(&profile)
            .map(|name| root.join(name))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Unbound history profile"))
    }

    fn journal(&self, profile: u64, snapshots_only: bool) -> io::Result<PathBuf> {
        let name = if snapshots_only {
            "snapshots.jsonl"
        } else {
            "visits.jsonl"
        };
        Ok(self.profile_dir(profile, snapshots_only)?.join(name))
    }

    /// 多个窗口或进程可同时写入。独占锁覆盖尾行检查和整条记录写入。
    pub fn append(&self, visit: &Visit) -> io::Result<()> {
        if !visit.is_recordable() {
            return Ok(());
        }
        if !visit.valid_snapshot() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid snapshot id",
            ));
        }
        let mut bytes = serde_json::to_vec(visit)?;
        if bytes.len() > MAX_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "History entry too large",
            ));
        }
        bytes.push(b'\n');
        let path = self.journal(visit.profile, visit.snapshot.is_some())?;
        create_private_dir(path.parent().expect("journal inside a profile directory"))?;
        // Windows 的只追加句柄不具备完整写权限。锁定后读尾字节，游标恰在写入位置。
        let mut file = private_file()
            .create(true)
            .read(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        // 意外退出可能留下半行。保留原始字节供诊断，换行隔开后续新记录。
        if file.seek(SeekFrom::End(0))? != 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(&bytes)?;
        file.sync_data()
    }

    /// 删除指定 Profile 的访问记录，保留手动快照。文件原地清空，不影响其他进程继续写入。
    pub fn clear(&self, profile: u64) -> io::Result<()> {
        let path = self.journal(profile, false)?;
        let file = match private_file().open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            file => file?,
        };
        file.lock()?;
        file.set_len(0)?;
        file.sync_data()
    }

    /// 按标题或 URL 查询指定 Profile，最近的记录排在最前。
    /// `snapshots_only` 选择手动快照索引，关闭时只检索自动访问历史。
    pub fn search(
        &self,
        profile: u64,
        query: &str,
        snapshots_only: bool,
        before: Option<u64>,
        limit: usize,
    ) -> io::Result<HistoryPage> {
        self.scan(profile, query, snapshots_only, before, limit, || false)
    }

    fn scan(
        &self,
        profile: u64,
        query: &str,
        snapshots_only: bool,
        before: Option<u64>,
        limit: usize,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<HistoryPage> {
        if !(1..=512).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "History page size must be 1..=512",
            ));
        }
        let path = self.journal(profile, snapshots_only)?;
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(HistoryPage::default());
            }
            Err(error) => return Err(error),
        };
        file.lock_shared()?;
        let end = file.metadata()?.len();
        file.unlock()?;
        let mut cursor = before.unwrap_or(end).min(end);
        let query = query.trim().to_lowercase();
        let mut page = HistoryPage::default();
        let mut row = Vec::new();
        let mut block = vec![0; BLOCK];
        let mut row_end = cursor;
        while cursor > 0 {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = cursor.min(BLOCK as u64) as usize;
            cursor -= count as u64;
            // Windows 的文件锁也阻止其他句柄读取。只锁本次读块，不跨 JSON 解析持有锁。
            file.lock_shared()?;
            // 另一个窗口可能刚清除了历史。
            if file.metadata()?.len() < end {
                file.unlock()?;
                return Ok(HistoryPage::default());
            }
            file.seek(SeekFrom::Start(cursor))?;
            file.read_exact(&mut block[..count])?;
            file.unlock()?;
            for (index, &byte) in block[..count].iter().enumerate().rev() {
                let pos = cursor + index as u64;
                if byte != b'\n' {
                    if row.len() <= MAX_RECORD {
                        row.push(byte);
                    }
                    if pos != 0 {
                        continue;
                    }
                }
                if !row.is_empty() {
                    row.reverse();
                    if let Some(visit) = page.parse_row(&row, profile, snapshots_only, &query) {
                        // 多看一条命中的记录，避免显示实际为空的下一页。
                        if page.entries.len() == limit {
                            page.next = Some(row_end);
                            return Ok(page);
                        }
                        page.entries.push(visit);
                    }
                    row.clear();
                }
                row_end = pos;
            }
        }
        Ok(page)
    }
}

impl HistoryPage {
    fn parse_row(
        &mut self,
        row: &[u8],
        profile: u64,
        snapshots_only: bool,
        query: &str,
    ) -> Option<Visit> {
        let entry = (row.len() <= MAX_RECORD)
            .then(|| serde_json::from_slice::<Visit>(row).ok())
            .flatten()
            .filter(|v| {
                v.profile == profile
                    && v.is_recordable()
                    && v.valid_snapshot()
                    && v.snapshot.is_some() == snapshots_only
            });
        let Some(visit) = entry else {
            self.skipped += 1;
            return None;
        };
        (query.is_empty()
            || visit.title.to_lowercase().contains(query)
            || visit.url.to_lowercase().contains(query))
        .then_some(visit)
    }
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.recursive(true).create(path)
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

#[cfg(test)]
mod tests;
