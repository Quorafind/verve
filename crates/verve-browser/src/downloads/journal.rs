//! 跨会话的下载记录。每个 Profile 在自己的目录里保存一份，与历史记录的归属一致。
//! 未完成的文件只在能够安全续传时保留，其余情况退出时删除。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use verve::browser_net::PageReferrer;

use super::{Entry, Item, Preferences, Source, State, disk};
use crate::cookies::{BrowserCookies, ProfileKey};

const FILE: &str = "downloads.json";
const MAX_STORED: u64 = 16 * 1024 * 1024;
/// 更长的地址多半内嵌了数据，不值得为它反复重写整份记录。
const MAX_URL: usize = 64 * 1024;
const CLOSED: &str = "Verve closed before this download finished";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    /// 创建时间，也用来区分多个进程各自的记录。
    key: u64,
    name: String,
    url: String,
    page: String,
    referrer: Option<PageReferrer>,
    filename: Option<String>,
    path: Option<String>,
    size: Option<u64>,
    state: Kept,
    part: Option<Part>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Kept {
    Done,
    /// 退出时仍在传输、等待或暂停。
    Open,
    Cancelled,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Part {
    path: String,
    /// 没有强校验值的部分不能续传，下次启动时删除。
    validator: Option<String>,
    /// 已确认落盘的长度。断电后文件可能更长，但超出的内容不可信。
    synced: u64,
    /// 位置由用户在对话框里选定，完成时可以替换同名文件。
    chosen: bool,
}

impl Entry {
    /// 重启后仍可从中断处继续。没有强校验值时，续传可能拼出两个版本的内容。
    pub(super) fn is_resumable(&self) -> bool {
        self.part.is_some()
            && self.validator.is_some()
            && self.item.path.is_some()
            && matches!(self.source, Source::Web(_))
    }

    fn record(&self) -> Option<Record> {
        let item = &self.item;
        let state = match &item.state {
            State::Done => Kept::Done,
            // 网页交出的内容只在内存里，下次启动已无法重试。
            _ if !matches!(self.source, Source::Web(_)) => return None,
            // 没有得到允许的请求不留到下次。
            State::Held(_) if self.part.is_none() => return None,
            State::Cancelled => Kept::Cancelled,
            State::Failed(reason) => Kept::Failed(reason.clone()),
            _ => Kept::Open,
        };
        let text = |path: &PathBuf| path.to_str().map(str::to_owned);
        let part = (self.part.as_ref())
            .filter(|_| state != Kept::Done)
            .and_then(|part| {
                Some(Part {
                    path: text(part)?,
                    validator: self.validator.clone(),
                    synced: self.synced,
                    chosen: self.target.is_some(),
                })
            });
        (item.url.len() <= MAX_URL).then(|| Record {
            key: self.key,
            name: item.name.clone(),
            url: item.url.clone(),
            page: self.page.clone(),
            referrer: self.referrer.clone(),
            filename: self.filename.clone(),
            path: item.path.as_ref().and_then(text),
            size: item.total,
            state,
            part,
        })
    }
}

impl Record {
    /// 还原为列表里的条目。未完成文件正被另一个进程使用时返回 `WouldBlock`，由对方继续管理。
    fn restore(self, id: u64, home: &Path, from: &Profile<'_>) -> io::Result<Entry> {
        let web = self.url.starts_with("http://") || self.url.starts_with("https://");
        let mut path = self.path.map(PathBuf::from).filter(|p| p.is_absolute());
        let mut received = 0;
        let mut part = None;
        let mut renamed = false;
        if let Some(kept) = self.part {
            let resumable = web && path.is_some() && kept.validator.is_some();
            let trusted = if resumable { kept.synced } else { 0 };
            match disk::reclaim(Path::new(&kept.path), trusted) {
                Ok(length) if length > 0 => {
                    received = length;
                    part = Some(kept);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(error),
                // 改名之后、写入记录之前中断。名称是下载时新占的，长度也一致，可以认定已经收齐。
                // 用户自选的位置可能本来就有文件，不作推断。
                Err(error) if error.kind() == io::ErrorKind::NotFound && !kept.chosen => {
                    let whole = |path: &PathBuf| {
                        (path.symlink_metadata())
                            .is_ok_and(|file| file.is_file() && Some(file.len()) == self.size)
                    };
                    renamed = path.as_ref().is_some_and(whole);
                }
                _ => {}
            }
        }
        let state = match self.state {
            Kept::Done => {
                path.as_ref().ok_or(io::ErrorKind::InvalidData)?;
                received = self.size.unwrap_or(0);
                State::Done
            }
            Kept::Cancelled => State::Cancelled,
            Kept::Failed(reason) => State::Failed(reason),
            Kept::Open if part.is_some() => State::Paused,
            Kept::Open if renamed => {
                received = self.size.unwrap_or(0);
                State::Done
            }
            Kept::Open => State::Failed(CLOSED.to_owned()),
        };
        if state != State::Done && part.is_none() {
            path = None;
        }
        Ok(Entry {
            item: Item {
                id,
                name: self.name,
                url: self.url,
                path: path.clone(),
                received,
                total: self.size,
                speed: 0,
                state,
                restored: true,
            },
            source: if web {
                Source::Web(from.cookies.clone())
            } else {
                Source::Spent
            },
            page: self.page,
            referrer: self.referrer,
            filename: self.filename,
            prefs: from.prefs.clone(),
            target: path.filter(|_| part.as_ref().is_some_and(|part| part.chosen)),
            validator: part.as_ref().and_then(|part| part.validator.clone()),
            part: part.map(|part| part.path.into()),
            synced: received,
            insecure_allowed: false,
            asked: false,
            run: 0,
            signal: None,
            worker: None,
            key: self.key,
            home: Some(home.to_owned()),
        })
    }
}

/// 恢复条目时需要的账号状态。重试使用当前的下载设置。
pub(super) struct Profile<'a> {
    pub cookies: &'a BrowserCookies,
    pub prefs: &'a Preferences,
}

/// 某一刻需要保存的内容。先在列表锁内取出，写磁盘时窗口仍可读取列表。
pub(super) struct Snapshot(Vec<(PathBuf, Record)>);

impl Snapshot {
    pub fn of(entries: &[Entry]) -> Self {
        let record = |entry: &Entry| Some((entry.home.clone()?, entry.record()?));
        Self(entries.iter().filter_map(record).collect())
    }
}

struct Home {
    dir: PathBuf,
    profiles: Vec<ProfileKey>,
    /// 本进程读到过或写入过的记录。文件里的其他记录属于别的进程，写回时原样保留。
    known: HashSet<u64>,
    saved: Vec<Record>,
}

#[derive(Default)]
pub(super) struct Journal {
    homes: Vec<Home>,
    closed: bool,
    trouble: Option<String>,
}

impl Journal {
    /// 使用 `cookies` 的下载应记到哪个目录。内存模式没有目录。
    pub fn home(&self, cookies: &BrowserCookies) -> Option<PathBuf> {
        (self.homes.iter())
            .find(|home| home.profiles.iter().any(|key| key.matches(cookies)))
            .map(|home| home.dir.clone())
    }

    /// 载入 `dir` 的记录。同一目录只载入一次，之后的调用只登记账号。
    pub fn open(
        &mut self,
        dir: &Path,
        from: &Profile<'_>,
        mut id: impl FnMut() -> u64,
    ) -> io::Result<Vec<Entry>> {
        let key = from.cookies.key();
        if let Some(home) = self.homes.iter_mut().find(|home| home.dir == dir) {
            if !home.profiles.iter().any(|key| key.matches(from.cookies)) {
                home.profiles.push(key);
            }
            return Ok(Vec::new());
        }
        let read = read(dir);
        let mut home = Home {
            dir: dir.to_owned(),
            profiles: vec![key],
            known: HashSet::new(),
            saved: Vec::new(),
        };
        let mut entries = Vec::new();
        let result = read.map(|records| {
            for record in records {
                let key = record.key;
                match record.restore(id(), dir, from) {
                    Ok(entry) => entries.push(entry),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(_) => {}
                }
                home.known.insert(key);
            }
        });
        self.homes.push(home);
        result.map(|()| entries)
    }

    /// 把有变化的记录写回磁盘。同样的内容不会重复写入。
    pub fn save(&mut self, snapshot: impl FnOnce() -> Snapshot) {
        if !self.closed && !self.homes.is_empty() {
            self.write(snapshot());
        }
    }

    /// 之后的变化不再写入，由 [`Self::finish`] 写最后一次。
    pub fn close(&mut self) {
        self.closed = true;
    }

    pub fn finish(&mut self, snapshot: Snapshot) {
        self.write(snapshot);
    }

    fn write(&mut self, Snapshot(entries): Snapshot) {
        for home in &mut self.homes {
            let records: Vec<Record> = (entries.iter())
                .filter(|(dir, _)| *dir == home.dir)
                .map(|(_, record)| record.clone())
                .collect();
            if records == home.saved {
                continue;
            }
            home.known.extend(records.iter().map(|record| record.key));
            if let Err(error) = write(&home.dir, &home.known, &records) {
                self.trouble = Some(format!("Couldn't save the download list · {error}"));
            }
            // 写入失败时等下一次变化再试，不在每次进度更新时重复报错。
            home.saved = records;
        }
    }

    pub fn take_trouble(&mut self) -> Option<String> {
        self.trouble.take()
    }
}

fn read(dir: &Path) -> io::Result<Vec<Record>> {
    let path = dir.join(FILE);
    let size = match fs::metadata(&path) {
        Ok(info) => info.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if size > MAX_STORED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The download list exceeds 16 MiB.",
        ));
    }
    let values: Vec<serde_json::Value> = serde_json::from_slice(&fs::read(path)?)?;
    // 单条记录损坏或来自更新的版本时，其余记录照常使用。
    Ok((values.into_iter())
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

fn write(dir: &Path, known: &HashSet<u64>, ours: &[Record]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut records = match read(dir) {
        Err(error) if error.kind() != io::ErrorKind::InvalidData => return Err(error),
        other => other.unwrap_or_default(),
    };
    records.retain(|record| !known.contains(&record.key));
    records.extend_from_slice(ours);
    records.sort_by_key(|record| record.key);
    let temp = dir.join(format!("downloads-{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // 地址里可能带有登录凭据，只允许当前用户读取。
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&serde_json::to_vec(&records)?)?;
    drop(file);
    fs::rename(temp, dir.join(FILE))
}
