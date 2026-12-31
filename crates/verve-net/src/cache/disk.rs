//! The disk cache: a file for each entry in the embedder's folder, named by a hash of its key.
//!
//! A file is written whole under a temporary name and renamed, so a reader never meets half of
//! one; it holds its key, which a read checks. The files are read and written on blocking threads.
//! An index of their sizes and last uses is built from the folder on first use, in the order of
//! the files' modification times, which a read moves on; the least recently used files go when the
//! folder passes its limit.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;

use super::rules::Times;
use super::{Entry, Key};

/// What every file starts with: the format, so that another one is not misread.
const MAGIC: &[u8; 8] = b"VRVCACH1";

/// The ending of a file being written.
const PARTIAL: &str = ".partial";

/// Hard per-entry cap for on-disk HTTP cache files (2 MiB) so large media segments or binary
/// downloads are never buffered whole in RAM for disk serialization.
const MAX_DISK_ENTRY_BYTES: usize = 2 * 1024 * 1024;

pub(crate) struct Disk {
    folder: PathBuf,
    limit: u64,
    /// `None` until the folder has been read.
    index: Mutex<Option<Index>>,
    /// Names the files being written, so that two writes of one key do not share one.
    writes: AtomicU64,
    /// Optional per-thread allocator purge hook invoked after large disk I/O buffers drop.
    purge: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct Index {
    files: HashMap<String, File>,
    size: u64,
    /// Counts uses, to tell the least recently used.
    clock: u64,
}

#[derive(Clone, Copy)]
struct File {
    size: u64,
    used: u64,
}

impl Index {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

impl Disk {
    pub(crate) fn new(
        folder: PathBuf,
        limit: u64,
        purge: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            folder,
            limit,
            index: Mutex::new(None),
            writes: AtomicU64::new(0),
            purge,
        }
    }

    fn purge_if_large(&self, bytes: usize) {
        if bytes >= 16 * 1024
            && let Some(purge) = &self.purge
        {
            purge();
        }
    }

    /// The most one entry may take: an eighth of the folder, capped at [`MAX_DISK_ENTRY_BYTES`].
    pub(crate) fn entry_limit(&self) -> usize {
        usize::try_from(self.limit / 8)
            .unwrap_or(usize::MAX)
            .min(MAX_DISK_ENTRY_BYTES)
    }

    /// The entry stored for `key`, if there is one and it reads whole.
    pub(crate) async fn read(self: &Arc<Self>, key: Key) -> Option<Entry> {
        // Fast path once the directory index is loaded: skip `spawn_blocking` and filesystem I/O
        // completely on cache misses.
        let name = name_of(&key);
        if let Some(index) = self.index().as_ref()
            && !index.files.contains_key(&name)
        {
            return None;
        }
        let disk = Arc::clone(self);
        spawn_blocking(move || disk.read_now(&key))
            .await
            .ok()
            .flatten()
    }

    /// Stores `entry` for `key`, in the background.
    pub(crate) fn write(self: &Arc<Self>, key: Key, entry: Arc<Entry>) {
        let disk = Arc::clone(self);
        // A cache that cannot write keeps what it has in memory.
        drop(spawn_blocking(move || disk.write_now(&key, &entry)));
    }

    /// Drops what is stored for `key`, in the background.
    pub(crate) fn remove(self: &Arc<Self>, key: Key) {
        let disk = Arc::clone(self);
        drop(spawn_blocking(move || disk.remove_now(&key)));
    }

    fn index(&self) -> MutexGuard<'_, Option<Index>> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `change` on the index, read from the folder first if it has not been.
    fn with_index<T>(&self, change: impl FnOnce(&mut Index) -> T) -> T {
        let mut index = self.index();
        let index = index.get_or_insert_with(|| self.scan());
        change(index)
    }

    /// The index of the files in the folder; files left half-written by a run that stopped are
    /// deleted.
    fn scan(&self) -> Index {
        let mut index = Index::default();
        let Ok(listing) = fs::read_dir(&self.folder) else {
            return index;
        };
        let mut found = Vec::new();
        for item in listing.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if name.ends_with(PARTIAL) {
                let _ = fs::remove_file(item.path());
                continue;
            }
            let Ok(metadata) = item.metadata() else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
            found.push((modified, name, metadata.len()));
        }
        found.sort();
        for (_, name, size) in found {
            let used = index.tick();
            index.size += size;
            index.files.insert(name, File { size, used });
        }
        index
    }

