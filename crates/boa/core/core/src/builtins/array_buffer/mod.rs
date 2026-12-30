//! Boa's implementation of ECMAScript's global `ArrayBuffer` and `SharedArrayBuffer` objects
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!  - [MDN documentation][mdn]
//!
//! [spec]: https://tc39.es/ecma262/#sec-arraybuffer-objects
//! [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/ArrayBuffer

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod shared;
#[doc(hidden)]
#[allow(missing_docs, missing_debug_implementations, unreachable_pub)]
pub mod utils;

use std::ops::{Deref, DerefMut};

use aligned_vec::{ABox, AVec, ConstAlign};
pub use shared::SharedArrayBuffer;
use std::sync::atomic::Ordering;

use crate::{
    Context, JsData, JsResult, JsValue,
    context::intrinsics::StandardConstructors,
    error::JsNativeError,
    object::{
        JsObject, Ref, RefMut,
        cell::{cell_array_buffer_detach_key, cell_array_buffer_write_flat},
        internal_methods::get_prototype_from_constructor,
    },
};
use boa_heap::{CellPtr, Trace};
use boa_jit_abi::{
    ARRAY_BUFFER_FLAG_DETACHED, ARRAY_BUFFER_FLAG_EXTERNAL, ARRAY_BUFFER_FLAG_RESIZABLE,
};

use self::utils::{SliceRef, SliceRefMut};

/// `Vec`, but aligned to a 64-bit memory address.
pub type AlignedVec<T> = AVec<T, ConstAlign<64>>;
#[doc(hidden)]
#[allow(missing_docs)]
pub type AlignedBox<T> = ABox<T, ConstAlign<64>>;
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum BufferRef<B, S> {
    Buffer(B),
    SharedBuffer(S),
}

impl<B, S> BufferRef<B, S>
where
    B: Deref<Target = ArrayBuffer>,
    S: Deref<Target = SharedArrayBuffer>,
{
    /// Gets the inner data of the buffer.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes(&self, ordering: Ordering) -> Option<SliceRef<'_>> {
        match self {
            Self::Buffer(buf) => buf.deref().bytes().map(SliceRef::Slice),
            Self::SharedBuffer(buf) => Some(SliceRef::AtomicSlice(buf.deref().bytes(ordering))),
        }
    }

    /// Gets the inner data of the buffer without accessing the current atomic length.
    ///
    /// Returns `None` if the buffer is detached or if the provided `len` is bigger than
    /// the allocated buffer.
    #[track_caller]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes_with_len(&self, len: usize) -> Option<SliceRef<'_>> {
        match self {
            Self::Buffer(buf) => buf.deref().bytes_with_len(len).map(SliceRef::Slice),
            Self::SharedBuffer(buf) => Some(SliceRef::AtomicSlice(buf.deref().bytes_with_len(len))),
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_fixed_len(&self) -> bool {
        match self {
            Self::Buffer(buf) => buf.is_fixed_len(),
            Self::SharedBuffer(buf) => buf.is_fixed_len(),
        }
    }
}
#[derive(Debug)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum BufferRefMut<B, S> {
    Buffer(B),
    SharedBuffer(S),
}

impl<B, S> BufferRefMut<B, S>
where
    B: DerefMut<Target = ArrayBuffer>,
    S: DerefMut<Target = SharedArrayBuffer>,
{
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes(&mut self, ordering: Ordering) -> Option<SliceRefMut<'_>> {
        match self {
            Self::Buffer(buf) => buf.deref_mut().bytes_mut().map(SliceRefMut::Slice),
            Self::SharedBuffer(buf) => {
                Some(SliceRefMut::AtomicSlice(buf.deref_mut().bytes(ordering)))
            }
        }
    }

    /// Gets the mutable inner data of the buffer without accessing the current atomic length.
    ///
    /// Returns `None` if the buffer is detached or if the provided `len` is bigger than
    /// the allocated buffer.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes_with_len(&mut self, len: usize) -> Option<SliceRefMut<'_>> {
        match self {
            Self::Buffer(buf) => buf
                .deref_mut()
                .bytes_with_len_mut(len)
                .map(SliceRefMut::Slice),
            Self::SharedBuffer(buf) => Some(SliceRefMut::AtomicSlice(
                buf.deref_mut().bytes_with_len(len),
            )),
        }
    }
}

