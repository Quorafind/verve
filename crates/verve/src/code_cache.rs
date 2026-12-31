//! The code cache: the compiled code of the ES modules a runtime loads, kept on disk so the next
//! run reads it back instead of parsing and compiling the same source again. Off until an
//! embedder gives it a directory and a secret ([`crate::Runtime::set_code_cache_dir_with_secret`];
//! `verve run` takes `--code-cache=<dir>` or `VERVE_CODE_CACHE`, with the user's own secret, see
//! [`user_secret`]). See `docs/startup.md`.
//!
//! The entries of one build live in one file, `<dir>/<build>.pack`: opening a file costs more
//! than reading one (on Windows, with a scanner looking at each, about half a millisecond), so a
//! run opens the pack once, reads its index, and reads each module's entry from it when the
//! module is loaded; nothing else of it stays in memory. What a run compiles is added to the
//! pack when its loading settles (see [`flush`]), when the process exits and when the runtime
//! is dropped.
//!
//! # Trust
//!
//! What is read back is run as code, so an entry is only read if it is authentic: it carries an
//! HMAC-SHA256 of its key and code under a 32-byte secret that is **not** in the directory —
//! the embedder's, or for `verve run` the user's, kept in a private file of their own. Anyone
//! who can write the directory but not read the secret can make modules compile again, nothing
//! more. Its key, a SHA-256 of this build's fingerprint, the realm's global scope and the
//! whole source text, means an entry is only found for the very source, build and global scope
//! it was compiled for.
//!
//! An entry that passes is still checked to be well formed by Boa before it runs (see
//! `boa_engine::code_cache`), and anything refused falls back to compiling the source. The pack
//! is written to a temporary file renamed into place. The directory is made private to the user
//! (owner-only on Windows, `0700` elsewhere, where one owned by someone else or writable by
//! others is refused), and JavaScript the runtime runs can neither read nor write it, nor the
//! user's secret, whatever its file permissions grant.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use boa_engine::{Context, code_cache::CodeCacheBuffer};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::code_cache_load::{DeferredQueue, Kind};
pub use crate::code_cache_stats::CodeCacheStats;
pub(crate) use crate::code_cache_stats::stats;
use crate::code_cache_sweep;
use crate::encoding::hex;

/// How long new entries wait for more to join them before the pack is written.
const SETTLE: Duration = Duration::from_millis(100);

use crate::code_cache_pack::{
    Key, Located, OpenedSnapshot, PackMap, PackWriteJob, Tag, entry_mac, map_pack, read_entry,
    read_index, run_pack_write,
};

/// The pack as this run knows it: what it opened, what it read, what it has to write.
#[derive(Default)]
pub(crate) struct Pack {
    /// Whether the pack has been opened (whether or not there was one).
    opened: bool,
    /// The pack as it was when it was opened: a pack written since replaces the file, not what
    /// this handle reads.
    file: Option<fs::File>,
    /// Read-only mapping of `file` for large packs so cached modules stay file-backed.
    mmap: Option<std::sync::Arc<PackMap>>,
    /// Where the code of the pack's entries starts in it.
    code_start: u64,
    /// Each entry of the pack, checked when it is read.
    pub(crate) index: HashMap<Key, Located>,
    /// The entries this run read, which stay ahead of those it did not.
    pub(crate) used: HashSet<Key>,
    /// What this run compiled and has not written yet, with its tag.
    pub(crate) pending: Vec<(Key, Vec<u8>, Tag)>,
    /// When the first pending entry came.
    pending_since: Option<Instant>,
    /// Classic scripts deferred from synchronous eager compilation until idle or flush.
    pub(crate) deferred: DeferredQueue,
}