    fn read_now(&self, key: &Key) -> Option<Entry> {
        let name = name_of(key);
        if !self.with_index(|index| index.files.contains_key(&name)) {
            return None;
        }
        let path = self.folder.join(&name);
        let bytes = fs::read(&path).ok()?;
        let raw_len = bytes.len();
        let (stored, entry) = decode(bytes)?;
        if stored != *key {
            self.purge_if_large(raw_len);
            return None;
        }
        self.with_index(|index| {
            let used = index.tick();
            if let Some(file) = index.files.get_mut(&name) {
                file.used = used;
            }
        });
        // The time of last use outlives the run: the next one's index starts from it.
        if let Ok(file) = fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        self.purge_if_large(raw_len);
        Some(entry)
    }

    fn write_now(&self, key: &Key, entry: &Entry) {
        let limit = self.entry_limit();
        if entry.size() > limit {
            return;
        }
        let bytes = encode(key, entry);
        let written_len = bytes.len();
        if written_len > limit || fs::create_dir_all(&self.folder).is_err() {
            drop(bytes);
            self.purge_if_large(written_len);
            return;
        }
        // Finish the startup scan before creating any new `.partial` file so a concurrent writer
        // cannot trigger `scan()` and delete this in-flight `.partial` file before rename.
        self.with_index(|_| {});
        let name = name_of(key);
        let write = self.writes.fetch_add(1, Ordering::Relaxed);
        let partial = self.folder.join(format!("{name}.{write}{PARTIAL}"));
        if fs::write(&partial, &bytes).is_err() {
            let _ = fs::remove_file(&partial);
            drop(bytes);
            self.purge_if_large(written_len);
            return;
        }
        drop(bytes);
        if fs::rename(&partial, self.folder.join(&name)).is_err() {
            let _ = fs::remove_file(&partial);
            self.purge_if_large(written_len);
            return;
        }
        let size = written_len as u64;
        let gone = self.with_index(|index| {
            let file = File {
                size,
                used: index.tick(),
            };
            if let Some(old) = index.files.insert(name, file) {
                index.size -= old.size;
            }
            index.size += size;
            let mut gone = Vec::new();
            while index.size > self.limit {
                let oldest = index
                    .files
                    .iter()
                    .min_by_key(|(_, file)| file.used)
                    .map(|(name, _)| name.clone());
                let Some(oldest) = oldest else { break };
                if let Some(file) = index.files.remove(&oldest) {
                    index.size -= file.size;
                }
                gone.push(oldest);
            }
            gone
        });
        for name in gone {
            let _ = fs::remove_file(self.folder.join(name));
        }
        self.purge_if_large(written_len);
    }