/// A rooted reference to a bytes buffer object (`ArrayBuffer` or `SharedArrayBuffer`).
///
/// Heap-allocated views (`TypedArrayObjectCell` and `DataViewObjectCell`) store raw
/// `Cell<RawValue>` slots directly and reconstruct `BufferObject` only on the Rust stack.
#[derive(Debug, Clone)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum BufferObject {
    Buffer(JsObject<ArrayBuffer>),
    SharedBuffer(JsObject<SharedArrayBuffer>),
}

const _: () = assert!(size_of::<BufferObject>() == 16);

impl From<BufferObject> for JsObject {
    fn from(value: BufferObject) -> Self {
        match value {
            BufferObject::Buffer(buf) => buf.upcast(),
            BufferObject::SharedBuffer(buf) => buf.upcast(),
        }
    }
}

impl From<BufferObject> for JsValue {
    fn from(value: BufferObject) -> Self {
        JsValue::from(JsObject::from(value))
    }
}

impl BufferObject {
    /// Wraps an [`ArrayBuffer`] object into a [`BufferObject`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn from_buffer(buffer: JsObject<ArrayBuffer>) -> Self {
        Self::Buffer(buffer)
    }

    /// Wraps a [`SharedArrayBuffer`] object into a [`BufferObject`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn from_shared_buffer(buffer: JsObject<SharedArrayBuffer>) -> Self {
        Self::SharedBuffer(buffer)
    }

    /// Returns the underlying live [`CellPtr`] of this buffer object.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        match self {
            Self::Buffer(buf) => buf.cell_ptr(),
            Self::SharedBuffer(buf) => buf.cell_ptr(),
        }
    }

    /// Returns `true` if this buffer is a `SharedArrayBuffer`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn is_shared(&self) -> bool {
        matches!(self, Self::SharedBuffer(_))
    }

    /// Gets the buffer data of the object.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn as_buffer(&self) -> BufferRef<Ref<'_, ArrayBuffer>, Ref<'_, SharedArrayBuffer>> {
        match self {
            Self::Buffer(buf) => BufferRef::Buffer(buf.borrow_data()),
            Self::SharedBuffer(buf) => BufferRef::SharedBuffer(buf.borrow_data()),
        }
    }

    /// Gets the mutable buffer data of the object
    #[inline]
    #[track_caller]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn as_buffer_mut(
        &self,
    ) -> BufferRefMut<RefMut<'_, ArrayBuffer>, RefMut<'_, SharedArrayBuffer>> {
        match self {
            Self::Buffer(buf) => BufferRefMut::Buffer(buf.borrow_data_mut()),
            Self::SharedBuffer(buf) => BufferRefMut::SharedBuffer(buf.borrow_data_mut()),
        }
    }

    /// Returns `true` if the buffer objects point to the same buffer.
    #[inline]
    #[track_caller]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn equals(lhs: &Self, rhs: &Self) -> bool {
        match (lhs, rhs) {
            (BufferObject::Buffer(lhs), BufferObject::Buffer(rhs)) => JsObject::equals(lhs, rhs),
            (BufferObject::SharedBuffer(lhs), BufferObject::SharedBuffer(rhs)) => {
                if JsObject::equals(lhs, rhs) {
                    return true;
                }

                let lhs = lhs.borrow();
                let rhs = rhs.borrow();

                std::ptr::eq(lhs.data().as_ptr(), rhs.data().as_ptr())
            }
            _ => false,
        }
    }
}

/// Off-heap owned byte storage that automatically reports its length to `boa_heap`'s
/// thread-local external memory pressure counter via RAII.
#[derive(Debug)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct TrackedBytes(AlignedVec<u8>);

impl TrackedBytes {
    fn new(vec: AlignedVec<u8>) -> Self {
        boa_heap::record_external_alloc(vec.len());
        Self(vec)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.as_mut_slice()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }

    fn resize(&mut self, new_len: usize, value: u8) {
        let old_len = self.0.len();
        self.0.resize(new_len, value);
        if new_len > old_len {
            boa_heap::record_external_alloc(new_len - old_len);
        } else if old_len > new_len {
            boa_heap::record_external_free(old_len - new_len);
        }
    }