/// A directory of compiled modules, and the secret its entries are signed with.
pub(crate) struct CodeCache {
    /// The cache directory itself: checked private to the user before a pack is written, and swept
    /// of old packs.
    dir: PathBuf,
    pack: PathBuf,
    /// 已解析的受保护路径；无论当前执行环境是否启用缓存，都禁止 JavaScript 访问。
    protection: Protection,
    secret: [u8; 32],
    fingerprint: [u8; 32],
    pub(crate) state: RefCell<Pack>,
    stats: std::cell::Cell<CodeCacheStats>,
    /// Whether this run has already swept the old packs.
    swept: std::cell::Cell<bool>,
    /// In-flight background pack write started after loading settled.
    bg_writer: RefCell<Option<std::thread::JoinHandle<()>>>,
}

/// 跨 Worker 边界只传递禁止访问的路径，不传递密钥、缓存包句柄或缓存状态。
#[derive(Clone, Default)]
pub(crate) struct Protection {
    roots: Vec<PathBuf>,
}

impl Protection {
    pub(crate) fn inherit(&mut self, parent: Self) {
        for root in parent.roots {
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
    }

    fn protects(&self, path: &Path, subtree: bool) -> bool {
        self.roots
            .iter()
            .any(|root| within(path, root) || (subtree && within(root, path)))
    }
}

impl std::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCache")
            .field("pack", &self.pack)
            .finish_non_exhaustive()
    }
}

impl CodeCache {
    /// The cache in `dir`, made private to the user if it is not there, its entries signed
    /// with `secret`. `protected` are files of the secret's that JavaScript may not reach.
    ///
    /// # Errors
    ///
    /// If the directory cannot be made, or is not private to the user.
    pub(crate) fn open(dir: &Path, secret: [u8; 32], protected: Vec<PathBuf>) -> io::Result<Self> {
        let fingerprint = build_fingerprint();
        Self::open_with(dir, secret, protected, fingerprint)
    }

    /// [`CodeCache::open`] for a fingerprint the caller already has (the default directory's run
    /// has it before it knows whether the cache is worth opening).
    pub(crate) fn open_with(
        dir: &Path,
        secret: [u8; 32],
        protected: Vec<PathBuf>,
        fingerprint: [u8; 32],
    ) -> io::Result<Self> {
        create_private_dir(dir)?;
        check_private(dir, false)?;
        let dir = crate::permission::real(dir, true);
        Ok(Self {
            pack: pack_in(&dir, &fingerprint),
            dir: dir.clone(),
            protection: Protection {
                roots: std::iter::once(dir)
                    .chain(
                        protected
                            .iter()
                            .map(|path| crate::permission::real(path, true)),
                    )
                    .collect(),
            },
            secret,
            fingerprint,
            state: RefCell::default(),
            stats: std::cell::Cell::default(),
            swept: std::cell::Cell::default(),
            bg_writer: RefCell::default(),
        })
    }

    /// 仅继承访问拒绝规则，不会启用缓存或共享密钥。
    pub(crate) fn protection(&self) -> Protection {
        self.protection.clone()
    }

    /// The key of the entry for `source`, compiled against a global scope of digest `global`,
    /// when the code is `kind`. `name` is where the source came from, for the kinds kept per
    /// address (a page's classic script); it is empty for the others, whose keys are what they
    /// were before it.
    fn key(&self, kind: Kind, name: &str, source: &str, global: u64) -> Key {
        let mut hash = Sha256::new();
        hash.update(b"verve code cache key v2\0");
        hash.update(kind.domain());
        hash.update(self.fingerprint);
        hash.update(global.to_le_bytes());
        if !name.is_empty() {
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
        }
        hash.update((source.len() as u64).to_le_bytes());
        hash.update(source.as_bytes());
        hash.finalize().into()
    }

    fn mac(&self, key: &Key, payload: &[u8]) -> Hmac<Sha256> {
        entry_mac(&self.secret, key, payload)
    }

    fn join_bg(&self) {
        if let Some(handle) = self.bg_writer.borrow_mut().take() {
            let _ = handle.join();
        }
    }

    /// Adds to what the cache has done: what `update` changes in the counts is kept.
    pub(crate) fn count(&self, update: impl FnOnce(&mut CodeCacheStats)) {
        let mut stats = self.stats.get();
        update(&mut stats);
        self.stats.set(stats);
    }

