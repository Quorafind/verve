//! `VTable` implementations for [`SequenceString`].
use crate::iter::CodePointsIter;
use crate::r#type::InternalStringType;
use crate::vtable::JsStringVTable;
use crate::{JsStr, JsString, JsStringKind, alloc_overflow};
use std::alloc::{Layout, alloc, dealloc};
use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::process::abort;
use std::ptr;
use std::ptr::NonNull;

const LARGE_SEQ_MIN_SIZE: usize = 4096;
const LARGE_SEQ_MAX_SIZE: usize = 262_144;
const LARGE_SEQ_PAGE: usize = 4096;
const LARGE_SEQ_POOL_CAP: usize = 8;
const LARGE_SEQ_POOL_MAX_BYTES: usize = 1024 * 1024;

struct LargeSeqPool {
    entries: Vec<(usize, NonNull<u8>)>,
    total_bytes: usize,
}

impl LargeSeqPool {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }
}

impl Drop for LargeSeqPool {
    fn drop(&mut self) {
        let align = align_of::<SequenceString<crate::r#type::Latin1>>();
        for (size, ptr) in self.entries.drain(..) {
            if let Ok(layout) = Layout::from_size_align(size, align) {
                // SAFETY: Every pooled block was allocated with `Layout::from_size_align(size, align)`.
                unsafe { dealloc(ptr.as_ptr(), layout) };
            }
        }
        self.total_bytes = 0;
    }
}

thread_local! {
    static LARGE_LATIN1_SEQ_POOL: RefCell<LargeSeqPool> = const { RefCell::new(LargeSeqPool::new()) };
}

#[inline]
const fn pooled_latin1_size(kind: JsStringKind, raw_size: usize) -> Option<usize> {
    if matches!(kind, JsStringKind::Latin1Sequence)
        && raw_size >= LARGE_SEQ_MIN_SIZE
        && raw_size <= LARGE_SEQ_MAX_SIZE
    {
        Some((raw_size + LARGE_SEQ_PAGE - 1) & !(LARGE_SEQ_PAGE - 1))
    } else {
        None
    }
}

/// A sequential memory array of `T::Char` elements.
///
/// # Notes
/// A [`SequenceString`] is `!Sync` (using [`Cell`]) and invariant over `T` (strings
/// of various types cannot be used interchangeably). The string, however, could be
/// `Send`, although within Boa this does not make sense.
#[repr(C)]
pub(crate) struct SequenceString<T: InternalStringType> {
    /// Embedded `VTable` - must be the first field for vtable dispatch.
    vtable: JsStringVTable,
    refcount: Cell<usize>,
    // Forces invariant contract.
    _marker: PhantomData<fn() -> T>,
    pub(crate) data: [u8; 0],
}

impl<T: InternalStringType> SequenceString<T> {
    /// Creates a [`SequenceString`] without data. This should only be used to write to
    /// an allocation which contains all the information.
    #[inline]
    #[must_use]
    pub(crate) fn new(len: usize) -> Self {
        SequenceString {
            vtable: JsStringVTable {
                clone: seq_clone::<T>,
                drop: seq_drop::<T>,
                as_str: seq_as_str::<T>,
                code_points: seq_code_points::<T>,
                refcount: seq_refcount::<T>,
                len,
                kind: T::KIND,
            },
            refcount: Cell::new(1),
            _marker: PhantomData,
            data: [0; 0],
        }
    }

    /// Allocates a new [`SequenceString`] with an internal capacity of `len` characters.
    ///
    /// # Panics
    ///
    /// Panics if `try_allocate_seq` returns `Err`.
    pub(crate) fn allocate(len: usize) -> NonNull<SequenceString<T>> {
        match Self::try_allocate(len) {
            Ok(v) => v,
            Err(None) => alloc_overflow(),
            Err(Some(layout)) => std::alloc::handle_alloc_error(layout),
        }
    }

    /// 同一长度只有一种分配布局。构建器交出的内存也可能归还到按整页分组
    /// 的 Latin-1 缓存，因此必须在分配和扩容时就计入末页的剩余空间。
    pub(crate) fn storage_layout(len: usize) -> Option<Layout> {
        let (layout, offset) = T::base_layout()
            .extend(Layout::array::<T::Byte>(len).ok()?)
            .ok()?;
        debug_assert_eq!(offset, T::DATA_OFFSET);
        let layout = layout.pad_to_align();
        match pooled_latin1_size(T::KIND, layout.size()) {
            Some(size) => Layout::from_size_align(size, layout.align()).ok(),
            None => Some(layout),
        }
    }

    /// 分配尚未写入头部及正文的缓冲区。调用方用 storage_layout 计算布局。
    pub(crate) fn allocate_storage(layout: Layout) -> Option<NonNull<Self>> {
        if let Some(size) = pooled_latin1_size(T::KIND, layout.size())
            && let Ok(Some(ptr)) = LARGE_LATIN1_SEQ_POOL.try_with(|cell| {
                let mut pool = cell.borrow_mut();
                let idx = pool.entries.iter().position(|&(sz, _)| sz == size)?;
                let (sz, p) = pool.entries.swap_remove(idx);
                pool.total_bytes -= sz;
                Some(p)
            })
        {
            return Some(ptr.cast());
        }
        // SAFETY: storage_layout 始终包含非零的头部，且对齐满足 Self。
        unsafe { NonNull::new(alloc(layout)).map(NonNull::cast) }
    }

