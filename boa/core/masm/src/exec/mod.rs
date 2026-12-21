//! W^X executable code memory management, budget accounting, and unwind registration.
//!
//! This is the only module in `boa_masm` permitted to contain `unsafe` code. Every region
//! is mapped read-write, populated once, transitioned to read-execute (W^X), and unmapped
//! on drop. On Windows x86-64, an optional [`UnwindSpec`] embeds `UNWIND_INFO` and
//! `RUNTIME_FUNCTION` metadata and registers it via `RtlAddFunctionTable`.

mod unwind;

#[cfg(test)]
mod tests;

use core::fmt;
use std::cell::Cell;
use std::error::Error;
use std::rc::Rc;

pub use unwind::{UnwindSpec, aarch64_fixed_prologue_size, fixed_prologue_size};

/// Byte ceilings enforced by [`LiveCode`] across executable code mappings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodeLimits {
    /// Maximum page-rounded bytes that may remain mapped simultaneously.
    pub max_live_bytes: usize,
    /// Maximum cumulative page-rounded bytes that may be mapped over the tracker's lifetime.
    pub max_total_bytes: usize,
}

impl CodeLimits {
    /// Unrestricted budget allowing arbitrary live and cumulative mapped bytes.
    pub(crate) const UNLIMITED: Self = Self {
        max_live_bytes: usize::MAX,
        max_total_bytes: usize::MAX,
    };
}

impl Default for CodeLimits {
    fn default() -> Self {
        Self::UNLIMITED
    }
}

/// Per-context executable code memory accounting and ceiling enforcement.
#[derive(Debug)]
pub struct LiveCode {
    limits: Cell<CodeLimits>,
    live_bytes: Cell<usize>,
    total_bytes: Cell<usize>,
    regions: Cell<usize>,
}

impl Default for LiveCode {
    fn default() -> Self {
        Self::unlimited()
    }
}

impl LiveCode {
    /// Creates a new tracker enforcing `limits`.
    #[must_use]
    pub const fn new(limits: CodeLimits) -> Self {
        Self {
            limits: Cell::new(limits),
            live_bytes: Cell::new(0),
            total_bytes: Cell::new(0),
            regions: Cell::new(0),
        }
    }

    /// Updates the live and cumulative mapped-byte ceilings enforced on subsequent allocations.
    pub fn set_limits(&self, limits: CodeLimits) {
        self.limits.set(limits);
    }

    /// Creates a new tracker with no memory ceilings ([`CodeLimits::UNLIMITED`]).
    #[must_use]
    pub const fn unlimited() -> Self {
        Self::new(CodeLimits::UNLIMITED)
    }

    /// Returns the currently mapped page-rounded bytes across all live [`ExecRegion`]s.
    #[must_use]
    pub fn live_bytes(&self) -> usize {
        self.live_bytes.get()
    }

    /// Returns the cumulative page-rounded bytes mapped since this tracker was created.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes.get()
    }

    /// Returns the number of currently active [`ExecRegion`] instances.
    #[must_use]
    pub fn regions(&self) -> usize {
        self.regions.get()
    }

    fn can_commit(&self, mapped_bytes: usize) -> bool {
        let limits = self.limits.get();
        let Some(next_live) = self.live_bytes.get().checked_add(mapped_bytes) else {
            return false;
        };
        let Some(next_total) = self.total_bytes.get().checked_add(mapped_bytes) else {
            return false;
        };
        next_live <= limits.max_live_bytes && next_total <= limits.max_total_bytes
    }

    fn record_alloc(&self, mapped_bytes: usize) {
        self.live_bytes.set(self.live_bytes.get() + mapped_bytes);
        self.total_bytes.set(self.total_bytes.get() + mapped_bytes);
        self.regions.set(self.regions.get() + 1);
    }

    fn record_free(&self, mapped_bytes: usize) {
        self.live_bytes
            .set(self.live_bytes.get().saturating_sub(mapped_bytes));
        self.regions.set(self.regions.get().saturating_sub(1));
    }
}