    fn into_inner(mut self) -> AlignedVec<u8> {
        let len = self.0.len();
        let vec = std::mem::replace(&mut self.0, AlignedVec::new(0));
        boa_heap::record_external_free(len);
        vec
    }
}

impl Clone for TrackedBytes {
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

const ALIGNED_POOL_MIN_CAP: usize = 16 * 1024;
const ALIGNED_POOL_MAX_CAP: usize = 16 * 1024 * 1024;
const ALIGNED_POOL_MAX_ENTRIES: usize = 8;
const ALIGNED_POOL_MAX_BYTES: usize = 16 * 1024 * 1024;

struct AlignedVecPool {
    entries: Vec<AlignedVec<u8>>,
    total_bytes: usize,
}

impl AlignedVecPool {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }
}

thread_local! {
    static ALIGNED_VEC_POOL: std::cell::RefCell<AlignedVecPool> =
        const { std::cell::RefCell::new(AlignedVecPool::new()) };
}

/// Attempts to reuse a warm thread-local [`AlignedVec<u8>`] backing block with capacity in
/// `[min_cap, max(2 * min_cap, min_cap + 64 KiB)]`, avoiding OS soft page faults on repeated
/// large `ArrayBuffer` / `Buffer` allocations.
#[inline]
#[must_use]
pub fn take_pooled_aligned_vec(min_cap: usize) -> Option<AlignedVec<u8>> {
    if !(ALIGNED_POOL_MIN_CAP..=ALIGNED_POOL_MAX_CAP).contains(&min_cap) {
        return None;
    }
    let max_acceptable = min_cap.saturating_mul(2).max(min_cap.saturating_add(65536));
    ALIGNED_VEC_POOL
        .try_with(|cell| {
            let mut pool = cell.borrow_mut();
            let mut best_idx: Option<usize> = None;
            let mut best_cap = usize::MAX;
            for (idx, v) in pool.entries.iter().enumerate() {
                let cap = v.capacity();
                if cap >= min_cap && cap <= max_acceptable && cap < best_cap {
                    best_cap = cap;
                    best_idx = Some(idx);
                }
            }
            let idx = best_idx?;
            let mut vec = pool.entries.swap_remove(idx);
            pool.total_bytes = pool.total_bytes.saturating_sub(vec.capacity());
            vec.clear();
            Some(vec)
        })
        .ok()
        .flatten()
}

/// Returns a warm pooled [`AlignedVec<u8>`] with at least `min_cap` capacity, or allocates a
/// fresh one when the pool misses.
#[inline]
#[must_use]
pub fn alloc_pooled_aligned_vec(min_cap: usize) -> AlignedVec<u8> {
    take_pooled_aligned_vec(min_cap).unwrap_or_else(|| AlignedVec::<u8>::with_capacity(0, min_cap))
}

#[inline]
fn recycle_aligned_vec(mut vec: AlignedVec<u8>) {
    let cap = vec.capacity();
    if !(ALIGNED_POOL_MIN_CAP..=ALIGNED_POOL_MAX_CAP).contains(&cap) {
        return;
    }
    vec.clear();
    let _ = ALIGNED_VEC_POOL.try_with(|cell| {
        let mut pool = cell.borrow_mut();
        if pool.entries.len() < ALIGNED_POOL_MAX_ENTRIES
            && pool.total_bytes.saturating_add(cap) <= ALIGNED_POOL_MAX_BYTES
        {
            pool.total_bytes += cap;
            pool.entries.push(vec);
        }
    });
}

impl Drop for TrackedBytes {
    fn drop(&mut self) {
        boa_heap::record_external_free(self.0.len());
        let cap = self.0.capacity();
        if (ALIGNED_POOL_MIN_CAP..=ALIGNED_POOL_MAX_CAP).contains(&cap) {
            let vec = std::mem::replace(&mut self.0, AlignedVec::new(0));
            recycle_aligned_vec(vec);
        }
    }
}

/// Backing byte storage of an [`ArrayBuffer`].
#[derive(Debug, Clone)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum BufferData {
    Owned(TrackedBytes),
    /// Externally owned memory managed by the host (e.g. Node-API external buffers).
    /// Lifetime and deallocation remain the host's responsibility; dropping does not free `ptr`.
    External {
        ptr: *mut u8,
        len: usize,
    },
}

