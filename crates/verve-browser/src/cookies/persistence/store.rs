use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use verve::origin::OriginValue;

use super::vault::{FILE_NAME, Vault};
use crate::cookies::brokers::{
    IdbEntry, IdbStore, MAX_IDB_DATABASES_PER_ORIGIN, MAX_IDB_NAME_BYTES,
};
use crate::cookies::{Areas, Entries, MAX_PAIR, StoredCookie, WebStorageArea, persistable_origin};

const VERSION: u8 = 1;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILE: usize = MAX_BYTES + 64 * 1024;
const MAX_ORIGINS: usize = 4096;
const MAX_COOKIES: usize = 8192;
const MAX_ITEMS: usize = 131_072;

type Restored = HashMap<OriginValue, WebStorageArea>;
type RestoredIdb = HashMap<OriginValue, HashMap<String, IdbEntry>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    identity: [u8; 16],
    cookies: Vec<StoredCookie>,
    local: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    idb: BTreeMap<String, BTreeMap<String, String>>,
}

pub(super) struct Store {
    vault: Vault,
    _lock: File,
    path: PathBuf,
    identity: [u8; 16],
    revision: Option<(u64, SystemTime)>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid or mismatched profile data",
    )
}

fn full() -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, "Profile storage limit reached")
}

fn revision(path: &Path) -> io::Result<Option<(u64, SystemTime)>> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() && info.len() <= MAX_FILE as u64 => {
            Ok(Some((info.len(), info.modified()?)))
        }
        Ok(_) => Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 只供当前用户读写的文件。
fn private_file(lock: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(windows)]
    if lock {
        use std::os::windows::fs::OpenOptionsExt;
        // 另一个进程仍可打开锁文件并尝试加锁，但持有锁期间禁止将它改名后另建同名锁。
        const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        options.share_mode(FILE_SHARE_READ_WRITE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = lock;
        options.mode(0o600);
    }
    options
}

fn acquire(root: &Path) -> io::Result<File> {
    let lock = private_file(true)
        .read(true)
        .create(true)
        .truncate(false)
        .open(root.join("site-data.lock"))?;
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "Profile data is already open in another window or process",
        ),
        fs::TryLockError::Error(error) => error,
    })?;
    Ok(lock)
}

fn delete(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Store {
    /// 删除没有打开的 Profile 数据，例如密钥已丢失而无法读取的文件。
    pub(super) fn remove(root: &Path) -> io::Result<()> {
        let path = root.join(FILE_NAME);
        if !path.exists() {
            return Ok(());
        }
        let _lock = acquire(root)?;
        delete(&path)
    }

    /// 删除自己写入的文件，之后不再保存。
    pub(super) fn discard(&self) -> io::Result<()> {
        delete(&self.path)
    }

    pub(super) fn open(
        root: &Path,
        identity: &[u8; 16],
    ) -> io::Result<(Self, Entries, Restored, RestoredIdb)> {
        if !root.is_absolute() || *identity == [0; 16] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid profile location or ID",
            ));
        }
        let path = root.join(FILE_NAME);
        let revision = revision(&path)?;
        // 先校验系统密钥库可用，无密钥服务时不创建目录或锁文件，拒绝任何未受保护落盘。
        let vault = Vault::open(revision.is_some())?;
        fs::create_dir_all(root)?;
        let lock = acquire(root)?;
        let (entries, areas, idb) = if let Some((size, _)) = revision {
            let mut encrypted = Vec::with_capacity(size as usize);
            File::open(&path)?
                .take(MAX_FILE as u64 + 1)
                .read_to_end(&mut encrypted)?;
            if encrypted.len() as u64 != size || encrypted.is_empty() {
                return Err(invalid());
            }
            vault.read(&encrypted, identity, |bytes| {
                Snapshot::decode(bytes, identity)
            })?
        } else {
            (
                Entries::default(),
                Restored::default(),
                RestoredIdb::default(),
            )
        };
        Ok((
            Self {
                vault,
                _lock: lock,
                path,
                identity: *identity,
                revision,
            },
            entries,
            areas,
            idb,
        ))
    }

    pub(super) fn save(
        &mut self,
        entries: &Mutex<Entries>,
        areas: &Areas,
        idb: &IdbStore,
    ) -> io::Result<()> {
        let snapshot = Snapshot::capture(self.identity, entries, areas, idb)?;
        let mut buffer = BoundedBuffer::default();
        serde_json::to_writer(&mut buffer, &snapshot).map_err(|_| full())?;
        let encrypted = self.vault.protect(&buffer.0, &self.identity)?;
        drop(buffer);
        if encrypted.len() > MAX_FILE {
            return Err(full());
        }
        // 进程间写锁阻止其它 Verve 写入，另检查外部替换、截断、删除，避免静默覆盖。
        if revision(&self.path)? != self.revision {
            return Err(io::Error::other("Profile file changed outside Verve"));
        }
        let mut suffix = [0; 8];
        getrandom::fill(&mut suffix)
            .map_err(|_| io::Error::other("Profile temporary name unavailable"))?;
        let temp = self
            .path
            .with_file_name(format!("site-data-{:016x}.tmp", u64::from_le_bytes(suffix)));
        // 只有密文接触文件系统。即使中途写入失败，上一份完整数据仍在原位。
        let mut file = private_file(false).create_new(true).open(&temp)?;
        file.write_all(&encrypted)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &self.path)?;
        self.revision = revision(&self.path)?;
        Ok(())
    }
}