/// Errors produced when allocating, protecting, or registering an [`ExecRegion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    /// The input machine-code buffer was empty.
    EmptyCode,
    /// Mapping the region would exceed [`CodeLimits::max_live_bytes`] or [`CodeLimits::max_total_bytes`].
    LimitExceeded,
    /// The host OS rejected page allocation, RX protection, or icache invalidation.
    MapFailed(String),
    /// Unwind descriptor validation or platform unwind-table registration failed.
    UnwindRegisterFailed,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCode => f.write_str("cannot map empty machine-code buffer"),
            Self::LimitExceeded => f.write_str("executable code memory limit exceeded"),
            Self::MapFailed(msg) => write!(f, "executable memory mapping failed: {msg}"),
            Self::UnwindRegisterFailed => f.write_str("failed to register platform unwind table"),
        }
    }
}

impl Error for ExecError {}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_MAP: Cell<bool> = const { Cell::new(false) };
}

/// Test hook forcing the next [`ExecRegion::new`] call on this thread to return [`ExecError::MapFailed`].
#[cfg(test)]
pub fn fail_next_map_for_test(fail: bool) {
    FAIL_NEXT_MAP.with(|flag| flag.set(fail));
}

enum Pages {
    Region(region::Allocation),
    #[cfg(target_os = "macos")]
    MapJit(macos::JitPages),
}

// SAFETY: `Pages` owns an immutable read-execute memory mapping after construction; concurrent
// read/execute access across threads has no mutable aliasing or thread affinity.
unsafe impl Send for Pages {}
// SAFETY: See `Send` impl above; `Pages` exposes no interior mutability.
unsafe impl Sync for Pages {}

impl Pages {
    fn as_ptr(&self) -> *const u8 {
        match self {
            Self::Region(allocation) => allocation.as_ptr::<u8>(),
            #[cfg(target_os = "macos")]
            Self::MapJit(pages) => pages.ptr.cast_const(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Region(allocation) => allocation.len(),
            #[cfg(target_os = "macos")]
            Self::MapJit(pages) => pages.len,
        }
    }
}

/// Process-shared read-execute machine-code mapping without per-context [`LiveCode`] tracking.
///
/// Intended for read-only trampolines stored in a process-wide [`std::sync::OnceLock`].
pub struct StaticExecRegion {
    pages: Pages,
    code_len: usize,
}

impl fmt::Debug for StaticExecRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticExecRegion")
            .field("ptr", &self.pages.as_ptr())
            .field("code_len", &self.code_len)
            .field("mapped_len", &self.pages.len())
            .finish_non_exhaustive()
    }
}

impl StaticExecRegion {
    /// Copies `code` into fresh W^X read-execute pages and flushes the instruction cache.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] if `code` is empty or OS mapping/protection/icache sync fails.
    pub fn new(code: &[u8]) -> Result<Self, ExecError> {
        if code.is_empty() {
            return Err(ExecError::EmptyCode);
        }

        #[cfg(test)]
        if FAIL_NEXT_MAP.with(|flag| flag.replace(false)) {
            return Err(ExecError::MapFailed(
                "executable memory refused (test)".into(),
            ));
        }

        let pages = map_executable_pages(code)?;
        flush_icache(&pages, code.len())?;
        Ok(Self {
            pages,
            code_len: code.len(),
        })
    }

    /// Returns a pointer to the first byte of executable machine code.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.pages.as_ptr()
    }

    /// Returns the exact byte length of the machine code copied into this region.
    #[inline]
    #[must_use]
    pub const fn code_len(&self) -> usize {
        self.code_len
    }

    /// Returns the OS page-rounded byte length of the underlying mapping.
    #[inline]
    #[must_use]
    pub fn mapped_len(&self) -> usize {
        self.pages.len()
    }
}

/// Owned read-execute machine-code mapping tracked by [`LiveCode`].
pub struct ExecRegion {
    pages: Pages,
    code_len: usize,
    live: Rc<LiveCode>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    unwind: Option<unwind::UnwindRegistration>,
}

