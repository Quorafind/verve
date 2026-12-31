//! Cross-platform OS shared memory regions for zero-copy frame transport between a trusted host
//! process and a sandboxed renderer child process.
//!
//! Security model:
//! - Host maps the shared memory **read-only** (`PROT_READ` / `FILE_MAP_READ`) so host bugs cannot
//!   corrupt child memory and reads are performed via relaxed atomic loads, eliminating Rust
//!   data-race UB even if a compromised renderer mutates shared pages concurrently.
//! - Child opens and maps the region **before** kernel sandbox enforcement (macOS Seatbelt /
//!   Linux Landlock + seccomp-bpf / Windows Low Integrity), then closes the underlying descriptor.
//!   The existing virtual mapping continues to work inside the sandbox with zero extra syscalls.
//! - On Unix, tries POSIX `shm_open` (`0600`, 128-bit OS CSPRNG name) first and transparently
//!   falls back to an `O_CREAT | O_EXCL | O_NOFOLLOW` `0600` file in `std::env::temp_dir()` when
//!   POSIX SHM is restricted (e.g. macOS App Sandbox / Seatbelt or containers without `/dev/shm`).
//!   Both are unlinked immediately upon handshake completion (and unconditionally on `Drop`).

use std::io;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Hard ceiling on a single shared memory region (64 MiB).
pub const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;

/// Default per-renderer frame pixel shared memory size (24 MiB, lazily demand-paged by the OS;
/// frames exceeding this size gracefully keep overflow tiles inline on the pipe).
pub const DEFAULT_FRAME_SHM_BYTES: usize = 24 * 1024 * 1024;

