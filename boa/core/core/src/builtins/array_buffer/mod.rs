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

pub(crate) mod shared;
#[cfg(test)]
mod tests;
#[doc(hidden)]
#[allow(missing_docs, missing_debug_implementations, unreachable_pub)]
pub mod utils;

use std::ops::{Deref, DerefMut};

use aligned_vec::{ABox, AVec, ConstAlign};
pub use shared::SharedArrayBuffer;
use std::sync::atomic::Ordering;

use crate::{
    Context, JsArgs, JsData, JsResult, JsString, JsValue,
    builtins::BuiltInObject,
    context::intrinsics::{Intrinsics, StandardConstructor, StandardConstructors},
    error::JsNativeError,
    js_string,
    object::{
        JsObject, Ref, RefMut,
        cell::{
            cell_array_buffer_detach_key, cell_array_buffer_ref, cell_array_buffer_write_flat,
            cell_is_array_buffer,
        },
        internal_methods::get_prototype_from_constructor,
    },
    property::Attribute,
    realm::Realm,
    string::StaticJsStrings,
    symbol::JsSymbol,
};
use boa_heap::{CellPtr, Trace};
use boa_jit_abi::{
    ARRAY_BUFFER_FLAG_DETACHED, ARRAY_BUFFER_FLAG_EXTERNAL, ARRAY_BUFFER_FLAG_RESIZABLE, ValueTag,
};

use self::utils::{SliceRef, SliceRefMut};

use super::{
    Array, BuiltInBuilder, BuiltInConstructor, DataView, IntrinsicObject, typed_array::TypedArray,
};

