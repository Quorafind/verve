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
};

use boa_engine::code_cache::CodeCacheBuffer;

/// Packs at or above this size are read through a read-only file mapping so cached bytecode stays
/// in OS file-backed pages rather than private heap allocations.
pub(super) const MMAP_THRESHOLD: u64 = 512 * 1024;

/// A read-only memory mapping of a pack file, shared across cached modules loaded from it.
pub(super) struct PackMap(memmap2::Mmap);

impl AsRef<[u8]> for PackMap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Maps `file` read-only when its size reaches [`MMAP_THRESHOLD`].
pub(super) fn map_pack(file: &fs::File) -> Option<Arc<PackMap>> {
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
            let aside = PathBuf::from(aside);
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
/// is not a pack this build wrote, and is not read.
pub(super) const MAX_PACK: usize = 64 << 20;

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

    /// Whether an entry with `key` is in already.
    pub(super) fn has(&self, key: &Key) -> bool {
        self.written.contains(key)
    }

    /// The pack's bytes: the header, the index, then the code of each entry.
    pub(super) fn finish(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MAGIC.len() + 4 + self.size);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        let mut offset = 0u64;
        for (key, payload, tag) in &self.entries {
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&offset.to_le_bytes());
            bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
            bytes.extend_from_slice(tag);
            offset += payload.len() as u64;
        }
        for (_, payload, _) in &self.entries {
            bytes.extend_from_slice(payload);
        }
        bytes
    }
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
    for entry in bytes.chunks_exact(INDEX_ENTRY) {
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
    for entry in index.chunks_exact(INDEX_ENTRY) {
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
}
