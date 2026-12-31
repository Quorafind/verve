//! The pack's bytes: one file per build holding the compiled code of the modules a run loaded,
//! as a header, an index of (key, offset, length, tag) entries, then the code itself.
//!
//! Split out of [`crate::code_cache`], which keeps what a run decides with them: the format is
//! parsed and written here, and never trusted — every offset and count is checked against the
//! file before anything is read (`docs/startup.md`, "Verve: the pack on disk").

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use boa_engine::code_cache::CodeCacheBuffer;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// What an entry's tag covers besides its key: a domain of its own, so one kind of
/// signed payload is never read as another.
const TAG_DOMAIN: &[u8] = b"verve code cache entry v1";
/// A lock file older than this is assumed left behind by a crashed process and removed.
const STALE_LOCK: Duration = Duration::from_secs(30);
/// Maximum time a writer waits for a peer process's pack lock before skipping the write.
const LOCK_RETRY_BUDGET: Duration = Duration::from_millis(250);

/// Computes the HMAC-SHA256 authenticator for one pack entry under `secret`.
pub(super) fn entry_mac(secret: &[u8; 32], key: &Key, payload: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any size");
    mac.update(TAG_DOMAIN);
    mac.update(key);
    mac.update(&(payload.len() as u64).to_le_bytes());
    mac.update(payload);
    mac
}

/// Lightweight cross-process lock file (`<pack>.lock`) serializing read-merge-rename updates.
pub(super) struct PackLock {
    path: PathBuf,
}

impl PackLock {
    /// Acquires `<pack>.lock` via atomic `create_new`, clearing stale locks left by crashed
    /// processes and retrying briefly under contention.
    pub(super) fn acquire(pack: &Path) -> Option<Self> {
        let mut lock = pack.as_os_str().to_owned();
        lock.push(".lock");
        let path = PathBuf::from(lock);
        let start = Instant::now();
        let mut delay = Duration::from_millis(5);
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Some(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if let Ok(meta) = fs::metadata(&path)
                        && let Ok(modified) = meta.modified()
                        && SystemTime::now()
                            .duration_since(modified)
                            .is_ok_and(|age| age >= STALE_LOCK)
                    {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if start.elapsed() >= LOCK_RETRY_BUDGET {
                        return None;
                    }
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_millis(40));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for PackLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Packs at or above this size are read through a read-only file mapping so cached bytecode stays
/// in OS file-backed pages rather than private heap allocations.
pub(super) const MMAP_THRESHOLD: u64 = 512 * 1024;

/// A read-only memory mapping of a pack file, shared across cached modules loaded from it.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct PackMap(memmap2::Mmap);

#[cfg(target_arch = "wasm32")]
pub(super) struct PackMap(Vec<u8>);

impl AsRef<[u8]> for PackMap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Maps `file` read-only when its size reaches [`MMAP_THRESHOLD`].
pub(super) fn map_pack(file: &fs::File) -> Option<Arc<PackMap>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = file;
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let len = file.metadata().ok()?.len();
        if len < MMAP_THRESHOLD || len > (MAX_PACK + 12) as u64 {
            return None;
        }
        // SAFETY: Packs are never modified in place — updates write to a new temporary file and
        // atomically rename it into place, leaving any mapped file descriptor backed by immutable
        // bytes. Every entry is also verified by HMAC-SHA256 before decoding.
        let mmap = unsafe { memmap2::MmapOptions::new().map(file).ok()? };
        Some(Arc::new(PackMap(mmap)))
    }
}

/// Returns a zero-copy [`CodeCacheBuffer`] referencing `located` inside `map`.
pub(super) fn read_mapped(
    map: &Arc<PackMap>,
    code_start: u64,
    located: Located,
) -> Option<CodeCacheBuffer> {
    let start = usize::try_from(code_start.checked_add(located.offset)?).ok()?;
    let end = start.checked_add(usize::try_from(located.len).ok()?)?;
    let backing: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::clone(map) as _;
    CodeCacheBuffer::from_shared(backing, start..end)
}

/// Moves `temp` into `path`. On Windows, if `path` is still read-only mapped by live modules,
/// moves the old file aside to a `.old` sibling first (permitted by NTFS with `FILE_SHARE_DELETE`)
/// so the updated pack lands atomically without disturbing existing mappings.
pub(super) fn replace_pack(temp: &Path, path: &Path) -> io::Result<()> {
    match fs::rename(temp, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            let mut nonce = [0u8; 4];
            let _ = getrandom::fill(&mut nonce);
            let mut aside = path.as_os_str().to_owned();
            aside.push(format!(
                ".{}.{}.old",
                std::process::id(),
                crate::encoding::hex(&nonce)
            ));
            let aside = std::path::PathBuf::from(aside);
            fs::rename(path, &aside)?;
            match fs::rename(temp, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&aside);
                    Ok(())
                }
                Err(rename_err) => {
                    let _ = fs::rename(&aside, path);
                    Err(rename_err)
                }
            }
        }
        Err(err) => Err(err),
    }
}