/// `Vec`, but aligned to a 64-bit memory address.
pub type AlignedVec<T> = AVec<T, ConstAlign<64>>;
pub(crate) type AlignedBox<T> = ABox<T, ConstAlign<64>>;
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
    pub(crate) fn bytes(&self, ordering: Ordering) -> Option<SliceRef<'_>> {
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

    pub(crate) fn is_fixed_len(&self) -> bool {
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
    pub(crate) fn bytes(&mut self, ordering: Ordering) -> Option<SliceRefMut<'_>> {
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
    pub(crate) const fn from_buffer(buffer: JsObject<ArrayBuffer>) -> Self {
        Self::Buffer(buffer)
    }

    /// Wraps a [`SharedArrayBuffer`] object into a [`BufferObject`].
    #[inline]
    #[must_use]
    pub(crate) const fn from_shared_buffer(buffer: JsObject<SharedArrayBuffer>) -> Self {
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
    pub(crate) const fn is_shared(&self) -> bool {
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
    pub(crate) fn equals(lhs: &Self, rhs: &Self) -> bool {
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
pub(crate) struct TrackedBytes(AlignedVec<u8>);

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

impl Drop for TrackedBytes {
    fn drop(&mut self) {
        boa_heap::record_external_free(self.0.len());
    }
}

/// Backing byte storage of an [`ArrayBuffer`].
#[derive(Debug, Clone)]
pub(crate) enum BufferData {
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

    fn into_owned(self) -> AlignedVec<u8> {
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
    pub(crate) fn from_data(data: AlignedVec<u8>, detach_key: JsValue) -> Self {
        Self {
            data: Some(BufferData::Owned(TrackedBytes::new(data))),
            max_byte_len: None,
            init_detach_key: detach_key,
            owner: None,
        }
    }

    /// Creates a fixed-length `ArrayBuffer` backed directly by externally owned memory.
    ///
    /// # Safety
    /// If `len > 0`, `ptr` must be non-null and point to a valid, mutable allocation of at least
    /// `len` bytes that outlives the returned `ArrayBuffer` (or until it is detached).
    pub(crate) unsafe fn from_external(ptr: *mut u8, len: usize, detach_key: JsValue) -> Self {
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

    pub(crate) fn len(&self) -> usize {
        self.data.as_ref().map_or(0, BufferData::len)
    }

    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        self.data.as_ref().map(BufferData::as_slice)
    }

    pub(crate) fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        self.data.as_mut().map(BufferData::as_mut_slice)
    }

    pub(crate) fn vec_mut(&mut self) -> Option<&mut TrackedBytes> {
        match self.data.as_mut()? {
            BufferData::Owned(vec) => Some(vec),
            BufferData::External { .. } => None,
        }
    }

    /// Sets the maximum byte length of the buffer, returning the previous value if present.
    pub(crate) fn set_max_byte_length(&mut self, max_byte_len: u64) -> Option<u64> {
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

    /// `IsDetachedBuffer ( arrayBuffer )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isdetachedbuffer
    pub(crate) const fn is_detached(&self) -> bool {
        // 1. If arrayBuffer.[[ArrayBufferData]] is null, return true.
        // 2. Return false.
        self.data.is_none()
    }

    pub(crate) fn is_fixed_len(&self) -> bool {
        self.max_byte_len.is_none()
    }
}

impl IntrinsicObject for ArrayBuffer {
    fn init(realm: &Realm, heap: &mut boa_heap::Heap) {
        let flag_attributes = Attribute::CONFIGURABLE | Attribute::NON_ENUMERABLE;

        let get_species = BuiltInBuilder::callable(realm, heap, Self::get_species)
            .name(js_string!("get [Symbol.species]"))
            .build();

        let get_byte_length = BuiltInBuilder::callable(realm, heap, Self::get_byte_length)
            .name(js_string!("get byteLength"))
            .build();

        let get_resizable = BuiltInBuilder::callable(realm, heap, Self::get_resizable)
            .name(js_string!("get resizable"))
            .build();

        let get_max_byte_length = BuiltInBuilder::callable(realm, heap, Self::get_max_byte_length)
            .name(js_string!("get maxByteLength"))
            .build();

        let get_detached = BuiltInBuilder::callable(realm, heap, Self::get_detached)
            .name(js_string!("get detached"))
            .build();

        let builder = BuiltInBuilder::from_standard_constructor::<Self>(realm, heap)
            .static_accessor(
                JsSymbol::species(),
                Some(get_species),
                None,
                Attribute::CONFIGURABLE,
            )
            .static_method(Self::is_view, js_string!("isView"), 1)
            .accessor(
                js_string!("byteLength"),
                Some(get_byte_length),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("resizable"),
                Some(get_resizable),
                None,
                flag_attributes,
            )
            .accessor(
                js_string!("maxByteLength"),
                Some(get_max_byte_length),
                None,
                flag_attributes,
            )
            .method(Self::js_resize, js_string!("resize"), 1)
            .method(Self::slice, js_string!("slice"), 2)
            .property(
                JsSymbol::to_string_tag(),
                Self::NAME,
                Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE,
            );

        let builder = builder
            .accessor(
                js_string!("detached"),
                Some(get_detached),
                None,
                flag_attributes,
            )
            .method(Self::transfer::<false>, js_string!("transfer"), 0)
            .method(
                Self::transfer::<true>,
                js_string!("transferToFixedLength"),
                0,
            );

        builder.build();
    }

    fn get(intrinsics: &Intrinsics) -> JsObject {
        Self::STANDARD_CONSTRUCTOR(intrinsics.constructors()).constructor()
    }
}

impl BuiltInObject for ArrayBuffer {
    const NAME: JsString = StaticJsStrings::ARRAY_BUFFER;
}

impl BuiltInConstructor for ArrayBuffer {
    const PROTOTYPE_STORAGE_SLOTS: usize = 13;
    const CONSTRUCTOR_STORAGE_SLOTS: usize = 3;
    const CONSTRUCTOR_ARGUMENTS: usize = 1;

    const STANDARD_CONSTRUCTOR: fn(&StandardConstructors) -> &StandardConstructor =
        StandardConstructors::array_buffer;

    /// `ArrayBuffer ( length )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraybuffer-length
    fn constructor(
        new_target: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. If NewTarget is undefined, throw a TypeError exception.
        if new_target.is_undefined() {
            return Err(JsNativeError::typ()
                .with_message("ArrayBuffer.constructor called with undefined new target")
                .into());
        }

        // 2. Let byteLength be ? ToIndex(length).
        let byte_len = args.get_or_undefined(0).to_index(context)?;

        // 3. Let requestedMaxByteLength be ? GetArrayBufferMaxByteLengthOption(options).
        let max_byte_len = get_max_byte_len(args.get_or_undefined(1), context)?;

        // 4. Return ? AllocateArrayBuffer(NewTarget, byteLength, requestedMaxByteLength).
        Ok(Self::allocate(new_target, byte_len, max_byte_len, context)?
            .upcast()
            .into())
    }
}

impl ArrayBuffer {
    /// `ArrayBuffer.isView ( arg )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraybuffer.isview
    #[allow(clippy::unnecessary_wraps)]
    fn is_view(_: &JsValue, args: &[JsValue], _context: &mut Context) -> JsResult<JsValue> {
        // 1. If Type(arg) is not Object, return false.
        // 2. If arg has a [[ViewedArrayBuffer]] internal slot, return true.
        // 3. Return false.
        Ok(args
            .get_or_undefined(0)
            .as_object()
            .is_some_and(|obj| obj.is::<TypedArray>() || obj.is::<DataView>())
            .into())
    }

    /// `get ArrayBuffer [ @@species ]`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-get-arraybuffer-@@species
    #[allow(clippy::unnecessary_wraps)]
    fn get_species(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
        // 1. Return the this value.
        Ok(this.clone())
    }

    #[inline]
    fn require_cell<'a>(
        this: &JsValue,
        msg: &'static str,
    ) -> JsResult<&'a crate::object::cell::ArrayBufferObjectCell> {
        let obj = this
            .as_object()
            .filter(|o| cell_is_array_buffer(o.cell_ptr()))
            .ok_or_else(|| JsNativeError::typ().with_message(msg))?;
        Ok(cell_array_buffer_ref(obj.cell_ptr()))
    }

    /// `get ArrayBuffer.prototype.byteLength`
    pub(crate) fn get_byte_length(
        this: &JsValue,
        _args: &[JsValue],
        _: &mut Context,
    ) -> JsResult<JsValue> {
        let ab = Self::require_cell(
            this,
            "get ArrayBuffer.prototype.byteLength called with invalid `this`",
        )?;
        Ok(ab.byte_length.get().into())
    }

    /// `get ArrayBuffer.prototype.maxByteLength`
    pub(crate) fn get_max_byte_length(
        this: &JsValue,
        _args: &[JsValue],
        _context: &mut Context,
    ) -> JsResult<JsValue> {
        let ab = Self::require_cell(
            this,
            "get ArrayBuffer.prototype.maxByteLength called with invalid `this`",
        )?;
        let flags = ab.ab_flags.get();
        if (flags & ARRAY_BUFFER_FLAG_DETACHED) != 0 {
            return Ok(JsValue::from(0));
        }
        let max_len = if (flags & ARRAY_BUFFER_FLAG_RESIZABLE) != 0 {
            ab.max_byte_length.get()
        } else {
            ab.byte_length.get() as u64
        };
        Ok(max_len.into())
    }

    /// `get ArrayBuffer.prototype.resizable`
    pub(crate) fn get_resizable(
        this: &JsValue,
        _args: &[JsValue],
        _context: &mut Context,
    ) -> JsResult<JsValue> {
        let ab = Self::require_cell(
            this,
            "get ArrayBuffer.prototype.resizable called with invalid `this`",
        )?;
        Ok(JsValue::from(
            (ab.ab_flags.get() & ARRAY_BUFFER_FLAG_RESIZABLE) != 0,
        ))
    }

    /// `get ArrayBuffer.prototype.detached`
    fn get_detached(
        this: &JsValue,
        _args: &[JsValue],
        _context: &mut Context,
    ) -> JsResult<JsValue> {
        let ab = Self::require_cell(
            this,
            "get ArrayBuffer.prototype.detached called with invalid `this`",
        )?;
        Ok(JsValue::from(
            (ab.ab_flags.get() & ARRAY_BUFFER_FLAG_DETACHED) != 0,
        ))
    }

    /// [`ArrayBuffer.prototype.resize ( newLength )`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraybuffer.prototype.resize
    pub(crate) fn js_resize(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let O be the this value.
        // 2. Perform ? RequireInternalSlot(O, [[ArrayBufferMaxByteLength]]).
        // 3. If IsSharedArrayBuffer(O) is true, throw a TypeError exception.
        let buf = this
            .as_object()
            .and_then(|o| o.clone().downcast::<Self>().ok())
            .ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("ArrayBuffer.prototype.resize called with invalid `this`")
            })?;

        // 4. Let newByteLength be ? ToIndex(newLength).
        let new_byte_length = args.get_or_undefined(0).to_index(context)?;

        // These steps are performed in the `Self::resize` method.
        // 5. If IsDetachedBuffer(O) is true, throw a TypeError exception.
        // 6. If newByteLength > O.[[ArrayBufferMaxByteLength]], throw a RangeError exception.

        // TODO: 7. Let hostHandled be ? HostResizeArrayBuffer(O, newByteLength).
        // 8. If hostHandled is handled, return undefined.
        // Used in engines to handle Wasm buffers in a special way, but we don't
        // have a Wasm interpreter in place yet.

        // 9. Let oldBlock be O.[[ArrayBufferData]].
        // 10. Let newBlock be ? CreateByteDataBlock(newByteLength).
        // 11. Let copyLength be min(newByteLength, O.[[ArrayBufferByteLength]]).
        // 12. Perform CopyDataBlockBytes(newBlock, 0, oldBlock, 0, copyLength).
        // 13. NOTE: Neither creation of the new Data Block nor copying from the old Data Block are observable.
        //     Implementations may implement this method as in-place growth or shrinkage.
        // 14. Set O.[[ArrayBufferData]] to newBlock.
        // 15. Set O.[[ArrayBufferByteLength]] to newByteLength.
        buf.borrow_mut().data_mut().resize(new_byte_length)?;

        // 16. Return undefined.
        Ok(JsValue::undefined())
    }

    /// `ArrayBuffer.prototype.slice ( start, end )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraybuffer.prototype.slice
    fn slice(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        // 1. Let O be the this value.
        // 2. Perform ? RequireInternalSlot(O, [[ArrayBufferData]]).
        // 3. If IsSharedArrayBuffer(O) is true, throw a TypeError exception.
        let buf = this
            .as_object()
            .and_then(|o| o.clone().downcast::<Self>().ok())
            .ok_or_else(|| {
                JsNativeError::typ()
                    .with_message("ArrayBuffer.slice called with invalid `this` value")
            })?;

        let len = {
            let buf = buf.borrow();
            // 4. If IsDetachedBuffer(O) is true, throw a TypeError exception.
            if buf.data().is_detached() {
                return Err(JsNativeError::typ()
                    .with_message("ArrayBuffer.slice called with detached buffer")
                    .into());
            }
            // 5. Let len be O.[[ArrayBufferByteLength]].
            buf.data().len() as u64
        };

        // 6. Let relativeStart be ? ToIntegerOrInfinity(start).
        // 7. If relativeStart = -∞, let first be 0.
        // 8. Else if relativeStart < 0, let first be max(len + relativeStart, 0).
        // 9. Else, let first be min(relativeStart, len).
        let first = Array::get_relative_start(context, args.get_or_undefined(0), len)?;

        // 10. If end is undefined, let relativeEnd be len; else let relativeEnd be ? ToIntegerOrInfinity(end).
        // 11. If relativeEnd = -∞, let final be 0.
        // 12. Else if relativeEnd < 0, let final be max(len + relativeEnd, 0).
        // 13. Else, let final be min(relativeEnd, len).
        let final_ = Array::get_relative_end(context, args.get_or_undefined(1), len)?;

        // 14. Let newLen be max(final - first, 0).
        let new_len = final_.saturating_sub(first);

        // 15. Let ctor be ? SpeciesConstructor(O, %ArrayBuffer%).
        let ctor = buf
            .clone()
            .upcast()
            .species_constructor(StandardConstructors::array_buffer, context)?;

        // 16. Let new be ? Construct(ctor, « 𝔽(newLen) »).
        let new = ctor.construct(&[new_len.into()], Some(&ctor), context)?;

        // 17. Perform ? RequireInternalSlot(new, [[ArrayBufferData]]).
        // 18. If IsSharedArrayBuffer(new) is true, throw a TypeError exception.
        let Ok(new) = new.downcast::<Self>() else {
            return Err(JsNativeError::typ()
                .with_message("ArrayBuffer constructor returned invalid object")
                .into());
        };

        // 20. If SameValue(new, O) is true, throw a TypeError exception.
        if JsObject::equals(&buf, &new) {
            return Err(JsNativeError::typ()
                .with_message("new ArrayBuffer is the same as this ArrayBuffer")
                .into());
        }

        {
            // 19. If IsDetachedBuffer(new) is true, throw a TypeError exception.
            // 25. Let toBuf be new.[[ArrayBufferData]].
            let mut new = new.borrow_mut();
            let Some(to_buf) = new.data_mut().bytes_mut() else {
                return Err(JsNativeError::typ()
                    .with_message("ArrayBuffer constructor returned detached ArrayBuffer")
                    .into());
            };

            // 21. If new.[[ArrayBufferByteLength]] < newLen, throw a TypeError exception.
            if (to_buf.len() as u64) < new_len {
                return Err(JsNativeError::typ()
                    .with_message("new ArrayBuffer length too small")
                    .into());
            }

            // 22. NOTE: Side-effects of the above steps may have detached O.
            // 23. If IsDetachedBuffer(O) is true, throw a TypeError exception.
            // 24. Let fromBuf be O.[[ArrayBufferData]].
            let buf = buf.borrow();
            let Some(from_buf) = buf.data().bytes() else {
                return Err(JsNativeError::typ()
                    .with_message("ArrayBuffer detached while ArrayBuffer.slice was running")
                    .into());
            };

            // 26. Perform CopyDataBlockBytes(toBuf, 0, fromBuf, first, newLen).
            let first = first as usize;
            let new_len = new_len as usize;
            to_buf[..new_len].copy_from_slice(&from_buf[first..first + new_len]);
        }

        // 27. Return new.
        Ok(new.upcast().into())
    }

    /// [`ArrayBuffer.prototype.transfer ( [ newLength ] )`][transfer] and
    /// [`ArrayBuffer.prototype.transferToFixedLength ( [ newLength ] )`][transferFL]
    ///
    /// [transfer]: https://tc39.es/proposal-arraybuffer-transfer/#sec-arraybuffer.prototype.transfer
    /// [transferFL]: https://tc39.es/proposal-arraybuffer-transfer/#sec-arraybuffer.prototype.transfertofixedlength
    fn transfer<const TO_FIXED_LENGTH: bool>(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let O be the this value.
        // 2. Return ? ArrayBufferCopyAndDetach(O, newLength, preserve-resizability).

        // Abstract operation `ArrayBufferCopyAndDetach ( arrayBuffer, newLength, preserveResizability )`
        // https://tc39.es/proposal-arraybuffer-transfer/#sec-arraybuffercopyanddetach

        let new_length = args.get_or_undefined(0);

        // 1. Perform ? RequireInternalSlot(arrayBuffer, [[ArrayBufferData]]).
        // 2. If IsSharedArrayBuffer(arrayBuffer) is true, throw a TypeError exception.
        let buf = this
            .as_object()
            .and_then(|o| o.clone().downcast::<Self>().ok())
            .ok_or_else(|| {
                JsNativeError::typ().with_message(if TO_FIXED_LENGTH {
                    "ArrayBuffer.prototype.transferToFixedLength called with invalid `this`"
                } else {
                    "ArrayBuffer.prototype.transfer called with invalid `this`"
                })
            })?;

        // 3. If newLength is undefined, then
        let new_len = if new_length.is_undefined() {
            // a. Let newByteLength be arrayBuffer.[[ArrayBufferByteLength]].
            buf.borrow().data().len() as u64
        } else {
            // 4. Else,
            //     a. Let newByteLength be ? ToIndex(newLength).
            new_length.to_index(context)?
        };

        // 5. If IsDetachedBuffer(arrayBuffer) is true, throw a TypeError exception.
        let taken = {
            let mut g = buf.borrow_mut();
            let ab = g.data_mut();
            let taken = ab.data.take();
            ab.sync_flat_fields();
            taken
        };
        let Some(taken) = taken else {
            return Err(JsNativeError::typ()
                .with_message("cannot transfer a detached buffer")
                .into());
        };

        // 6. If preserveResizability is preserve-resizability and IsResizableArrayBuffer(arrayBuffer)
        //    is true, then
        //     a. Let newMaxByteLength be arrayBuffer.[[ArrayBufferMaxByteLength]].
        // 7. Else,
        //     a. Let newMaxByteLength be empty.
        let new_max_len = buf
            .borrow()
            .data()
            .max_byte_len
            .filter(|_| !TO_FIXED_LENGTH);

        // 8. If arrayBuffer.[[ArrayBufferDetachKey]] is not undefined, throw a TypeError exception.
        if cell_array_buffer_detach_key(buf.cell_ptr()).raw().tag() != ValueTag::Undefined {
            let mut g = buf.borrow_mut();
            g.data_mut().data = Some(taken);
            g.data_mut().sync_flat_fields();
            return Err(JsNativeError::typ()
                .with_message("cannot transfer a buffer with a detach key")
                .into());
        }

        // Effectively, the next steps only create a new object for the same vec, so we can skip all
        // those steps and just make a single check + trigger the realloc.

        // 9. Let newBuffer be ? AllocateArrayBuffer(%ArrayBuffer%, newByteLength, newMaxByteLength).
        // 10. Let copyLength be min(newByteLength, arrayBuffer.[[ArrayBufferByteLength]]).
        // 11. Let fromBlock be arrayBuffer.[[ArrayBufferData]].
        // 12. Let toBlock be newBuffer.[[ArrayBufferData]].
        // 13. Perform CopyDataBlockBytes(toBlock, 0, fromBlock, 0, copyLength).
        // 14. NOTE: Neither creation of the new Data Block nor copying from the old Data Block are
        //     observable. Implementations may implement this method as a zero-copy move or a realloc.
        // 15. Perform ! DetachArrayBuffer(arrayBuffer).
        // 16. Return newBuffer.
        if let Some(new_max_len) = new_max_len
            && new_len > new_max_len
        {
            let mut g = buf.borrow_mut();
            g.data_mut().data = Some(taken);
            g.data_mut().sync_flat_fields();
            return Err(JsNativeError::range()
                .with_message("`length` cannot be bigger than `maxByteLength`")
                .into());
        }
        let mut bytes = taken.into_owned();
        if new_max_len.is_some() {
            // Should only truncate without reallocating.
            bytes.resize(new_len as usize, 0);
        } else {
            bytes.resize(new_len as usize, 0);

            // Realloc the vec to fit onto the new exact length.
            bytes.shrink_to_fit();
        }

        let prototype = context
            .intrinsics()
            .constructors()
            .array_buffer()
            .prototype();

        Ok(JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            prototype,
            ArrayBuffer {
                data: Some(BufferData::Owned(TrackedBytes::new(bytes))),
                max_byte_len: new_max_len,
                init_detach_key: JsValue::undefined(),
                owner: None,
            },
            &mut context.heap,
        )
        .into())
    }

    /// `AllocateArrayBuffer ( constructor, byteLength )`
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-allocatearraybuffer
    pub(crate) fn allocate(
        constructor: &JsValue,
        byte_len: u64,
        max_byte_len: Option<u64>,
        context: &mut Context,
    ) -> JsResult<JsObject<ArrayBuffer>> {
        // 1. Let slots be « [[ArrayBufferData]], [[ArrayBufferByteLength]], [[ArrayBufferDetachKey]] ».
        // 2. If maxByteLength is present and maxByteLength is not empty, let allocatingResizableBuffer be true; otherwise let allocatingResizableBuffer be false.
        // 3. If allocatingResizableBuffer is true, then
        //     a. If byteLength > maxByteLength, throw a RangeError exception.
        //     b. Append [[ArrayBufferMaxByteLength]] to slots.
        if let Some(max_byte_len) = max_byte_len
            && byte_len > max_byte_len
        {
            return Err(JsNativeError::range()
                .with_message("`length` cannot be bigger than `maxByteLength`")
                .into());
        }

        // 4. Let obj be ? OrdinaryCreateFromConstructor(constructor, "%ArrayBuffer.prototype%", slots).
        let prototype = get_prototype_from_constructor(
            constructor,
            StandardConstructors::array_buffer,
            context,
        )?;

        // 5. Let block be ? CreateByteDataBlock(byteLength).
        // Preemptively allocate for `max_byte_len` if possible.
        //     a. If it is not possible to create a Data Block block consisting of maxByteLength bytes, throw a RangeError exception.
        //     b. NOTE: Resizable ArrayBuffers are designed to be implementable with in-place growth. Implementations may
        //        throw if, for example, virtual memory cannot be reserved up front.
        let block = create_byte_data_block(byte_len, max_byte_len, context)?;

        let obj = JsObject::new_in(
            &context.root_shape,
            prototype,
            Self {
                // 6. Set obj.[[ArrayBufferData]] to block.
                // 7. Set obj.[[ArrayBufferByteLength]] to byteLength.
                data: Some(BufferData::Owned(TrackedBytes::new(block))),
                // 8. If allocatingResizableBuffer is true, then
                //    c. Set obj.[[ArrayBufferMaxByteLength]] to maxByteLength.
                max_byte_len,
                init_detach_key: JsValue::undefined(),
                owner: None,
            },
            &mut context.heap,
        );

        // 9. Return obj.
        Ok(obj)
    }
}

