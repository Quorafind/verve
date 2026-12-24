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
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::rc::Rc;

pub use unwind::{UnwindSpec, aarch64_fixed_prologue_size, fixed_prologue_size};

/// Default executable slab size (64 KB, matching Windows virtual allocation granularity and an
/// integer multiple of both 4 KB and 16 KB OS pages).
const SLAB_DEFAULT_BYTES: usize = 64 * 1024;
/// Allocations larger than this threshold get a dedicated mapping to avoid leaving large holes
/// inside shared slabs and to return their memory promptly when collected.
const SLAB_MAX_ALLOC_BYTES: usize = 32 * 1024;
/// Alignment for individual function entries packed inside a shared [`CodeSlab`].
const CODE_ENTRY_ALIGN: usize = 16;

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

/// Per-context executable code memory accounting, ceiling enforcement, and slab pooling.
pub struct LiveCode {
    limits: Cell<CodeLimits>,
    live_bytes: Cell<usize>,
    total_bytes: Cell<usize>,
    regions: Cell<usize>,
    /// Active bump-allocated W^X slab shared by small/medium functions in this context.
    current_slab: RefCell<Option<Rc<CodeSlab>>>,
}

impl fmt::Debug for LiveCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveCode")
            .field("limits", &self.limits.get())
            .field("live_bytes", &self.live_bytes.get())
            .field("total_bytes", &self.total_bytes.get())
            .field("regions", &self.regions.get())
            .finish_non_exhaustive()
    }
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
            current_slab: RefCell::new(None),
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

    fn remaining_budget(&self) -> usize {
        let limits = self.limits.get();
        let rem_live = limits.max_live_bytes.saturating_sub(self.live_bytes.get());
        let rem_total = limits
            .max_total_bytes
            .saturating_sub(self.total_bytes.get());
        rem_live.min(rem_total)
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

    fn record_bytes_alloc(&self, mapped_bytes: usize) {
        self.live_bytes.set(self.live_bytes.get() + mapped_bytes);
        self.total_bytes.set(self.total_bytes.get() + mapped_bytes);
    }

    fn record_bytes_free(&self, mapped_bytes: usize) {
        self.live_bytes
            .set(self.live_bytes.get().saturating_sub(mapped_bytes));
    }

    fn record_region_alloc(&self) {
        self.regions.set(self.regions.get() + 1);
    }

    fn record_region_free(&self) {
        self.regions.set(self.regions.get().saturating_sub(1));
    }

    fn clear_current_slab_if(&self, slab: &Rc<CodeSlab>) {
        let mut slot = self.current_slab.borrow_mut();
        if slot.as_ref().is_some_and(|cur| Rc::ptr_eq(cur, slab)) {
            *slot = None;
        }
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
    #[cfg(not(target_arch = "wasm32"))]
    Region(region::Allocation),
    #[cfg(target_os = "macos")]
    MapJit(macos::JitPages),
    #[cfg(target_arch = "wasm32")]
    #[allow(dead_code)]
    Unsupported,
}

// SAFETY: `Pages` owns an executable memory mapping; after a single-threaded write finishes,
// pages are read-execute with no mutable aliasing across threads.
unsafe impl Send for Pages {}
// SAFETY: See `Send` impl above; `Pages` exposes no interior mutability.
unsafe impl Sync for Pages {}

impl Pages {
    fn as_ptr(&self) -> *const u8 {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Region(allocation) => allocation.as_ptr::<u8>(),
            #[cfg(target_os = "macos")]
            Self::MapJit(pages) => pages.ptr.cast_const(),
            #[cfg(target_arch = "wasm32")]
            Self::Unsupported => core::ptr::null(),
        }
    }

    fn len(&self) -> usize {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Region(allocation) => allocation.len(),
            #[cfg(target_os = "macos")]
            Self::MapJit(pages) => pages.len,
            #[cfg(target_arch = "wasm32")]
            Self::Unsupported => 0,
        }
    }
}

/// Shared bump-allocated W^X slab packing small and medium JIT functions densely into contiguous
/// OS pages to eliminate per-function page fragmentation and system-call overhead.
struct CodeSlab {
    pages: Pages,
    base: *mut u8,
    cursor: Cell<usize>,
    /// Page-aligned upper bound of pages already transitioned to `READ_EXECUTE`.
    rx_end: Cell<usize>,
    /// Number of live [`ExecRegion`] handles referencing ranges inside this slab.
    active: Cell<usize>,
    live: Rc<LiveCode>,
}