    /// What the cache has done so far.
    pub(crate) fn stats(&self) -> CodeCacheStats {
        self.stats.get()
    }

    /// The compiled code kept for `source`, if there is an authentic entry for it; `Err` if
    /// there is an entry that is not.
    pub(crate) fn load(
        &self,
        kind: Kind,
        name: &str,
        source: &str,
        global: u64,
    ) -> Result<Option<CodeCacheBuffer>, ()> {
        let key = self.key(kind, name, source, global);
        let mut state = self.state.borrow_mut();
        if !state.opened {
            state.opened = true;
            if let Ok(mut file) = open_no_follow(&self.pack)
                && let Some((index, code_start)) = read_index(&mut file)
            {
                // Eviction judges recent use by this time; if it cannot be set, this run just does
                // not count as a use.
                let _ = file.set_modified(std::time::SystemTime::now());
                state.mmap = map_pack(&file);
                state.index = index;
                state.code_start = code_start;
                state.file = Some(file);
            }
        }
        let Some(located) = state.index.get(&key).copied() else {
            return Ok(None);
        };
        let code_start = state.code_start;
        let pack = &mut *state;
        let payload =
            read_entry(pack.mmap.as_ref(), pack.file.as_mut(), code_start, located).ok_or(())?;
        // Constant time: how much of a forged tag matched says nothing.
        self.mac(&key, payload.as_slice())
            .verify_slice(&located.tag)
            .map_err(|_| ())?;
        state.used.insert(key);
        Ok(Some(payload))
    }

    /// Keeps `payload`, compiled from `source`, for the next run.
    pub(crate) fn store(
        &self,
        kind: Kind,
        name: &str,
        source: &str,
        global: u64,
        payload: Vec<u8>,
    ) {
        let key = self.key(kind, name, source, global);
        let tag = self.mac(&key, &payload).finalize().into_bytes().into();
        let mut state = self.state.borrow_mut();
        state.pending.push((key, payload, tag));
        state.pending_since.get_or_insert_with(Instant::now);
    }

    /// Writes what this run compiled into the pack, with what is there already, if there is
    /// anything to write and `settled` (or it has waited long enough for more to join it).
    /// Failing to is no error: the next run compiles again.
    fn write(&self, settled: bool) {
        if settled {
            self.join_bg();
        }
        let mut state = self.state.borrow_mut();
        let Some(since) = state.pending_since else {
            return;
        };
        if !settled && since.elapsed() < SETTLE {
            return;
        }
        if !settled {
            drop(state);
            self.join_bg();
            state = self.state.borrow_mut();
            if state.pending.is_empty() {
                return;
            }
        }
        let used: Vec<Key> = state.used.iter().copied().collect();
        let used_located: Vec<(Key, Located)> = used
            .iter()
            .filter_map(|key| state.index.get(key).copied().map(|loc| (*key, loc)))
            .collect();
        let job = PackWriteJob {
            pack: self.pack.clone(),
            secret: self.secret,
            pending: std::mem::take(&mut state.pending),
            used,
            opened: OpenedSnapshot {
                mmap: state.mmap.take(),
                file: state.file.take(),
                code_start: state.code_start,
                used_located,
            },
        };
        *state = Pack {
            used: std::mem::take(&mut state.used),
            deferred: std::mem::take(&mut state.deferred),
            ..Pack::default()
        };
        drop(state);

        if settled {
            let _ = run_pack_write(job);
            // The script has run: reading the directory and deleting old packs now costs the next
            // run nothing. Once a run, and `sweep` itself is once a day.
            if !self.swept.replace(true) {
                sweep(&self.dir, &self.pack, SystemTime::now());
            }
        } else if let Ok(handle) = std::thread::Builder::new()
            .name("verve-code-cache".into())
            .spawn(move || {
                let _ = run_pack_write(job);
            })
        {
            *self.bg_writer.borrow_mut() = Some(handle);
        }
    }
}