/// Abstract operation [`GetArrayBufferMaxByteLengthOption ( options )`][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-getarraybuffermaxbytelengthoption
fn get_max_byte_len(options: &JsValue, context: &mut Context) -> JsResult<Option<u64>> {
    // 1. If options is not an Object, return empty.
    let Some(options) = options.as_object() else {
        return Ok(None);
    };

    // 2. Let maxByteLength be ? Get(options, "maxByteLength").
    let max_byte_len = options.get(js_string!("maxByteLength"), context)?;

    // 3. If maxByteLength is undefined, return empty.
    if max_byte_len.is_undefined() {
        return Ok(None);
    }

    // 4. Return ? ToIndex(maxByteLength).
    max_byte_len.to_index(context).map(Some)
}

/// `CreateByteDataBlock ( size )` abstract operation.
///
/// The abstract operation `CreateByteDataBlock` takes argument `size` (a non-negative
/// integer). For more information, check the [spec][spec].
///
/// [spec]: https://tc39.es/ecma262/#sec-createbytedatablock
pub(crate) fn create_byte_data_block(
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

    // 1. Let db be a new Data Block value consisting of size bytes. If it is impossible to
    //    create such a Data Block, throw a RangeError exception.
    let alloc_size = alloc_size.try_into().map_err(|e| {
        JsNativeError::range().with_message(format!("couldn't allocate the data block: {e}"))
    })?;

    let mut data_block = AlignedVec::<u8>::new(64);
    data_block.try_reserve_exact(alloc_size).map_err(|_| {
        // V8's words for it; the layout or overflow behind it is the engine's business.
        JsNativeError::range().with_message("Array buffer allocation failed")
    })?;

    // since size <= alloc_size, then `size` must also fit inside a `usize`.
    let size = size as usize;

    // 2. Set all of the bytes of db to 0.
    data_block.resize(size, 0);

    // 3. Return db.
    Ok(data_block)
}