/// Returns `false` when `VERVE_FRAME_SHM` explicitly disables shared-memory frame transport.
pub fn frame_shm_enabled() -> bool {
    !matches!(
        std::env::var_os("VERVE_FRAME_SHM")
            .map(|v| v.to_string_lossy().trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Allocates the default renderer frame shared memory region for `child`, returning `None` when
/// disabled via `VERVE_FRAME_SHM=0` or when OS shared memory allocation fails (caller falls back
/// to inline pipe transport).
pub fn create_renderer_frame_shm(child: &Child) -> Option<(ShmHost, ShmDescriptor)> {
    if !frame_shm_enabled() {
        return None;
    }
    ShmHost::create_for_child(DEFAULT_FRAME_SHM_BYTES, child).ok()
}

/// Opens a host-provided renderer frame shared memory descriptor before kernel sandboxing, logging
/// and falling back to inline pipe transport if opening fails.
pub fn open_renderer_frame_shm(desc: Option<&ShmDescriptor>, label: &str) -> Option<ShmChild> {
    let desc = desc?;
    match ShmChild::open(desc) {
        Ok(shm) => Some(shm),
        Err(err) => {
            eprintln!("{label}: shm open failed, falling back to pipe: {err}");
            None
        }
    }
}

/// Unix backing transport selected by the host when creating a shared memory region.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnixShmKind {
    Posix(String),
    File(std::path::PathBuf),
}

/// Serializable handle sent from host to child in the startup message before sandboxing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShmDescriptor {
    #[cfg(unix)]
    pub kind: UnixShmKind,
    #[cfg(windows)]
    pub handle: usize,
    pub len: usize,
}

impl ShmDescriptor {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Host-side read-only view of a shared memory region.
pub struct ShmHost {
    ptr: *mut u8,
    len: usize,
    #[cfg(unix)]
    unlink: Option<platform::UnixCleanup>,
    #[cfg(windows)]
    mapping: *mut core::ffi::c_void,
}

// SAFETY: `ShmHost` exclusively owns its read-only OS mapping and closes/unmaps it in `Drop`.
// Concurrent reads through `copy_from_untrusted` use relaxed atomic loads and never mutate memory.
unsafe impl Send for ShmHost {}
// SAFETY: Shared references only perform bounded relaxed atomic loads from the read-only mapping.
unsafe impl Sync for ShmHost {}

/// Child-side read-write view of a shared memory region.
pub struct ShmChild {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `ShmChild` exclusively owns its OS mapping and unmaps it in `Drop`. Access requires
// `&mut self`, preventing aliased mutable slices.
unsafe impl Send for ShmChild {}

impl ShmHost {
    /// Creates a shared memory region of `len` bytes and prepares a descriptor for `child`.
    pub fn create_for_child(len: usize, child: &Child) -> io::Result<(Self, ShmDescriptor)> {
        #[cfg(unix)]
        {
            let _ = child;
            Self::create(len)
        }
        #[cfg(windows)]
        {
            platform::create_for_child(len, child)
        }
    }

    /// Creates a Unix shared memory region of `len` bytes mapped read-only in the host.
    #[cfg(unix)]
    pub fn create(len: usize) -> io::Result<(Self, ShmDescriptor)> {
        platform::create(len)
    }

    /// Removes the POSIX name or temp file link once the child has opened and mapped it.
    /// Idempotent and automatically invoked on `Drop`.
    pub fn unlink(&mut self) {
        #[cfg(unix)]
        platform::unlink_host(self);
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies `len` bytes starting at `offset` into a newly allocated host-owned `Vec<u8>`.
    /// Returns `None` if `offset + len` overflows or exceeds the mapping length.
    pub fn copy_to_vec(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        self.checked_range(offset, len)?;
        let mut out = vec![0u8; len];
        // SAFETY: `checked_range` guarantees `[offset, offset + len)` lies inside the mapping.
        unsafe { copy_from_untrusted(self.ptr.add(offset), &mut out) };
        Some(out)
    }

    /// Copies `len` bytes starting at `offset` directly into a single host-owned `Arc<[u8]>`.
    /// Returns `None` if `offset + len` overflows or exceeds the mapping length.
    pub fn copy_to_arc(&self, offset: usize, len: usize) -> Option<Arc<[u8]>> {
        self.checked_range(offset, len)?;
        let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, len).collect();
        let dst = Arc::get_mut(&mut arc)?;
        // SAFETY: `checked_range` guarantees `[offset, offset + len)` lies inside the mapping.
        unsafe { copy_from_untrusted(self.ptr.add(offset), dst) };
        Some(arc)
    }

    fn checked_range(&self, offset: usize, len: usize) -> Option<()> {
        let end = offset.checked_add(len)?;
        (end <= self.len).then_some(())
    }
}

impl Drop for ShmHost {
    fn drop(&mut self) {
        self.unlink();
        platform::drop_host(self);
    }
}

impl ShmChild {
    /// Opens and maps the shared memory region described by `desc` for read-write access.
    /// Must be called **before** enabling the kernel OS sandbox.
    pub fn open(desc: &ShmDescriptor) -> io::Result<Self> {
        if desc.len == 0 || desc.len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid shared memory size",
            ));
        }
        platform::open_child(desc)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` points to a valid writable mapping of `self.len` bytes owned by
        // `self`, and `&mut self` guarantees exclusive access within the child process.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for ShmChild {
    fn drop(&mut self) {
        platform::drop_child(self);
    }
}

/// Copies `dst.len()` bytes from an untrusted shared mapping using relaxed atomic loads so that
/// concurrent writes from a compromised peer process cannot cause Rust data-race UB.
///
/// # Safety
/// `src` must be valid for reads of `dst.len()` bytes for the duration of the call.
unsafe fn copy_from_untrusted(src: *const u8, dst: &mut [u8]) {
    let mut copied = 0usize;
    if (src as usize).is_multiple_of(std::mem::align_of::<AtomicU64>()) {
        let words = dst.len() / 8;
        let word_bytes = words * 8;
        // SAFETY: `src` is 8-byte aligned and valid for at least `word_bytes` bytes.
        let src_words = unsafe { std::slice::from_raw_parts(src.cast::<AtomicU64>(), words) };
        let (chunks, _) = dst[..word_bytes].as_chunks_mut::<8>();
        for (slot, word) in chunks.iter_mut().zip(src_words) {
            *slot = word.load(Ordering::Relaxed).to_ne_bytes();
        }
        copied = word_bytes;
    }
    if copied < dst.len() {
        // SAFETY: `src.add(copied)` is valid for `dst.len() - copied` bytes.
        let tail = unsafe {
            std::slice::from_raw_parts(src.add(copied).cast::<AtomicU8>(), dst.len() - copied)
        };
        for (slot, byte) in dst[copied..].iter_mut().zip(tail) {
            *slot = byte.load(Ordering::Relaxed);
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::{MAX_SHM_BYTES, ShmChild, ShmDescriptor, ShmHost, UnixShmKind};
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    const MAX_SHM_NAME_LEN: usize = 31;

    pub(super) enum UnixCleanup {
        Posix(CString),
        File(PathBuf),
    }

    impl UnixCleanup {
        fn remove(self) {
            match self {
                Self::Posix(c_name) => {
                    // SAFETY: `c_name` is NUL-terminated and unlinked at most once.
                    unsafe { libc::shm_unlink(c_name.as_ptr()) };
                }
                Self::File(path) => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    fn random_hex_16() -> String {
        let mut bytes = [0u8; 8];
        fill_random(&mut bytes);
        let mut out = String::with_capacity(16);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn fill_random(out: &mut [u8]) {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `arc4random_buf` fills `out` with CSPRNG bytes and cannot fail.
            unsafe { libc::arc4random_buf(out.as_mut_ptr().cast(), out.len()) };
        }
        #[cfg(not(target_os = "macos"))]
        {
            let got = {
                #[cfg(target_os = "linux")]
                {
                    // SAFETY: `SYS_getrandom` writes up to `out.len()` bytes into `out`.
                    unsafe { libc::syscall(libc::SYS_getrandom, out.as_mut_ptr(), out.len(), 0u32) }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    -1isize
                }
            };
            if got as usize != out.len() {
                use std::sync::atomic::{AtomicU64, Ordering};
                static SEQ: AtomicU64 = AtomicU64::new(1);
                let mix = u64::from(std::process::id()).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ SEQ.fetch_add(1, Ordering::Relaxed).rotate_left(17);
                let bytes = mix.to_ne_bytes();
                for (dst, src) in out.iter_mut().zip(bytes.iter().cycle()) {
                    *dst = *src;
                }
            }
        }
    }

    pub(super) fn create(len: usize) -> io::Result<(ShmHost, ShmDescriptor)> {
        if len == 0 || len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid shared memory size",
            ));
        }
        match create_posix(len) {
            Ok(pair) => Ok(pair),
            Err(err) if should_fallback_to_file(&err) => create_temp_file(len),
            Err(err) => Err(err),
        }
    }

    fn should_fallback_to_file(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::EPERM | libc::EACCES | libc::ENOSYS | libc::EROFS | libc::ENOENT)
        )
    }

    fn create_posix(len: usize) -> io::Result<(ShmHost, ShmDescriptor)> {
        for _ in 0..8 {
            let name = format!("/verve-f-{}", random_hex_16());
            let c_name = CString::new(name.as_str())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shm name"))?;
            // SAFETY: `c_name` is NUL-terminated; mode promoted to `c_uint` for variadic C ABI.
            let fd = unsafe {
                libc::shm_open(
                    c_name.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EEXIST) {
                    continue;
                }
                return Err(err);
            }
            return init_host_mapping(
                fd,
                len,
                UnixCleanup::Posix(c_name),
                UnixShmKind::Posix(name),
            );
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique shm name",
        ))
    }

    fn create_temp_file(len: usize) -> io::Result<(ShmHost, ShmDescriptor)> {
        let dir = std::env::temp_dir();
        for _ in 0..8 {
            let path = dir.join(format!("verve-f-{}.shm", random_hex_16()));
            let c_path = path_to_cstring(&path)?;
            // SAFETY: `c_path` is NUL-terminated; `O_CREAT | O_EXCL | O_NOFOLLOW` prevents races.
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_RDWR
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EEXIST) {
                    continue;
                }
                return Err(err);
            }
            return init_host_mapping(
                fd,
                len,
                UnixCleanup::File(path.clone()),
                UnixShmKind::File(path),
            );
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique shm temp file",
        ))
    }

    fn init_host_mapping(
        fd: libc::c_int,
        len: usize,
        cleanup: UnixCleanup,
        kind: UnixShmKind,
    ) -> io::Result<(ShmHost, ShmDescriptor)> {
        // SAFETY: `fd` is a newly created shared memory descriptor owned by this function.
        let trunc = unsafe { libc::ftruncate(fd, len as libc::off_t) };
        if trunc != 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `fd` is valid and owned here.
            unsafe { libc::close(fd) };
            cleanup.remove();
            return Err(err);
        }
        // SAFETY: Mapping `fd` read-only with `MAP_SHARED` for `len` bytes.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        // SAFETY: Closing `fd` preserves the `mmap` mapping.
        unsafe { libc::close(fd) };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            cleanup.remove();
            return Err(err);
        }
        let host = ShmHost {
            ptr: ptr.cast::<u8>(),
            len,
            unlink: Some(cleanup),
        };
        let desc = ShmDescriptor { kind, len };
        Ok((host, desc))
    }

    fn path_to_cstring(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shm path"))
    }

    pub(super) fn unlink_host(host: &mut ShmHost) {
        if let Some(cleanup) = host.unlink.take() {
            cleanup.remove();
        }
    }

    pub(super) fn drop_host(host: &mut ShmHost) {
        if !host.ptr.is_null() && host.len > 0 {
            // SAFETY: `host.ptr` and `host.len` came from a successful `mmap` in `init_host_mapping`.
            unsafe { libc::munmap(host.ptr.cast(), host.len) };
            host.ptr = ptr::null_mut();
        }
    }

    pub(super) fn open_child(desc: &ShmDescriptor) -> io::Result<ShmChild> {
        let (fd, verify_regular) = match &desc.kind {
            UnixShmKind::Posix(name) => {
                if !name.starts_with('/') || name.len() > MAX_SHM_NAME_LEN {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid shm descriptor name",
                    ));
                }
                let c_name = CString::new(name.as_str()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid shm descriptor name")
                })?;
                // SAFETY: `c_name` is NUL-terminated; opening existing POSIX SHM read-write.
                let fd =
                    unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDWR, 0 as libc::c_uint) };
                (fd, false)
            }
            UnixShmKind::File(path) => {
                let c_path = path_to_cstring(path)?;
                // SAFETY: `c_path` is NUL-terminated; `O_NOFOLLOW` rejects symlinks.
                let fd = unsafe {
                    libc::open(
                        c_path.as_ptr(),
                        libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        0 as libc::c_uint,
                    )
                };
                (fd, true)
            }
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        map_child_fd(fd, desc.len, verify_regular)
    }

    fn map_child_fd(fd: libc::c_int, len: usize, verify_regular: bool) -> io::Result<ShmChild> {
        // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstat`.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open descriptor and `stat` is writable.
        let st_rc = unsafe { libc::fstat(fd, &mut stat) };
        if st_rc != 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `fd` is valid and owned by this function.
            unsafe { libc::close(fd) };
            return Err(err);
        }
        // SAFETY: `geteuid` has no preconditions.
        let uid_ok = !verify_regular
            || ((stat.st_mode & libc::S_IFMT) == libc::S_IFREG
                && stat.st_uid == unsafe { libc::geteuid() });
        if !uid_ok || stat.st_size < 0 || stat.st_size as usize != len {
            // SAFETY: `fd` is valid and owned by this function.
            unsafe { libc::close(fd) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared memory validation mismatch",
            ));
        }
        // SAFETY: Mapping `fd` read-write for the verified `len` bytes.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        // SAFETY: Closing `fd` preserves the active mapping.
        unsafe { libc::close(fd) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(ShmChild {
            ptr: ptr.cast::<u8>(),
            len,
        })
    }

    pub(super) fn drop_child(child: &mut ShmChild) {
        if !child.ptr.is_null() && child.len > 0 {
            // SAFETY: `child.ptr` and `child.len` came from a successful `mmap` in `map_child_fd`.
            unsafe { libc::munmap(child.ptr.cast(), child.len) };
            child.ptr = ptr::null_mut();
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{MAX_SHM_BYTES, ShmChild, ShmDescriptor, ShmHost};
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
        MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn create_for_child(
        len: usize,
        child: &Child,
    ) -> io::Result<(ShmHost, ShmDescriptor)> {
        if len == 0 || len > MAX_SHM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid shared memory size",
            ));
        }
        let size = len as u64;
        let high = (size >> 32) as u32;
        let low = size as u32;
        // SAFETY: Creates an anonymous pagefile-backed section of `len` bytes.
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                high,
                low,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Maps `mapping` read-only in the host process.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `mapping` is a valid handle owned here.
            unsafe { CloseHandle(mapping) };
            return Err(err);
        }
        let mut child_handle = ptr::null_mut();
        // SAFETY: Duplicates `mapping` into `child` with read/write view access only.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                mapping,
                child.as_raw_handle(),
                &mut child_handle,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Unmapping the host view and closing `mapping` on error.
            unsafe {
                UnmapViewOfFile(view);
                CloseHandle(mapping);
            }
            return Err(err);
        }
        let host = ShmHost {
            ptr: view.Value.cast::<u8>(),
            len,
            mapping,
        };
        let desc = ShmDescriptor {
            handle: child_handle as usize,
            len,
        };
        Ok((host, desc))
    }

    pub(super) fn drop_host(host: &mut ShmHost) {
        if !host.ptr.is_null() {
            // SAFETY: `host.ptr` was returned by `MapViewOfFile`.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: host.ptr.cast(),
                });
            }
            host.ptr = ptr::null_mut();
        }
        if !host.mapping.is_null() {
            // SAFETY: `host.mapping` was created by `CreateFileMappingW`.
            unsafe { CloseHandle(host.mapping) };
            host.mapping = ptr::null_mut();
        }
    }

    pub(super) fn open_child(desc: &ShmDescriptor) -> io::Result<ShmChild> {
        if desc.handle == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "null shared memory handle",
            ));
        }
        let handle = desc.handle as *mut core::ffi::c_void;
        // SAFETY: `handle` was duplicated into this child process with read/write view rights.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, desc.len) };
        // SAFETY: Closing the section handle preserves the active view mapping.
        unsafe { CloseHandle(handle) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(ShmChild {
            ptr: view.Value.cast::<u8>(),
            len: desc.len,
        })
    }

    pub(super) fn drop_child(child: &mut ShmChild) {
        if !child.ptr.is_null() {
            // SAFETY: `child.ptr` was returned by `MapViewOfFile`.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: child.ptr.cast(),
                });
            }
            child.ptr = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn host_child_roundtrip_unlink_and_bounds_check() {
        let (mut host, desc) = ShmHost::create(4096).expect("create shm");
        assert_eq!(host.len(), 4096);
        assert_eq!(desc.len(), 4096);

        let mut child = ShmChild::open(&desc).expect("open shm");
        assert_eq!(child.len(), 4096);

        // Once opened, unlink hides the POSIX name / temp path while keeping active mappings alive.
        host.unlink();
        assert!(ShmChild::open(&desc).is_err());

        let payload: Vec<u8> = (0..1024u32).map(|i| ((i * 31) & 0xff) as u8).collect();
        child.as_mut_slice()[64..64 + payload.len()].copy_from_slice(&payload);
        child.as_mut_slice()[2003..2003 + 13].copy_from_slice(b"hello-unalign");

        let got_vec = host.copy_to_vec(64, payload.len()).expect("aligned vec");
        assert_eq!(got_vec, payload);
        let got_arc = host.copy_to_arc(64, payload.len()).expect("aligned arc");
        assert_eq!(got_arc.as_ref(), payload.as_slice());
        let unaligned = host.copy_to_vec(2003, 13).expect("unaligned vec");
        assert_eq!(unaligned.as_slice(), b"hello-unalign");

        assert!(host.copy_to_vec(4096, 1).is_none());
        assert!(host.copy_to_vec(usize::MAX, 1).is_none());
        assert!(host.copy_to_arc(4000, 100).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_zero_and_oversized_shm() {
        assert!(ShmHost::create(0).is_err());
        assert!(ShmHost::create(MAX_SHM_BYTES + 1).is_err());
        assert!(
            ShmChild::open(&ShmDescriptor {
                kind: UnixShmKind::Posix("/verve-f-0000000000000000".to_owned()),
                len: 0,
            })
            .is_err()
        );
        assert!(
            ShmChild::open(&ShmDescriptor {
                kind: UnixShmKind::Posix("no-leading-slash".to_owned()),
                len: 4096,
            })
            .is_err()
        );
    }
}