/// What a pack starts with: the format's name and version. A larger number is not read.
pub(super) const MAGIC: &[u8; 8] = b"VERVEPK\x02";

/// The most a pack holds; past it, the entries no run has read lately go first. A larger file
/// is not a pack this build wrote, and is not read. Sized to 256 MiB so 10+ heavy multi-bundle
/// sites (which read only touched pages via read-only mmap) are not evicted mid-session.
pub(super) const MAX_PACK: usize = 256 << 20;

pub(super) const KEY_LEN: usize = 32;
pub(super) const TAG_LEN: usize = 32;

/// The length of an entry in a pack's index: its key, where its code is and how long, its tag.
pub(super) const INDEX_ENTRY: usize = KEY_LEN + 8 + 8 + TAG_LEN;

pub(super) type Key = [u8; KEY_LEN];
pub(super) type Tag = [u8; TAG_LEN];

/// Where an entry's code is in a pack (from the start of the code), how long it is, and its
/// tag.
#[derive(Clone, Copy)]
pub(super) struct Located {
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) tag: Tag,
}

/// A pack being written: its entries in order, until it is full.
#[derive(Default)]
pub(super) struct PackWriter {
    entries: Vec<(Key, Vec<u8>, Tag)>,
    size: usize,
    written: HashSet<Key>,
}

impl PackWriter {
    /// Adds an entry, unless one with its key is in already or the pack is full.
    pub(super) fn put(&mut self, key: &Key, payload: &[u8], tag: &Tag) {
        let size = INDEX_ENTRY + payload.len();
        if self.size + size > MAX_PACK || !self.written.insert(*key) {
            return;
        }
        self.size += size;
        self.entries.push((*key, payload.to_vec(), *tag));
    }

    /// Adds an entry taking ownership of `payload` without copying it.
    pub(super) fn put_owned(&mut self, key: Key, payload: Vec<u8>, tag: Tag) {
        let size = INDEX_ENTRY + payload.len();
        if self.size + size > MAX_PACK || !self.written.insert(key) {
            return;
        }
        self.size += size;
        self.entries.push((key, payload, tag));
    }

    /// Whether an entry with `key` is in already.
    pub(super) fn has(&self, key: &Key) -> bool {
        self.written.contains(key)
    }

    /// Writes the pack header, index and each entry's payload directly to `writer` without
    /// assembling a second full-pack buffer in memory.
    pub(super) fn write_to<W: io::Write>(&self, writer: &mut W) -> io::Result<()> {
        let mut header = Vec::with_capacity(MAGIC.len() + 4 + self.entries.len() * INDEX_ENTRY);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        let mut offset = 0u64;
        for (key, payload, tag) in &self.entries {
            header.extend_from_slice(key);
            header.extend_from_slice(&offset.to_le_bytes());
            header.extend_from_slice(&(payload.len() as u64).to_le_bytes());
            header.extend_from_slice(tag);
            offset += payload.len() as u64;
        }
        writer.write_all(&header)?;
        for (_, payload, _) in &self.entries {
            writer.write_all(payload)?;
        }
        Ok(())
    }