impl CodeSlab {
    fn new(size: usize, live: &Rc<LiveCode>) -> Result<Rc<Self>, ExecError> {
        let (pages, base) = alloc_rw_pages(size)?;
        let mapped_len = pages.len();
        if !live.can_commit(mapped_len) {
            return Err(ExecError::LimitExceeded);
        }
        live.record_bytes_alloc(mapped_len);
        Ok(Rc::new(Self {
            pages,
            base,
            cursor: Cell::new(0),
            rx_end: Cell::new(0),
            active: Cell::new(0),
            live: Rc::clone(live),
        }))
    }

    fn remaining(&self) -> usize {
        self.pages.len().saturating_sub(self.cursor.get())
    }

    /// Writes `image` at the current 16-byte-aligned cursor, transitions touched pages to RX
    /// (preserving strict W^X), flushes icache for `code_len`, and returns the starting offset.
    fn append(&self, image: &[u8], code_len: usize) -> Result<usize, ExecError> {
        let start = self.cursor.get();
        let end = start
            .checked_add(image.len())
            .filter(|&e| e <= self.pages.len())
            .ok_or(ExecError::LimitExceeded)?;

        write_and_protect_slab_range(&self.pages, self.base, start, image, self.rx_end.get())?;
        let page = page_size();
        let last_page_end = end
            .checked_next_multiple_of(page)
            .ok_or(ExecError::LimitExceeded)?
            .min(self.pages.len());
        if last_page_end > self.rx_end.get() {
            self.rx_end.set(last_page_end);
        }
        // SAFETY: `start + code_len <= end <= self.pages.len()`.
        let entry_ptr = unsafe { self.base.add(start).cast_const() };
        flush_icache_range(entry_ptr, code_len)?;

        let next = end
            .checked_next_multiple_of(CODE_ENTRY_ALIGN)
            .unwrap_or(self.pages.len())
            .min(self.pages.len());
        self.cursor.set(next);
        Ok(start)
    }
}

impl Drop for CodeSlab {
    fn drop(&mut self) {
        self.live.record_bytes_free(self.pages.len());
    }
}

enum RegionBacking {
    Standalone(Pages),
    Slab { slab: Rc<CodeSlab>, offset: usize },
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
        flush_icache_range(pages.as_ptr(), code.len())?;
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
    backing: RegionBacking,
    code_len: usize,
    live: Rc<LiveCode>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    unwind: Option<unwind::UnwindRegistration>,
}

impl fmt::Debug for ExecRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mapped_len = match &self.backing {
            RegionBacking::Standalone(pages) => pages.len(),
            RegionBacking::Slab { slab, .. } => slab.pages.len(),
        };
        f.debug_struct("ExecRegion")
            .field("ptr", &self.as_ptr())
            .field("code_len", &self.code_len)
            .field("mapped_len", &mapped_len)
            .field("has_unwind", &self.has_unwind())
            .finish_non_exhaustive()
    }
}

impl ExecRegion {
    /// Copies `code` into W^X read-execute memory (packing small/medium functions into a shared
    /// [`CodeSlab`] and mapping oversized functions individually), tracks mapped pages in `live`,
    /// and optionally registers platform unwind metadata described by `unwind`.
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