#[derive(Default)]
struct BoundedBuffer(Vec<u8>);

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(full());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for BoundedBuffer {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl Snapshot {
    fn capture(
        identity: [u8; 16],
        entries: &Mutex<Entries>,
        areas: &Areas,
        idb_store: &IdbStore,
    ) -> io::Result<Self> {
        let now = SystemTime::now();
        let mut bytes = 0;
        let mut cookies = Vec::new();
        {
            let entries = entries.lock().map_err(|_| invalid())?;
            for cookie in &entries.cookies {
                if cookie.expires.is_none_or(|t| t <= now) {
                    continue;
                }
                bytes += cookie.name.len()
                    + cookie.value.len()
                    + cookie.domain.len()
                    + cookie.path.len();
                if bytes > MAX_BYTES || cookies.len() >= MAX_COOKIES {
                    return Err(full());
                }
                cookies.push(cookie.clone());
            }
        }
        // 覆写 Cookie 时会重新追加到 Vec，但发送顺序沿用首次创建的顺序。
        cookies.sort_unstable_by_key(|cookie| cookie.created);
        // 按源分别短暂锁定。序列化、加密和文件 I/O 期间页面可继续读写。
        let areas = areas.lock().map_err(|_| invalid())?.clone();
        let mut local = BTreeMap::new();
        let mut count = 0;
        for (origin, area) in areas {
            if !persistable_origin(&origin) {
                continue;
            }
            let area = area.lock().map_err(|_| invalid())?;
            if area.items().is_empty() {
                continue;
            }
            count += area.items().len();
            bytes += area
                .items()
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>();
            if bytes > MAX_BYTES || local.len() >= MAX_ORIGINS || count > MAX_ITEMS {
                return Err(full());
            }
            local.insert(origin.serialize(), area.items().clone());
        }
        let idb = idb_store.snapshot_persistable();
        if idb.len() > MAX_ORIGINS {
            return Err(full());
        }
        for dbs in idb.values() {
            for (name, json) in dbs {
                bytes += name.len() + json.len();
                if bytes > MAX_BYTES {
                    return Err(full());
                }
            }
        }
        Ok(Self {
            version: VERSION,
            identity,
            cookies,
            local,
            idb,
        })
    }

    fn decode(bytes: &[u8], identity: &[u8; 16]) -> io::Result<(Entries, Restored, RestoredIdb)> {
        if bytes.len() > MAX_BYTES {
            return Err(full());
        }
        let snapshot: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if snapshot.version != VERSION
            || snapshot.identity != *identity
            || snapshot.cookies.len() > MAX_COOKIES
            || snapshot.local.len() > MAX_ORIGINS
            || snapshot.idb.len() > MAX_ORIGINS
        {
            return Err(invalid());
        }
        let mut entries = Entries::default();
        let now = SystemTime::now();
        for mut cookie in snapshot.cookies {
            if cookie.expires.is_none_or(|t| t <= now) {
                continue;
            }
            if cookie.domain.is_empty()
                || !cookie.path.starts_with('/')
                || cookie.name.len() + cookie.value.len() > MAX_PAIR
            {
                return Err(invalid());
            }
            entries.next += 1;
            cookie.created = entries.next;
            entries.cookies.push(cookie);
        }
        let mut areas = Restored::default();
        let mut count = 0;
        for (name, items) in snapshot.local {
            let origin = OriginValue::parse(&name).ok_or_else(invalid)?;
            count += items.len();
            if count > MAX_ITEMS || origin.serialize() != name || !persistable_origin(&origin) {
                return Err(invalid());
            }
            areas.insert(origin, WebStorageArea::restore(items).ok_or_else(invalid)?);
        }
        let mut idb = RestoredIdb::default();
        for (origin_raw, dbs) in snapshot.idb {
            let origin = OriginValue::parse(&origin_raw).ok_or_else(invalid)?;
            if origin.serialize() != origin_raw
                || !persistable_origin(&origin)
                || dbs.len() > MAX_IDB_DATABASES_PER_ORIGIN
            {
                return Err(invalid());
            }
            let mut restored_dbs = HashMap::with_capacity(dbs.len());
            for (name, json) in dbs {
                if name.len() > MAX_IDB_NAME_BYTES {
                    return Err(invalid());
                }
                let entry = IdbEntry::parse(json.into_bytes()).ok_or_else(invalid)?;
                restored_dbs.insert(name, entry);
            }
            if !restored_dbs.is_empty() {
                idb.insert(origin, restored_dbs);
            }
        }
        Ok((entries, areas, idb))
    }
}