    /// Allocates a new [`SequenceString`] with an internal capacity of `len` characters.
    ///
    /// # Errors
    ///
    /// Returns `Err(None)` on integer overflows and `Err(Some(layout))` on allocation error.
    pub(crate) fn try_allocate(len: usize) -> Result<NonNull<Self>, Option<Layout>> {
        let layout = Self::storage_layout(len).ok_or(None)?;
        let inner = Self::allocate_storage(layout).ok_or(Some(layout))?;
        let offset = T::DATA_OFFSET;
        // SAFETY:
        // `NonNull` verified for us that the pointer returned by `alloc` is valid,
        // meaning we can write to its pointed memory.
        unsafe {
            // Write the first part, the `SequenceString`.
            inner.as_ptr().write(Self::new(len));
        }

        debug_assert!({
            let inner = inner.as_ptr();
            // SAFETY:
            // - `inner` must be a valid pointer, since it comes from a `NonNull`,
            // meaning we can safely dereference it to `SequenceString`.
            // - `offset` should point us to the beginning of the array,
            // and since we requested a `SequenceString` layout with a trailing
            // `[T::Byte; str_len]`, the memory of the array must be in the `usize`
            // range for the allocation to succeed.
            unsafe {
                // This is `<u8>` as the offset is in bytes.
                ptr::eq(
                    inner.cast::<u8>().add(offset).cast(),
                    (*inner).data().cast_mut(),
                )
            }
        });

        Ok(inner)
    }

    /// Returns the pointer to the data.
    #[inline]
    #[must_use]
    pub(crate) const fn data(&self) -> *const u8 {
        self.data.as_ptr()
    }
}

#[inline]
fn seq_clone<T: InternalStringType>(vtable: NonNull<JsStringVTable>) -> JsString {
    // SAFETY: This is part of the correct vtable which is validated on construction.
    let this: &SequenceString<T> = unsafe { vtable.cast().as_ref() };
    let Some(strong) = this.refcount.get().checked_add(1) else {
        abort();
    };
    this.refcount.set(strong);
    // SAFETY: validated the string outside this function.
    unsafe { JsString::from_ptr(vtable) }
}

#[inline]
fn seq_drop<T: InternalStringType>(vtable: NonNull<JsStringVTable>) {
    // SAFETY: This is part of the correct vtable which is validated on construction.
    let this: &SequenceString<T> = unsafe { vtable.cast().as_ref() };
    let Some(new) = this.refcount.get().checked_sub(1) else {
        abort();
    };
    this.refcount.set(new);
    if new != 0 {
        return;
    }

    let Some(layout) = SequenceString::<T>::storage_layout(this.vtable.len) else {
        abort();
    };
    if let Some(psize) = pooled_latin1_size(T::KIND, layout.size()) {
        let recycled = LARGE_LATIN1_SEQ_POOL
            .try_with(|cell| {
                let mut pool = cell.borrow_mut();
                if pool.entries.len() < LARGE_SEQ_POOL_CAP
                    && pool.total_bytes.saturating_add(psize) <= LARGE_SEQ_POOL_MAX_BYTES
                {
                    pool.entries.push((psize, vtable.cast()));
                    pool.total_bytes += psize;
                    return true;
                }
                false
            })
            .unwrap_or(false);
        if recycled {
            return;
        }
    }

    // SAFETY: 最后一个引用已释放，布局与分配、构建和扩容共用同一计算。
    unsafe { dealloc(vtable.as_ptr().cast(), layout) }
}

#[inline]
fn seq_as_str<T: InternalStringType>(vtable: NonNull<JsStringVTable>) -> JsStr<'static> {
    // SAFETY: This is part of the correct vtable which is validated on construction.
    let this: &SequenceString<T> = unsafe { vtable.cast().as_ref() };
    let len = this.vtable.len;
    let data_ptr = (&raw const this.data).cast::<T::Byte>();

    // SAFETY: SequenceString data is always valid and properly aligned.
    let slice = unsafe { std::slice::from_raw_parts(data_ptr, len) };
    T::str_ctor(slice)
}

#[inline]
fn seq_code_points<T: InternalStringType>(
    vtable: NonNull<JsStringVTable>,
) -> CodePointsIter<'static> {
    CodePointsIter::new(seq_as_str::<T>(vtable))
}

/// `VTable` function for refcount, need to return an `Option<usize>`.
#[inline]
#[allow(clippy::unnecessary_wraps)]
fn seq_refcount<T: InternalStringType>(vtable: NonNull<JsStringVTable>) -> Option<usize> {
    // SAFETY: This is part of the correct vtable which is validated on construction.
    let this: &SequenceString<T> = unsafe { vtable.cast().as_ref() };
    Some(this.refcount.get())
}