        if image.len() <= SLAB_MAX_ALLOC_BYTES {
            Self::alloc_in_slab(image, code.len(), rt_fn_offset, live)
        } else {
            Self::alloc_standalone(image, code.len(), rt_fn_offset, live)
        }
    }

    fn alloc_in_slab(
        image: &[u8],
        code_len: usize,
        rt_fn_offset: Option<usize>,
        live: &Rc<LiveCode>,
    ) -> Result<Self, ExecError> {
        if !live.can_commit(0) {
            return Err(ExecError::LimitExceeded);
        }
        let existing = {
            let slot = live.current_slab.borrow();
            slot.as_ref()
                .filter(|slab| slab.remaining() >= image.len())
                .cloned()
        };
        let slab = if let Some(slab) = existing {
            slab
        } else {
            let page = page_size();
            let min_bytes = image
                .len()
                .checked_next_multiple_of(page)
                .ok_or(ExecError::LimitExceeded)?;
            if !live.can_commit(min_bytes) {
                return Err(ExecError::LimitExceeded);
            }
            let budget_cap = (live.remaining_budget() / page) * page;
            let slab_bytes = SLAB_DEFAULT_BYTES
                .checked_next_multiple_of(page)
                .unwrap_or(SLAB_DEFAULT_BYTES)
                .min(budget_cap)
                .max(min_bytes);
            #[cfg(test)]
            if FAIL_NEXT_MAP.with(|flag| flag.replace(false)) {
                return Err(ExecError::MapFailed(
                    "executable memory refused (test)".into(),
                ));
            }
            let fresh = CodeSlab::new(slab_bytes, live)?;
            *live.current_slab.borrow_mut() = Some(Rc::clone(&fresh));
            fresh
        };

        let offset = match slab.append(image, code_len) {
            Ok(off) => off,
            Err(err) => {
                if slab.active.get() == 0 {
                    live.clear_current_slab_if(&slab);
                }
                return Err(err);
            }
        };

        // SAFETY: `offset + image.len() <= slab.pages.len()`.
        let entry_ptr = unsafe { slab.pages.as_ptr().add(offset) };

        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        let unwind_reg = match rt_fn_offset {
            Some(off) => match unwind::UnwindRegistration::register(entry_ptr, image.len(), off) {
                Ok(reg) => Some(reg),
                Err(err) => {
                    if slab.active.get() == 0 {
                        live.clear_current_slab_if(&slab);
                    }
                    return Err(err);
                }
            },
            None => None,
        };
        #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
        let _ = (rt_fn_offset, entry_ptr);

        slab.active.set(slab.active.get() + 1);
        live.record_region_alloc();
        Ok(Self {
            backing: RegionBacking::Slab { slab, offset },
            code_len,
            live: Rc::clone(live),
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            unwind: unwind_reg,
        })
    }

    fn alloc_standalone(
        image: &[u8],
        code_len: usize,
        rt_fn_offset: Option<usize>,
        live: &Rc<LiveCode>,
    ) -> Result<Self, ExecError> {
        let estimated = image
            .len()
            .checked_next_multiple_of(page_size())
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
        flush_icache_range(pages.as_ptr(), code_len)?;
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

        live.record_bytes_alloc(mapped_len);
        live.record_region_alloc();
        Ok(Self {
            backing: RegionBacking::Standalone(pages),
            code_len,
            live: Rc::clone(live),
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            unwind: unwind_reg,
        })
    }

    /// Returns a pointer to the first byte of executable machine code.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        match &self.backing {
            RegionBacking::Standalone(pages) => pages.as_ptr(),
            // SAFETY: `offset < slab.pages.len()` was validated at allocation time.
            RegionBacking::Slab { slab, offset } => unsafe { slab.pages.as_ptr().add(*offset) },
        }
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
        self.live.record_region_free();
        match &self.backing {
            RegionBacking::Standalone(pages) => {
                self.live.record_bytes_free(pages.len());
            }
            RegionBacking::Slab { slab, .. } => {
                let remaining = slab.active.get().saturating_sub(1);
                slab.active.set(remaining);
                if remaining == 0 {
                    // Release the `LiveCode` reference so an empty active slab unmaps immediately
                    // and returns its pages to the OS and live budget.
                    self.live.clear_current_slab_if(slab);
                }
            }
        }
    }
}