impl Drop for CodeCache {
    fn drop(&mut self) {
        self.write(true);
    }
}

/// Deletes other builds' packs and marks in `dir` that `docs/startup.md` says are stale, keeping
/// `current`'s, as of `now`: once a day at most, and never on the startup path. Failing to is no
/// error.
pub(crate) fn sweep(dir: &Path, current: &Path, now: SystemTime) {
    code_cache_sweep::sweep(dir, current, now);
}

/// The pack of the build `fingerprint` is, in `dir`.
pub(crate) fn pack_in(dir: &Path, fingerprint: &[u8; 32]) -> PathBuf {
    let mut name = hex(&fingerprint[..8]);
    name.push_str(".pack");
    dir.join(name)
}

/// `verve run`'s cache directory when neither the flag nor the variable names one: under the
/// user's cache folder, apart from their secret. `None` where there is no such folder.
pub(crate) fn default_dir() -> Option<PathBuf> {
    let variable = |name| std::env::var_os(name).map(PathBuf::from);
    if cfg!(windows) {
        default_dir_in(variable("LOCALAPPDATA"), None, None, true)
    } else {
        default_dir_in(None, variable("XDG_CACHE_HOME"), variable("HOME"), false)
    }
}

/// [`default_dir`] from the variables it reads. A value that is not an absolute path is ignored, as
/// the XDG specification says of `XDG_CACHE_HOME`, so the cache never lands in the working directory.
fn default_dir_in(
    local_app_data: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    home: Option<PathBuf>,
    windows: bool,
) -> Option<PathBuf> {
    let absolute = |path: &Option<PathBuf>| path.clone().filter(|path| path.is_absolute());
    let base = if windows {
        absolute(&local_app_data)?.join("Verve")
    } else {
        match absolute(&xdg_cache_home) {
            Some(cache) => cache.join("verve"),
            None => absolute(&home)?.join(".cache/verve"),
        }
    };
    Some(base.join("code-cache"))
}

/// A new file beside the pack, whose access the folder it is made in decides: `CodeCache::open` has
/// made and checked that folder private to the user by then, so the file inherits that and writing
/// a pack builds no second DACL of its own (`docs/electron/packages/P67-code-cache-default.md`).
#[cfg(windows)]
pub(crate) fn inheriting_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(not(windows))]
pub(crate) fn inheriting_file(path: &Path) -> io::Result<fs::File> {
    private_file(path)
}

/// A new file only its owner can read and write, where the platform says who can.
#[cfg(not(windows))]
fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(windows)]
fn private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        },
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    with_private_security(|attributes| {
        // SAFETY: 路径以 NUL 结尾，安全描述符在创建期间有效；CREATE_NEW 不打开已有对象。
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 创建成功的句柄只交给 File 一次，由 File 负责关闭。
        Ok(unsafe { fs::File::from_raw_handle(handle) })
    })
}

/// The user's own code cache secret, for `verve run`: 32 random bytes in a file only they can
/// read, outside any cache directory — `%LOCALAPPDATA%\Verve\code-cache-secret` on Windows,
/// `$XDG_CONFIG_HOME/verve/code-cache-secret` (or `~/.config/verve/…`) elsewhere — made the
/// first time. Answers the secret and its file.
///
/// # Errors
///
/// If there is no such place, the file or its folder is not private to the user, or the file is
/// not a secret (the wrong length): the caller runs without a cache then.
pub(crate) fn user_secret() -> io::Result<([u8; 32], PathBuf)> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Verve"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("verve"))
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/verve"))
            })
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no per-user folder for the secret"))?;
    create_private_dir(&base)?;
    check_private(&base, false)?;
    let path = base.join("code-cache-secret");
    Ok((private_secret(&path)?, path))
}