impl BufferData {
    fn len(&self) -> usize {
        match self {
            Self::Owned(vec) => vec.len(),
            Self::External { len, .. } => *len,
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(vec) => vec.as_slice(),
            Self::External { ptr, len } => {
                if *len == 0 {
                    &[]
                } else {
                    // SAFETY: caller of `ArrayBuffer::from_external` guarantees `[ptr, ptr + len)`
                    // remains valid for reads while this `ArrayBuffer` is live and non-detached.
                    unsafe { std::slice::from_raw_parts(*ptr, *len) }
                }
            }
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Owned(vec) => vec.as_mut_slice(),
            Self::External { ptr, len } => {
                if *len == 0 {
                    &mut []
                } else {
                    // SAFETY: caller of `ArrayBuffer::from_external` guarantees `[ptr, ptr + len)`
                    // remains valid for reads/writes on the JS thread while live and non-detached.
                    unsafe { std::slice::from_raw_parts_mut(*ptr, *len) }
                }
            }
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_owned(self) -> AlignedVec<u8> {
        match self {
            Self::Owned(vec) => vec.into_inner(),
            Self::External { ptr, len } => {
                if len == 0 {
                    AlignedVec::new(0)
                } else {
                    // SAFETY: caller of `ArrayBuffer::from_external` guarantees `[ptr, ptr + len)`
                    // is readable while live and non-detached.
                    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                    AlignedVec::from_slice(0, slice)
                }
            }
        }
    }
}

/// The internal representation of an `ArrayBuffer` object (stored inline inside `ArrayBufferObjectCell`).
#[derive(Debug, JsData)]
pub struct ArrayBuffer {
    data: Option<BufferData>,
    max_byte_len: Option<u64>,
    init_detach_key: JsValue,
    owner: Option<CellPtr>,
}

impl Clone for ArrayBuffer {
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
            max_byte_len: self.max_byte_len,
            init_detach_key: self.init_detach_key.clone(),
            owner: None,
        }
    }
}