fn page_size() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        region::page::size().max(4096)
    }
    #[cfg(target_arch = "wasm32")]
    {
        4096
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

#[cfg(target_arch = "wasm32")]
fn alloc_rw_pages(_size: usize) -> Result<(Pages, *mut u8), ExecError> {
    Err(ExecError::MapFailed(
        "executable memory is unsupported on wasm32".into(),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn alloc_rw_pages(size: usize) -> Result<(Pages, *mut u8), ExecError> {
    #[cfg(target_os = "macos")]
    if let Ok(pages) = macos::JitPages::alloc(size) {
        let base = pages.ptr;
        return Ok((Pages::MapJit(pages), base));
    }
    let mut allocation = region::alloc(size, region::Protection::READ_WRITE)
        .map_err(|err| ExecError::MapFailed(format!("cannot allocate code pages: {err}")))?;
    let base = allocation.as_mut_ptr::<u8>();
    Ok((Pages::Region(allocation), base))
}

#[cfg(target_arch = "wasm32")]
fn write_and_protect_slab_range(
    _pages: &Pages,
    _base: *mut u8,
    _offset: usize,
    _image: &[u8],
    _rx_end: usize,
) -> Result<(), ExecError> {
    Err(ExecError::MapFailed(
        "executable memory is unsupported on wasm32".into(),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn write_and_protect_slab_range(
    pages: &Pages,
    base: *mut u8,
    offset: usize,
    image: &[u8],
    rx_end: usize,
) -> Result<(), ExecError> {
    #[cfg(target_os = "macos")]
    if let Pages::MapJit(jit) = pages {
        return jit
            .write_range(offset, image, rx_end)
            .map_err(ExecError::MapFailed);
    }

    let page = page_size();
    let first_page = offset & !(page - 1);
    let end = offset + image.len();
    let last_page_end = end.next_multiple_of(page).min(pages.len());

    // Only flip the single trailing page that was previously protected RX back to RW for the
    // duration of this single-threaded copy; untouched pages in the slab start RW.
    if first_page < rx_end {
        let rw_len = rx_end.min(last_page_end) - first_page;
        // SAFETY: `first_page..first_page + rw_len` is a page-aligned subrange inside `pages`,
        // owned by this single-threaded isolate while Rust code (not JIT code) is executing.
        unsafe {
            region::protect(
                base.add(first_page).cast_const(),
                rw_len,
                region::Protection::READ_WRITE,
            )
        }
        .map_err(|err| ExecError::MapFailed(format!("cannot unprotect slab page RW: {err}")))?;
    }

    // SAFETY: `offset + image.len() <= pages.len()` and `[first_page..last_page_end]` is RW.
    unsafe {
        std::ptr::copy_nonoverlapping(image.as_ptr(), base.add(offset), image.len());
    }

    // SAFETY: `[first_page..last_page_end]` is page-aligned inside `pages`; restore RX (W^X).
    unsafe {
        region::protect(
            base.add(first_page).cast_const(),
            last_page_end - first_page,
            region::Protection::READ_EXECUTE,
        )
    }
    .map_err(|err| ExecError::MapFailed(format!("cannot protect slab pages RX: {err}")))?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn map_executable_pages(_image: &[u8]) -> Result<Pages, ExecError> {
    Err(ExecError::MapFailed(
        "executable memory is unsupported on wasm32".into(),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn map_executable_pages(image: &[u8]) -> Result<Pages, ExecError> {
    #[cfg(target_os = "macos")]
    if let Ok(pages) = macos::JitPages::new(image) {
        return Ok(Pages::MapJit(pages));
    }
    Ok(Pages::Region(region_pages(image)?))
}

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(any(target_arch = "x86_64", target_arch = "wasm32"))]
#[allow(clippy::unnecessary_wraps)]
fn flush_icache_range(_ptr: *const u8, _code_len: usize) -> Result<(), ExecError> {
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "wasm32")))]
fn flush_icache_range(ptr: *const u8, code_len: usize) -> Result<(), ExecError> {
    // SAFETY: `ptr..ptr + code_len` is the freshly written code range inside a live mapping.
    unsafe { wasmtime_internal_jit_icache_coherence::clear_cache(ptr.cast(), code_len) }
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
        pub(super) page: usize,
    }

    impl JitPages {
        pub(super) fn alloc(size: usize) -> Result<Self, String> {
            // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory safety preconditions.
            let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                .ok()
                .filter(|p| p.is_power_of_two())
                .ok_or("unavailable page size")?;
            let len = size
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
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: keep `MAP_JIT` execute-only by default outside write sections.
                unsafe { libc::pthread_jit_write_protect_np(1) };
            }
            Ok(Self {
                ptr: mapped.cast(),
                len,
                page,
            })
        }

        pub(super) fn new(image: &[u8]) -> Result<Self, String> {
            let pages = Self::alloc(image.len())?;
            pages.write_range(0, image, 0)?;
            Ok(pages)
        }

        #[cfg(target_arch = "aarch64")]
        #[allow(clippy::unnecessary_wraps)]
        pub(super) fn write_range(
            &self,
            offset: usize,
            image: &[u8],
            _rx_end: usize,
        ) -> Result<(), String> {
            // SAFETY: enables per-thread `MAP_JIT` writes solely during copy on this thread.
            unsafe { libc::pthread_jit_write_protect_np(0) };
            // SAFETY: `offset + image.len() <= self.len` and writable on this thread.
            unsafe { ptr::copy_nonoverlapping(image.as_ptr(), self.ptr.add(offset), image.len()) };
            // SAFETY: restores execute-only protection before returning the mapping.
            unsafe { libc::pthread_jit_write_protect_np(1) };
            Ok(())
        }

        #[cfg(not(target_arch = "aarch64"))]
        pub(super) fn write_range(
            &self,
            offset: usize,
            image: &[u8],
            rx_end: usize,
        ) -> Result<(), String> {
            let first_page = offset & !(self.page - 1);
            let last_page_end = (offset + image.len())
                .next_multiple_of(self.page)
                .min(self.len);
            if first_page < rx_end {
                let rw_len = rx_end.min(last_page_end) - first_page;
                // SAFETY: page-aligned subrange inside `self.ptr..self.ptr + self.len`.
                let rc = unsafe {
                    libc::mprotect(
                        self.ptr.add(first_page).cast(),
                        rw_len,
                        libc::PROT_READ | libc::PROT_WRITE,
                    )
                };
                if rc != 0 {
                    return Err(format!(
                        "mprotect RW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            // SAFETY: `[first_page..last_page_end]` is read-write and within `self.len`.
            unsafe { ptr::copy_nonoverlapping(image.as_ptr(), self.ptr.add(offset), image.len()) };
            // SAFETY: transitions touched pages to RX (W^X).
            let rc = unsafe {
                libc::mprotect(
                    self.ptr.add(first_page).cast(),
                    last_page_end - first_page,
                    libc::PROT_READ | libc::PROT_EXEC,
                )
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