impl fmt::Debug for ExecRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecRegion")
            .field("ptr", &self.pages.as_ptr())
            .field("code_len", &self.code_len)
            .field("mapped_len", &self.pages.len())
            .field("has_unwind", &self.has_unwind())
            .finish_non_exhaustive()
    }
}

impl ExecRegion {
    /// Copies `code` into fresh W^X read-execute pages, tracks them in `live`, and optionally
    /// registers platform unwind metadata described by `unwind`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] if `code` is empty, `live.limits()` would be exceeded, OS mapping
    /// fails, or `unwind` validation/registration fails.
    pub fn new(
        code: &[u8],
        live: &Rc<LiveCode>,
        unwind: Option<UnwindSpec>,
    ) -> Result<Self, ExecError> {
        if code.is_empty() {
            return Err(ExecError::EmptyCode);
        }
        let (owned_image, rt_fn_offset) = prepare_image(code, unwind)?;
        let image = owned_image.as_deref().unwrap_or(code);
        let estimated = image
            .len()
            .checked_next_multiple_of(region::page::size())
            .ok_or(ExecError::LimitExceeded)?;
        if !live.can_commit(estimated) {
            return Err(ExecError::LimitExceeded);
        }

        #[cfg(test)]
        if FAIL_NEXT_MAP.with(|flag| flag.replace(false)) {
            return Err(ExecError::MapFailed(
                "executable memory refused (test)".into(),
            ));
        }

        let pages = map_executable_pages(image)?;
        flush_icache(&pages, code.len())?;
        let mapped_len = pages.len();
        if !live.can_commit(mapped_len) {
            return Err(ExecError::LimitExceeded);
        }

        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        let unwind_reg = match rt_fn_offset {
            Some(off) => Some(unwind::UnwindRegistration::register(
                pages.as_ptr(),
                mapped_len,
                off,
            )?),
            None => None,
        };
        #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
        let _ = rt_fn_offset;

        live.record_alloc(mapped_len);
        Ok(Self {
            pages,
            code_len: code.len(),
            live: Rc::clone(live),
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            unwind: unwind_reg,
        })
    }

    /// Returns a pointer to the first byte of executable machine code.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.pages.as_ptr()
    }

    /// Returns the exact byte length of the machine code copied into this region.
    #[must_use]
    pub const fn code_len(&self) -> usize {
        self.code_len
    }

    /// Returns `true` if platform unwind metadata is currently registered for this region.
    #[must_use]
    pub const fn has_unwind(&self) -> bool {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            self.unwind.is_some()
        }
        #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
        {
            false
        }
    }
}

impl Drop for ExecRegion {
    fn drop(&mut self) {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if let Some(reg) = self.unwind.take() {
            reg.unregister();
        }
        self.live.record_free(self.pages.len());
    }
}

fn prepare_image(
    code: &[u8],
    unwind: Option<UnwindSpec>,
) -> Result<(Option<Vec<u8>>, Option<usize>), ExecError> {
    let Some(spec) = unwind else {
        return Ok((None, None));
    };
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        let (image, rt_fn_offset) = unwind::build_unwind_image(code, spec)?;
        Ok((Some(image), Some(rt_fn_offset)))
    }
    #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
    {
        let _ = code;
        spec.validate()?;
        Ok((None, None))
    }
}

fn map_executable_pages(image: &[u8]) -> Result<Pages, ExecError> {
    #[cfg(target_os = "macos")]
    if let Ok(pages) = macos::JitPages::new(image) {
        return Ok(Pages::MapJit(pages));
    }
    Ok(Pages::Region(region_pages(image)?))
}