    /// Deletes every entry, those other processes stored in the folder too, before it returns.
    /// Other files in the folder stay. The first failure is reported after the rest are deleted.
    pub(crate) fn clear(&self) -> io::Result<()> {
        let mut index = self.index();
        let listing = match fs::read_dir(&self.folder) {
            Ok(listing) => listing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                *index = Some(Index::default());
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let mut result = Ok(());
        for item in listing.flatten() {
            if !is_name(&item.file_name().to_string_lossy()) {
                continue;
            }
            match fs::remove_file(item.path()) {
                Err(error) if error.kind() != io::ErrorKind::NotFound && result.is_ok() => {
                    result = Err(error);
                }
                _ => {}
            }
        }
        // Read again on next use: what could not be deleted still counts.
        *index = None;
        result
    }

    fn remove_now(&self, key: &Key) {
        let name = name_of(key);
        let _ = fs::remove_file(self.folder.join(&name));
        self.with_index(|index| {
            if let Some(file) = index.files.remove(&name) {
                index.size -= file.size;
            }
        });
    }
}

/// A key's file name: the hex of a SHA-256 of the key.
fn name_of(key: &Key) -> String {
    let mut hash = Sha256::new();
    hash.update(key.partition.as_bytes());
    hash.update([0, u8::from(key.credentials), 0]);
    hash.update(key.url.as_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether [`name_of`] could have made `name`.
fn is_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

fn time(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

/// A file's bytes: the magic, the key, the response, the body last.
fn encode(key: &Key, entry: &Entry) -> Vec<u8> {
    let mut out = Writer(Vec::with_capacity(entry.body.len() + 1024));
    out.0.extend_from_slice(MAGIC);
    out.text(&key.partition);
    out.0.push(u8::from(key.credentials));
    out.text(&key.url);
    out.0.extend_from_slice(&entry.status.to_le_bytes());
    out.text(&entry.reason);
    out.number(millis(entry.times.requested));
    out.number(millis(entry.times.received));
    out.number(entry.headers.len() as u64);
    for (name, value) in &entry.headers {
        out.text(name);
        out.text(value);
    }
    out.number(entry.vary.len() as u64);
    for (name, value) in &entry.vary {
        out.text(name);
        match value {
            Some(value) => {
                out.0.push(1);
                out.text(value);
            }
            None => out.0.push(0),
        }
    }
    out.number(entry.body.len() as u64);
    out.0.extend_from_slice(&entry.body);
    out.0
}

fn decode(mut bytes: Vec<u8>) -> Option<(Key, Entry)> {
    let (key, status, reason, times, headers, vary, body_offset, body_len) = {
        let total = bytes.len();
        let mut input = Reader(bytes.strip_prefix(MAGIC)?);
        let key = Key {
            partition: input.text()?,
            credentials: input.byte()? == 1,
            url: input.text()?,
        };
        let status = u16::from_le_bytes(input.take(2)?.try_into().ok()?);
        let reason = input.text()?;
        let times = Times {
            requested: time(input.number()?),
            received: time(input.number()?),
        };
        let mut headers = Vec::new();
        for _ in 0..input.number()? {
            headers.push((input.text()?, input.text()?));
        }
        let mut vary = Vec::new();
        for _ in 0..input.number()? {
            let name = input.text()?;
            let value = match input.byte()? {
                1 => Some(input.text()?),
                _ => None,
            };
            vary.push((name, value));
        }
        let length = usize::try_from(input.number()?).ok()?;
        let body_offset = total - input.0.len();
        if input.0.len() < length {
            return None;
        }
        (
            key,
            status,
            reason,
            times,
            headers,
            vary,
            body_offset,
            length,
        )
    };
    let mut body = bytes.split_off(body_offset);
    body.truncate(body_len);
    drop(bytes);
    let entry = Entry {
        status,
        reason,
        headers,
        body,
        vary,
        times,
    };
    Some((key, entry))
}

struct Writer(Vec<u8>);

impl Writer {
    fn number(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn text(&mut self, value: &str) {
        self.number(value.len() as u64);
        self.0.extend_from_slice(value.as_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        if self.0.len() < count {
            return None;
        }
        let (taken, rest) = self.0.split_at(count);
        self.0 = rest;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn number(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn text(&mut self) -> Option<String> {
        let length = usize::try_from(self.number()?).ok()?;
        String::from_utf8(self.take(length)?.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(url: &str) -> Key {
        Key {
            partition: "https://a.test".to_owned(),
            credentials: true,
            url: url.to_owned(),
        }
    }

    fn entry(body: &[u8]) -> Entry {
        Entry {
            status: 200,
            reason: "OK".to_owned(),
            headers: vec![("etag".to_owned(), "\"1\"".to_owned())],
            body: body.to_vec(),
            vary: vec![
                ("origin".to_owned(), None),
                ("accept".to_owned(), Some("*/*".to_owned())),
            ],
            times: Times {
                requested: time(1_000),
                received: time(2_000),
            },
        }
    }

    #[test]
    fn an_entry_reads_back_as_it_was_written() {
        let bytes = encode(&key("https://a.test/x"), &entry(b"body"));
        let (read, decoded) = decode(bytes.clone()).unwrap_or_else(|| panic!("it decodes"));
        assert_eq!(read, key("https://a.test/x"));
        assert_eq!(
            (decoded.status, decoded.body.as_slice(), decoded.vary.len()),
            (200, b"body".as_slice(), 2)
        );
        assert_eq!(decoded.headers, entry(b"").headers);
        assert_eq!(millis(decoded.times.received), 2_000);
        assert!(
            decode(bytes[..bytes.len() - 1].to_vec()).is_none(),
            "a short file is not read"
        );
    }

    #[test]
    fn the_least_recently_used_files_go_past_the_limit_and_a_key_is_checked() {
        let folder = std::env::temp_dir().join(format!(
            "verve-net-disk-{}-{}",
            std::process::id(),
            millis(SystemTime::now())
        ));
        let url = |number: u8| format!("https://a.test/{number}");
        let write = |disk: &Disk, number: u8| {
            disk.write_now(&key(&url(number)), &entry(&[number; 1000]));
        };
        let one = encode(&key(&url(1)), &entry(&[1; 1000])).len() as u64;
        // An entry may take an eighth of the folder: eight fit, and a ninth makes one go.
        let disk = Disk::new(folder.clone(), one * 8 + one / 2, None);
        for number in 1..=8 {
            write(&disk, number);
        }
        assert!(disk.read_now(&key(&url(1))).is_some());
        write(&disk, 9);
        assert!(
            disk.read_now(&key(&url(2))).is_none(),
            "the least recently used went"
        );
        assert!(disk.read_now(&key(&url(1))).is_some());
        assert!(disk.read_now(&key(&url(9))).is_some());
        let mut other = key(&url(9));
        other.credentials = false;
        assert!(
            disk.read_now(&other).is_none(),
            "another key has another file"
        );
        let reopened = Disk::new(folder.clone(), one * 16, None);
        assert!(reopened.read_now(&key(&url(9))).is_some());
        assert!(reopened.read_now(&key(&url(2))).is_none());
        let _ = fs::remove_dir_all(folder);
    }
}