/// The secret in the file `path`, made at random the first time: written whole and synced
/// beside it, then linked into place only if no other process has made one meanwhile, so the
/// first secret made is the one every process uses.
fn private_secret(path: &Path) -> io::Result<[u8; 32]> {
    let read = |path: &Path| -> io::Result<[u8; 32]> {
        let mut file = open_no_follow(path)?;
        check_private_file(&file, path, true)?;
        read_secret_bytes(&mut file)
    };
    if fs::symlink_metadata(path).is_ok() {
        return read(path);
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| io::Error::other(e.to_string()))?;
    let mut nonce = [0u8; 8];
    let _ = getrandom::fill(&mut nonce);
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".{}.{}.tmp", std::process::id(), hex(&nonce)));
    let temp = PathBuf::from(temp);
    let made = (|| {
        let mut file = private_file(&temp)?;
        file.write_all(&secret)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temp, path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            // 即使文件系统不支持硬链接，也不能替换并发创建成功的密钥。
            // 无法安全创建密钥时禁用缓存，而不是更换已有密钥。
            other => other,
        }
    })();
    let _ = fs::remove_file(&temp);
    made?;
    read(path)
}

/// 最多读取 32 字节密钥及 1 字节超长探测数据，即使读取期间文件增长也不会多读。
fn read_secret_bytes(reader: impl io::Read) -> io::Result<[u8; 32]> {
    use std::io::Read as _;
    let mut bytes = Vec::with_capacity(33);
    reader.take(33).read_to_end(&mut bytes)?;
    bytes.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the code cache secret is not 32 bytes",
        )
    })
}

/// Whether `path` is `root` or inside it, as paths compare where they are (without case on
/// Windows).
fn within(path: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let path = path.to_string_lossy().to_lowercase().replace('/', "\\");
        let root = root.to_string_lossy().to_lowercase().replace('/', "\\");
        let root = root.trim_end_matches('\\');
        path == root || path.starts_with(&format!("{root}\\"))
    } else {
        path.starts_with(root)
    }
}

/// Opens `path` to read, not following a link at its end.
pub(crate) fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// Makes the folder `path` (and the folders it is in) if it is not there; every folder it makes
/// only its owner can reach: `0700`, or on Windows a protected DACL granting its owner alone.
/// A parent made by `create_dir_all` would carry the DACL of whatever holds it, and
/// [`check_private`] refuses that the next time the cache is opened: the default directory's
/// first run makes `%LOCALAPPDATA%\Verve` — the folder the secret lives in — this way.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_private_dir(parent)?;
    }
    let made = make_private_dir(path);
    match made {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
fn make_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(windows)]
fn make_private_dir(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    with_private_security(|attributes| {
        // Safety: `wide` is a NUL-terminated wide path and `attributes` points at a valid
        // descriptor for the length of the call.
        // SAFETY: 路径和安全描述符在此调用期间有效，所有者和 DACL 随目录原子创建。
        let made = unsafe { CreateDirectoryW(wide.as_ptr(), attributes) };
        if made == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

#[cfg(windows)]
fn with_private_security<T>(
    create: impl FnOnce(&windows_sys::Win32::Security::SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            SECURITY_ATTRIBUTES,
        },
    };
    with_current_user_sid(|sid| {
        let mut text = std::ptr::null_mut();
        // SAFETY: SID 属于尚未释放的令牌缓冲区；系统分配的字符串在复制后释放。
        if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        // SAFETY: 转换成功返回以 NUL 结尾的 UTF-16 字符串。
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: 已确定字符串长度，复制后不再引用这块系统分配的内存。
        let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: 字符串由 ConvertSidToStringSidW 分配，且仅释放一次。
        unsafe { LocalFree(text.cast()) };
        // 默认 TokenOwner 可能是 Administrators，而校验要求 TokenUser；必须在创建时
        // 显式指定用户所有者，不能先暴露对象再改 owner，也不能继承父目录的宽权限。
        // Protected (no inherited entries), full access for the folder's owner, inherited by what
        // is made in it.
        let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid})\0")
            .encode_utf16()
            .collect();
        let mut descriptor = std::ptr::null_mut();
        // Safety: `sddl` is a NUL-terminated wide string; `descriptor` receives a descriptor
        // allocated by the system, freed below.
        // SAFETY: 描述符含独立的 SID 副本，存活至文件或目录创建调用结束。
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // 创建路径先保存系统错误为 io::Error，再释放描述符，避免清理覆盖错误码。
        let result = create(&attributes);
        // Safety: `descriptor` was allocated by the conversion above.
        // SAFETY: 创建调用已结束，描述符及其中的 SID 不再被引用，且仅释放一次。
        unsafe { LocalFree(descriptor) };
        result
    })
}