fn region_pages(image: &[u8]) -> Result<region::Allocation, ExecError> {
    let mut allocation = region::alloc(image.len(), region::Protection::READ_WRITE)
        .map_err(|err| ExecError::MapFailed(format!("cannot allocate code pages: {err}")))?;
    let ptr = allocation.as_mut_ptr::<u8>();

    // SAFETY: `allocation` is uniquely owned, read-write, and at least `image.len()` bytes long.
    unsafe {
        std::ptr::copy_nonoverlapping(image.as_ptr(), ptr, image.len());
    }
    // SAFETY: `ptr..ptr + allocation.len()` is the exact uniquely owned mapping allocated above;
    // transitioning from RW to RX enforces W^X before returning an executable pointer.
    unsafe {
        region::protect(
            ptr.cast_const(),
            allocation.len(),
            region::Protection::READ_EXECUTE,
        )
    }
    .map_err(|err| ExecError::MapFailed(format!("cannot protect code pages RX: {err}")))?;
    Ok(allocation)
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::unnecessary_wraps)]
fn flush_icache(_pages: &Pages, _code_len: usize) -> Result<(), ExecError> {
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
fn flush_icache(pages: &Pages, code_len: usize) -> Result<(), ExecError> {
    // SAFETY: `pages.as_ptr()..pages.as_ptr() + code_len` is the freshly written code range.
    unsafe { wasmtime_internal_jit_icache_coherence::clear_cache(pages.as_ptr().cast(), code_len) }
        .map_err(|err| ExecError::MapFailed(format!("cannot clear instruction cache: {err}")))?;
    wasmtime_internal_jit_icache_coherence::pipeline_flush_mt()
        .map_err(|err| ExecError::MapFailed(format!("cannot flush instruction pipeline: {err}")))?;
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ptr;

    pub(super) struct JitPages {
        pub(super) ptr: *mut u8,
        pub(super) len: usize,
    }

    impl JitPages {
        pub(super) fn new(image: &[u8]) -> Result<Self, String> {
            // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory safety preconditions.
            let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                .ok()
                .filter(|p| p.is_power_of_two())
                .ok_or("unavailable page size")?;
            let len = image
                .len()
                .checked_next_multiple_of(page)
                .ok_or("image size overflow")?;
            let prot = if cfg!(target_arch = "aarch64") {
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC
            } else {
                libc::PROT_READ | libc::PROT_WRITE
            };
            // SAFETY: anonymous private `MAP_JIT` mapping of `len` bytes chosen by the kernel.
            let mapped = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                    -1,
                    0,
                )
            };
            if mapped == libc::MAP_FAILED {
                return Err(format!(
                    "MAP_JIT refused: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let pages = Self {
                ptr: mapped.cast(),
                len,
            };
            pages.write(image)?;
            Ok(pages)
        }

        #[cfg(target_arch = "aarch64")]
        #[allow(clippy::unnecessary_wraps)]
        fn write(&self, image: &[u8]) -> Result<(), String> {
            // SAFETY: enables per-thread `MAP_JIT` writes solely during copy on this thread.
            unsafe { libc::pthread_jit_write_protect_np(0) };
            // SAFETY: `self.ptr` is uniquely owned, writable on this thread, and `len >= image.len()`.
            unsafe { ptr::copy_nonoverlapping(image.as_ptr(), self.ptr, image.len()) };
            // SAFETY: restores execute-only protection before returning the mapping.
            unsafe { libc::pthread_jit_write_protect_np(1) };
            Ok(())
        }

        #[cfg(not(target_arch = "aarch64"))]
        fn write(&self, image: &[u8]) -> Result<(), String> {
            // SAFETY: `self.ptr` is newly mapped read-write and `self.len >= image.len()`.
            unsafe { ptr::copy_nonoverlapping(image.as_ptr(), self.ptr, image.len()) };
            // SAFETY: transitions the uniquely owned mapping to RX (W^X).
            let rc = unsafe {
                libc::mprotect(self.ptr.cast(), self.len, libc::PROT_READ | libc::PROT_EXEC)
            };
            if rc != 0 {
                return Err(format!(
                    "mprotect RX failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    impl Drop for JitPages {
        fn drop(&mut self) {
            // SAFETY: `self.ptr..self.ptr + self.len` is the exact mapping owned by `self`.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}