impl Trace for ArrayBuffer {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

impl ArrayBuffer {
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_data(data: AlignedVec<u8>, detach_key: JsValue) -> Self {
        Self {
            data: Some(BufferData::Owned(TrackedBytes::new(data))),
            max_byte_len: None,
            init_detach_key: detach_key,
            owner: None,
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_owned_with_max(data: AlignedVec<u8>, max_byte_len: Option<u64>) -> Self {
        Self {
            data: Some(BufferData::Owned(TrackedBytes::new(data))),
            max_byte_len,
            init_detach_key: JsValue::undefined(),
            owner: None,
        }
    }

    /// Creates a fixed-length `ArrayBuffer` backed directly by externally owned memory.
    ///
    /// # Safety
    /// If `len > 0`, `ptr` must be non-null and point to a valid, mutable allocation of at least
    /// `len` bytes that outlives the returned `ArrayBuffer` (or until it is detached).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub unsafe fn from_external(ptr: *mut u8, len: usize, detach_key: JsValue) -> Self {
        Self {
            data: Some(BufferData::External { ptr, len }),
            max_byte_len: None,
            init_detach_key: detach_key,
            owner: None,
        }
    }

    #[inline]
    pub(crate) fn take_init_detach_key(&mut self) -> JsValue {
        std::mem::take(&mut self.init_detach_key)
    }

    #[inline]
    pub(crate) fn set_owner(&mut self, owner: CellPtr) {
        self.owner = Some(owner);
    }

    #[inline]
    pub(crate) fn compute_flat_fields(&mut self) -> (*mut u8, usize, u64, u32) {
        let (max_len, mut flags) = self
            .max_byte_len
            .map_or((u64::MAX, 0), |m| (m, ARRAY_BUFFER_FLAG_RESIZABLE));
        let (ptr, len) = match &mut self.data {
            None => {
                flags |= ARRAY_BUFFER_FLAG_DETACHED;
                (std::ptr::null_mut(), 0)
            }
            Some(BufferData::Owned(vec)) => (vec.as_mut_ptr(), vec.len()),
            Some(BufferData::External { ptr, len }) => {
                flags |= ARRAY_BUFFER_FLAG_EXTERNAL;
                (*ptr, *len)
            }
        };
        (ptr, len, max_len, flags)
    }

    fn sync_flat_fields(&mut self) {
        if let Some(owner) = self.owner {
            let (ptr, len, max_len, flags) = self.compute_flat_fields();
            cell_array_buffer_write_flat(owner, ptr, len, max_len, flags);
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn len(&self) -> usize {
        self.data.as_ref().map_or(0, BufferData::len)
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes(&self) -> Option<&[u8]> {
        self.data.as_ref().map(BufferData::as_slice)
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        self.data.as_mut().map(BufferData::as_mut_slice)
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn max_byte_len(&self) -> Option<u64> {
        self.max_byte_len
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn take_raw_data(&mut self) -> Option<BufferData> {
        let taken = self.data.take();
        self.sync_flat_fields();
        taken
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn restore_raw_data(&mut self, data: BufferData) {
        self.data = Some(data);
        self.sync_flat_fields();
    }

    pub(crate) fn vec_mut(&mut self) -> Option<&mut TrackedBytes> {
        match self.data.as_mut()? {
            BufferData::Owned(vec) => Some(vec),
            BufferData::External { .. } => None,
        }
    }

    /// Sets the maximum byte length of the buffer, returning the previous value if present.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn set_max_byte_length(&mut self, max_byte_len: u64) -> Option<u64> {
        let prev = self.max_byte_len.replace(max_byte_len);
        self.sync_flat_fields();
        prev
    }

    /// Gets the inner bytes of the buffer without accessing the current atomic length.
    #[track_caller]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes_with_len(&self, len: usize) -> Option<&[u8]> {
        self.bytes().map(|s| &s[..len])
    }

    /// Gets the mutable inner bytes of the buffer without accessing the current atomic length.
    #[track_caller]
    pub(crate) fn bytes_with_len_mut(&mut self, len: usize) -> Option<&mut [u8]> {
        self.bytes_mut().map(|s| &mut s[..len])
    }

    /// Gets the underlying vector for this buffer.
    #[must_use]
    pub fn data(&self) -> Option<&[u8]> {
        self.bytes()
    }

    /// Resizes the buffer to the new size, clamped to the maximum byte length if present.
    pub fn resize(&mut self, new_byte_length: u64) -> JsResult<()> {
        let Some(max_byte_len) = self.max_byte_len else {
            return Err(JsNativeError::typ()
                .with_message("ArrayBuffer.resize: cannot resize a fixed-length buffer")
                .into());
        };

        let Some(buf) = self.vec_mut() else {
            return Err(JsNativeError::typ()
                .with_message("ArrayBuffer.resize: cannot resize a detached buffer")
                .into());
        };

        if new_byte_length > max_byte_len {
            return Err(JsNativeError::range()
                .with_message(
                    "ArrayBuffer.resize: new byte length exceeds buffer's maximum byte length",
                )
                .into());
        }

        buf.resize(new_byte_length as usize, 0);
        self.sync_flat_fields();
        Ok(())
    }

    /// Detaches the inner data of this `ArrayBuffer`, returning the original buffer if still
    /// present.
    ///
    /// # Errors
    ///
    /// Throws an error if the provided detach key is invalid.
    pub fn detach(&mut self, key: &JsValue) -> JsResult<Option<AlignedVec<u8>>> {
        let matches = match self.owner {
            Some(owner) => {
                JsValue::same_value(&cell_array_buffer_detach_key(owner).to_js_value(), key)
            }
            None => JsValue::same_value(&self.init_detach_key, key),
        };
        if !matches {
            return Err(JsNativeError::typ()
                .with_message("Cannot detach array buffer with different key")
                .into());
        }

        let detached = self.data.take().map(BufferData::into_owned);
        self.sync_flat_fields();
        Ok(detached)
    }

    /// Detaches this `ArrayBuffer` without reading or copying its backing storage.
    ///
    /// Safe to call after the host has already relocated or freed external backing memory (for
    /// example after a WebAssembly `memory.grow` reallocates linear memory).
    ///
    /// # Errors
    ///
    /// Throws an error if the provided detach key is invalid.
    pub fn detach_discard(&mut self, key: &JsValue) -> JsResult<()> {
        let matches = match self.owner {
            Some(owner) => {
                JsValue::same_value(&cell_array_buffer_detach_key(owner).to_js_value(), key)
            }
            None => JsValue::same_value(&self.init_detach_key, key),
        };
        if !matches {
            return Err(JsNativeError::typ()
                .with_message("Cannot detach array buffer with different key")
                .into());
        }

        self.data = None;
        self.sync_flat_fields();
        Ok(())
    }

    /// `IsDetachedBuffer ( arrayBuffer )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isdetachedbuffer
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn is_detached(&self) -> bool {
        // 1. If arrayBuffer.[[ArrayBufferData]] is null, return true.
        // 2. Return false.
        self.data.is_none()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_fixed_len(&self) -> bool {
        self.max_byte_len.is_none()
    }

    /// `AllocateArrayBuffer ( constructor, byteLength )`
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-allocatearraybuffer
    #[doc(hidden)]
    pub fn allocate(
        constructor: &JsValue,
        byte_len: u64,
        max_byte_len: Option<u64>,
        context: &mut Context,
    ) -> JsResult<JsObject<Self>> {
        if let Some(max_byte_len) = max_byte_len
            && byte_len > max_byte_len
        {
            return Err(JsNativeError::range()
                .with_message("`length` cannot be bigger than `maxByteLength`")
                .into());
        }

        let prototype = get_prototype_from_constructor(
            constructor,
            StandardConstructors::array_buffer,
            context,
        )?;

        let block = create_byte_data_block(byte_len, max_byte_len, context)?;

        Ok(JsObject::new_in(
            &context.root_shape,
            prototype,
            Self::from_owned_with_max(block, max_byte_len),
            &mut context.heap,
        ))
    }
}

/// 安全点的堆检查可能晚于本次分配。预留空间也要先检查，避免为极小的
/// 初始长度直接申请超过整个预算的 `maxByteLength`。此处只限制单个缓冲区。
#[doc(hidden)]
pub fn check_buffer_reservation(size: u64, context: &Context) -> JsResult<()> {
    if let Some(limit) = context.runtime_limits().heap_size_limit()
        && size > limit as u64
    {
        return Err(Context::heap_limit_exceeded());
    }
    Ok(())
}

/// `CreateByteDataBlock ( size )` abstract operation.
///
/// The abstract operation `CreateByteDataBlock` takes argument `size` (a non-negative
/// integer). For more information, check the [spec][spec].
///
/// [spec]: https://tc39.es/ecma262/#sec-createbytedatablock
#[doc(hidden)]
#[allow(missing_docs)]
pub fn create_byte_data_block(
    size: u64,
    max_buffer_size: Option<u64>,
    context: &mut Context,
) -> JsResult<AlignedVec<u8>> {
    let alloc_size = max_buffer_size.unwrap_or(size);

    assert!(size <= alloc_size);

    if alloc_size > context.host_hooks().max_buffer_size(context) {
        // V8 fails a fixed-length buffer past its own limit as one the allocator refused.
        let message = if max_buffer_size.is_some() {
            "cannot allocate a buffer that exceeds the maximum buffer size"
        } else {
            "Array buffer allocation failed"
        };
        return Err(JsNativeError::range().with_message(message).into());
    }
    check_buffer_reservation(alloc_size, context)?;

    // 1. Let db be a new Data Block value consisting of size bytes. If it is impossible to
    //    create such a Data Block, throw a RangeError exception.
    let alloc_size = alloc_size.try_into().map_err(|e| {
        JsNativeError::range().with_message(format!("couldn't allocate the data block: {e}"))
    })?;

    let mut data_block = if let Some(pooled) = take_pooled_aligned_vec(alloc_size) {
        pooled
    } else {
        let mut vec = AlignedVec::<u8>::new(64);
        vec.try_reserve_exact(alloc_size).map_err(|_| {
            // V8's words for it; the layout or overflow behind it is the engine's business.
            JsNativeError::range().with_message("Array buffer allocation failed")
        })?;
        vec
    };

    // since size <= alloc_size, then `size` must also fit inside a `usize`.
    let size = size as usize;

    // 2. Set all of the bytes of db to 0.
    if size > 0 {
        if data_block.is_empty() && data_block.capacity() >= size {
            // SAFETY: `data_block` has allocated capacity `>= size` and `u8` has no drop glue;
            // writing `size` zero bytes initializes `[0..size)` before setting length to `size`.
            unsafe {
                std::ptr::write_bytes(data_block.as_mut_ptr(), 0, size);
                data_block.set_len(size);
            }
        } else {
            data_block.resize(size, 0);
        }
    }

    // 3. Return db.
    Ok(data_block)
}