#[cfg(not(any(unix, windows)))]
fn make_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// 校验已打开的对象，确保密钥权限与读取的字节来自同一文件。
fn check_private(path: &Path, secret: bool) -> io::Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = open_no_follow(path)?;
    check_private_file(&file, path, secret)
}

fn not_private(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} is not private to this user", path.display()),
    )
}

fn check_private_file(file: &fs::File, path: &Path, secret: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if (secret && !metadata.is_file()) || (!secret && !metadata.is_dir()) {
        return Err(not_private(path));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Safety: `geteuid` only reads the process's credentials.
        let euid = unsafe { libc::geteuid() };
        let forbidden = if secret { 0o077 } else { 0o022 };
        if metadata.uid() != euid || metadata.mode() & forbidden != 0 {
            return Err(not_private(path));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || !windows_private(file, secret)?
        {
            return Err(not_private(path));
        }
    }
    Ok(())
}

/// 空指针或缺失的 DACL 允许所有人访问。对实际的 DACL，拒绝任何授予非所有者
/// 修改对象（含子项）或读取密钥的权限。
/// 遇到未知 ACE 类型时拒绝访问；不能因存在拒绝项而接受过宽的允许项。
#[cfg(windows)]
fn windows_private(file: &fs::File, secret: bool) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE, LocalFree},
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, IsValidAcl, IsValidSid, IsWellKnownSid,
            OWNER_SECURITY_INFORMATION, WinCreatorOwnerRightsSid,
        },
        Storage::FileSystem::{
            DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_EXECUTE, FILE_READ_DATA,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
        },
        System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
    };
    let mut owner = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: 文件句柄保持打开；返回的指针指向下方才释放的 `descriptor` 内部。
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let result = (|| {
        // SAFETY: 指针由安全 API 返回，且安全描述符尚未释放。
        if owner.is_null()
            || dacl.is_null()
            || unsafe { IsValidSid(owner) == 0 || IsValidAcl(dacl) == 0 }
            || !current_user_owns(owner)?
        {
            return Ok(false);
        }
        let mut forbidden = GENERIC_ALL
            | GENERIC_WRITE
            | DELETE
            | WRITE_DAC
            | WRITE_OWNER
            | FILE_WRITE_DATA
            | FILE_APPEND_DATA
            | FILE_WRITE_EA
            | FILE_WRITE_ATTRIBUTES
            | FILE_DELETE_CHILD;
        if secret {
            forbidden |= GENERIC_READ | GENERIC_EXECUTE | FILE_READ_DATA | FILE_EXECUTE;
        }
        // SAFETY: `dacl` 已在上方校验，且其所属的 `descriptor` 尚未释放。
        for index in 0..unsafe { (*dacl).AceCount } {
            let mut ace = std::ptr::null_mut();
            // SAFETY: 索引位于 ACL 范围内；`ace` 指向尚未释放的安全描述符内部。
            if unsafe { GetAce(dacl, u32::from(index), &raw mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: GetAce 返回的是已校验 ACL 中的 ACE。
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            match u32::from(header.AceType) {
                ACCESS_DENIED_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {}
                _ => return Ok(false),
            }
            // SAFETY: 普通允许项 ACE 使用此布局，其 SID 从 SidStart 开始。
            let allow = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            let sid = (&raw const allow.SidStart).cast_mut().cast();
            // SAFETY: SID 属于此已校验的 ACE；所有者 SID 在整个调用期间有效。
            let is_owner = unsafe {
                IsValidSid(sid) != 0
                    && (EqualSid(sid, owner) != 0
                        || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0)
            };
            if allow.Mask & forbidden != 0 && !is_owner {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    // SAFETY: `descriptor` 由 GetSecurityInfo 分配，且指向其内部的引用不会逃逸此调用。
    unsafe { LocalFree(descriptor) };
    result
}

#[cfg(windows)]
fn current_user_owns(owner: windows_sys::Win32::Security::PSID) -> io::Result<bool> {
    use windows_sys::Win32::Security::EqualSid;
    with_current_user_sid(|sid| {
        // SAFETY: 两个 SID 均来自尚未释放的安全描述符或令牌缓冲区。
        Ok(unsafe { EqualSid(owner, sid) } != 0)
    })
}

/// 创建和校验共用 TokenUser 查询，避免误用可能指向 Administrators 的 TokenOwner。
#[cfg(windows)]
fn with_current_user_sid<T>(
    use_sid: impl FnOnce(windows_sys::Win32::Security::PSID) -> io::Result<T>,
) -> io::Result<T> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token = std::ptr::null_mut();
    // SAFETY: 当前进程句柄有效，`token` 接收的句柄会在下方关闭。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        let mut len = 0;
        // SAFETY: 传入空缓冲区仅查询所需大小。
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &raw mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // 为 TOKEN_USER 及其后的 SID 提供按指针对齐的存储。
        let mut buffer = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        // SAFETY: 缓冲区至少有 `len` 字节，且在使用 SID 期间始终有效。
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                len,
                &raw mut len,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 令牌查询在此缓冲区中返回 TOKEN_USER 及紧随其后的 SID。
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        // SID 仅在回调期间使用，不得逃逸令牌缓冲区的生命周期。
        use_sid(user.User.Sid)
    })();
    // SAFETY: 此句柄由 OpenProcessToken 返回，且仅关闭一次。
    unsafe { CloseHandle(token) };
    result
}

/// What compiled code depends on besides its source: Boa's format and opcodes, Verve's
/// version, and this executable (path, size and modification time), so any rebuild starts a
/// cache afresh.
pub(crate) fn build_fingerprint() -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"verve build v1\0");
    hash.update(boa_engine::code_cache::fingerprint().to_le_bytes());
    hash.update(env!("CARGO_PKG_VERSION").as_bytes());
    hash.update([0]);
    if let Ok(exe) = std::env::current_exe() {
        hash.update(exe.to_string_lossy().as_bytes());
        hash.update([0]);
        if let Ok(metadata) = fs::metadata(&exe) {
            hash.update(metadata.len().to_le_bytes());
            if let Ok(modified) = metadata.modified()
                && let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                hash.update(since.as_nanos().to_le_bytes());
            }
        }
    }
    hash.finalize().into()
}

pub(crate) fn has_protection(context: &Context) -> bool {
    let s = crate::shared(context);
    let p = s.code_cache_protection.borrow();
    !p.roots.is_empty()
}

pub(crate) fn protects_resolved(context: &Context, resolved: &Path, subtree: bool) -> bool {
    let s = crate::shared(context);
    let p = s.code_cache_protection.borrow();
    !p.roots.is_empty() && p.protects(resolved, subtree)
}

/// Writes what the runtime's cache has to write: everything if `settled` (the process is
/// ending), or what has waited long enough for more modules to join it. Called after each
/// round of jobs, so a burst of loading is written once it settles.
pub(crate) fn flush(context: &mut Context, settled: bool) {
    let cache = crate::shared(context).code_cache.borrow().clone();
    if let Some(cache) = cache {
        cache.drain_deferred(context, settled);
        cache.write(settled);
    }
}

/// The cache a runtime keeps, shared with the module loader.
pub(crate) type Shared = Option<Rc<CodeCache>>;

/// Writes what the runtime's cache has to write now, whether or not its loading has settled.
pub(crate) fn flush_now(context: &mut Context) {
    flush(context, true);
}

#[cfg(test)]
mod tests;