    /// The pack's bytes: the header, the index, then the code of each entry.
    #[cfg(test)]
    pub(super) fn finish(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MAGIC.len() + 4 + self.size);
        self.write_to(&mut bytes).expect("in-memory write");
        bytes
    }
}

/// Handles to the previously opened pack snapshot, moved into a write job so already-verified
/// `used` entries can be copied forward without recomputing their HMACs.
pub(super) struct OpenedSnapshot {
    pub(super) mmap: Option<Arc<PackMap>>,
    pub(super) file: Option<fs::File>,
    pub(super) code_start: u64,
    pub(super) used_located: Vec<(Key, Located)>,
}

/// Self-contained pack write task executable either synchronously on exit or on a background
/// thread once loading settles.
pub(super) struct PackWriteJob {
    pub(super) pack: PathBuf,
    pub(super) secret: [u8; 32],
    pub(super) pending: Vec<(Key, Vec<u8>, Tag)>,
    pub(super) used: Vec<Key>,
    pub(super) opened: OpenedSnapshot,
}

/// Merges `job.pending`, `job.used`, and authentic on-disk entries under [`PackLock`], then
/// streams the updated pack to a temporary file and atomically replaces `job.pack`.
pub(super) fn run_pack_write(mut job: PackWriteJob) -> bool {
    let Some(_lock) = PackLock::acquire(&job.pack) else {
        return false;
    };
    let disk = crate::code_cache::open_no_follow(&job.pack)
        .and_then(|mut file| {
            use std::io::Read as _;
            let len = file.metadata()?.len();
            if len > (MAX_PACK + 12) as u64 {
                return Ok(Vec::new());
            }
            let mut bytes = Vec::with_capacity(len as usize);
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .unwrap_or_default();
    let on_disk = parse_pack(&disk);
    let authentic = |key: &Key, payload: &[u8], tag: &Tag| {
        entry_mac(&job.secret, key, payload)
            .verify_slice(tag)
            .is_ok()
    };

    let mut out = PackWriter::default();
    // Newest first (owned, zero-copy), then what this run read, then the rest as they were.
    for (key, payload, tag) in job.pending.into_iter().rev() {
        out.put_owned(key, payload, tag);
    }
    let opened_index: HashMap<Key, Located> = job.opened.used_located.into_iter().collect();
    for key in &job.used {
        if out.has(key) {
            continue;
        }
        // Entries in `opened_index` were already authenticated by `CodeCache::load` from this
        // immutable opened pack handle, so they do not need a second HMAC pass.
        if let Some(&located) = opened_index.get(key)
            && let Some(payload) = read_entry(
                job.opened.mmap.as_ref(),
                job.opened.file.as_mut(),
                job.opened.code_start,
                located,
            )
        {
            out.put(key, payload.as_slice(), &located.tag);
            continue;
        }
        if let Some((payload, tag)) = on_disk.entries.get(key)
            && authentic(key, payload, tag)
        {
            out.put(key, payload, tag);
        }
    }
    for key in &on_disk.order {
        if let Some((payload, tag)) = on_disk.entries.get(key)
            && !out.has(key)
            && authentic(key, payload, tag)
        {
            out.put(key, payload, tag);
        }
    }
    // Release the opened pack handles before replacing the file on disk (important on Windows).
    job.opened.mmap = None;
    job.opened.file = None;

    write_pack_atomically(&job.pack, &out).is_ok()
}

/// Streams `out` to a temporary file beside `path` and atomically replaces `path`.
fn write_pack_atomically(path: &Path, out: &PackWriter) -> io::Result<()> {
    let mut nonce = [0u8; 8];
    let _ = getrandom::fill(&mut nonce);
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        crate::encoding::hex(&nonce)
    ));
    let temp = PathBuf::from(temp);
    let result = (|| {
        let mut file = crate::code_cache::inheriting_file(&temp)?;
        out.write_to(&mut file)?;
        drop(file);
        replace_pack(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Reads a pack's index from `file`: each entry's place, and where their code starts. `None`
/// if the file is not a pack, or its index is cut short.
pub(super) fn read_index(file: &mut fs::File) -> Option<(HashMap<Key, Located>, u64)> {
    use std::io::Read as _;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != MAGIC.as_slice() {
        return None;
    }
    let count = u32::from_le_bytes(header[8..].try_into().ok()?) as usize;
    let len = file.metadata().ok()?.len();
    // A pack this build wrote is no larger than `MAX_PACK`, nor its index: what claims more is
    // not read, so a file made to look large costs nothing.
    if len > (MAX_PACK + 12) as u64 || count > MAX_PACK / INDEX_ENTRY {
        return None;
    }
    let index_len = count.checked_mul(INDEX_ENTRY)?;
    let code_start = 12u64.checked_add(index_len as u64)?;
    if code_start > len {
        return None;
    }
    let mut bytes = vec![0u8; index_len];
    file.read_exact(&mut bytes).ok()?;
    let code_len = len - code_start;
    let mut index = HashMap::with_capacity(count);
    for entry in bytes.as_chunks::<INDEX_ENTRY>().0 {
        let (key, rest) = entry.split_at(KEY_LEN);
        let (offset, rest) = rest.split_at(8);
        let (code, tag) = rest.split_at(8);
        let located = Located {
            offset: u64::from_le_bytes(offset.try_into().ok()?),
            len: u64::from_le_bytes(code.try_into().ok()?),
            tag: tag.try_into().ok()?,
        };
        // An entry whose code is not inside the pack is left out.
        if located
            .offset
            .checked_add(located.len)
            .is_some_and(|end| end <= code_len)
        {
            index.entry(key.try_into().ok()?).or_insert(located);
        }
    }
    Some((index, code_start))
}

/// Reads an entry's code from the pack `file`.
pub(super) fn read_code(file: &mut fs::File, code_start: u64, located: Located) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(code_start.checked_add(located.offset)?))
        .ok()?;
    let mut code = vec![0u8; usize::try_from(located.len).ok()?];
    file.read_exact(&mut code).ok()?;
    Some(code)
}

/// Reads an entry from an opened pack, using its read-only mapping when available.
pub(super) fn read_entry(
    mmap: Option<&Arc<PackMap>>,
    file: Option<&mut fs::File>,
    code_start: u64,
    located: Located,
) -> Option<CodeCacheBuffer> {
    if let Some(mmap) = mmap {
        read_mapped(mmap, code_start, located)
    } else {
        read_code(file?, code_start, located).map(CodeCacheBuffer::from)
    }
}

/// The entries of a pack read whole, as far as its index holds, by key and in order.
#[derive(Default)]
pub(super) struct OnDisk<'a> {
    pub(super) entries: HashMap<Key, (&'a [u8], Tag)>,
    pub(super) order: Vec<Key>,
}

/// Reads a whole pack's bytes into its entries, in the order it holds them.
pub(super) fn parse_pack(bytes: &[u8]) -> OnDisk<'_> {
    let mut pack = OnDisk::default();
    let Some(rest) = bytes.strip_prefix(MAGIC.as_slice()) else {
        return pack;
    };
    let Some((count, rest)) = rest.split_first_chunk::<4>() else {
        return pack;
    };
    let count = u32::from_le_bytes(*count) as usize;
    if count > MAX_PACK / INDEX_ENTRY {
        return pack;
    }
    let Some(index_len) = count.checked_mul(INDEX_ENTRY) else {
        return pack;
    };
    if rest.len() < index_len {
        return pack;
    }
    let (index, code) = rest.split_at(index_len);
    for entry in index.as_chunks::<INDEX_ENTRY>().0 {
        let (key, rest) = entry.split_at(KEY_LEN);
        let (offset, rest) = rest.split_at(8);
        let (len, tag) = rest.split_at(8);
        let (Ok(key), Ok(offset), Ok(len), Ok(tag)) = (
            <Key>::try_from(key),
            <[u8; 8]>::try_from(offset),
            <[u8; 8]>::try_from(len),
            <Tag>::try_from(tag),
        ) else {
            continue;
        };
        let (Ok(offset), Ok(len)) = (
            usize::try_from(u64::from_le_bytes(offset)),
            usize::try_from(u64::from_le_bytes(len)),
        ) else {
            continue;
        };
        let Some(payload) = offset
            .checked_add(len)
            .and_then(|end| code.get(offset..end))
        else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = pack.entries.entry(key) {
            pack.order.push(key);
            slot.insert((payload, tag));
        }
    }
    pack
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_pack_maps_read_only_and_can_be_replaced_while_mapped() {
        let dir = std::env::temp_dir().join(format!("verve-pack-mmap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pack_path = dir.join("test.pack");
        let temp_path = dir.join("test.pack.tmp");

        let key_a: Key = [0x11; KEY_LEN];
        let tag_a: Tag = [0x22; TAG_LEN];
        let payload_a = vec![0xAB; (MMAP_THRESHOLD as usize) + 4096];

        let mut writer = PackWriter::default();
        writer.put(&key_a, &payload_a, &tag_a);
        fs::write(&pack_path, writer.finish()).unwrap();

        let mut file = fs::File::open(&pack_path).unwrap();
        let (index, code_start) = read_index(&mut file).unwrap();
        let mmap = map_pack(&file).expect("large pack should use read-only mmap");
        let located = index[&key_a];
        let buf = read_mapped(&mmap, code_start, located).unwrap();
        assert_eq!(buf.as_slice(), payload_a.as_slice());

        // Drop the pack's own handles while `buf` still keeps the read-only mapping alive,
        // then replace the pack on disk (including on Windows where the file is still mapped).
        drop(mmap);
        drop(file);
        let key_b: Key = [0x33; KEY_LEN];
        let tag_b: Tag = [0x44; TAG_LEN];
        let mut writer2 = PackWriter::default();
        writer2.put(&key_b, b"updated-entry", &tag_b);
        fs::write(&temp_path, writer2.finish()).unwrap();
        replace_pack(&temp_path, &pack_path).unwrap();

        // The live mapped buffer still reads its immutable bytes, while the new pack is on disk.
        assert_eq!(buf.as_slice().len(), payload_a.len());
        assert_eq!(buf.as_slice()[0], 0xAB);
        let disk = fs::read(&pack_path).unwrap();
        let parsed = parse_pack(&disk);
        assert_eq!(parsed.entries[&key_b].0, b"updated-entry");

        drop(buf);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_lock_serializes_and_put_owned_streams_identically() {
        let dir = std::env::temp_dir().join(format!("verve-pack-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pack_path = dir.join("locked.pack");
        let lock_path = dir.join("locked.pack.lock");

        let lock = PackLock::acquire(&pack_path).expect("initial lock should succeed");
        assert!(lock_path.exists());
        // Holding the lock in another thread prevents concurrent acquisition until released.
        let p = pack_path.clone();
        let waiter = std::thread::spawn(move || PackLock::acquire(&p).is_some());
        std::thread::sleep(Duration::from_millis(30));
        drop(lock);
        assert!(!lock_path.exists());
        assert!(waiter.join().unwrap(), "waiter should acquire after drop");
        assert!(!lock_path.exists());

        let k1: Key = [0x01; KEY_LEN];
        let k2: Key = [0x02; KEY_LEN];
        let t1: Tag = [0x10; TAG_LEN];
        let t2: Tag = [0x20; TAG_LEN];
        let mut owned = PackWriter::default();
        owned.put_owned(k1, b"hello".to_vec(), t1);
        owned.put_owned(k2, b"world!".to_vec(), t2);
        let mut copied = PackWriter::default();
        copied.put(&k1, b"hello", &t1);
        copied.put(&k2, b"world!", &t2);
        assert_eq!(owned.finish(), copied.finish());

        let _ = fs::remove_dir_all(&dir);
    }
}
