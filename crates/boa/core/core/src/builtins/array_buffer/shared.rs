use std::{
    ptr,
    sync::{Arc, atomic::Ordering},
};

use portable_atomic::{AtomicU8, AtomicUsize};

use boa_heap::Trace;

use crate::{
    Context, JsData, JsNativeError, JsResult,
    builtins::array_buffer::{AlignedBox, AlignedVec},
};

/// The internal representation of a `SharedArrayBuffer` object.
///
/// This struct implements `Send` and `Sync`, meaning it can be shared between threads
/// running different JS code at the same time.
#[derive(Debug, Clone, Trace, JsData)]
pub struct SharedArrayBuffer {
    // Shared buffers cannot be detached.
    #[boa_heap(ignore)]
    data: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    buffer: AlignedBox<[AtomicU8]>,
    current_len: Option<AtomicUsize>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            buffer: AlignedVec::new(0).into_boxed_slice(),
            current_len: None,
        }
    }
}

impl SharedArrayBuffer {
    /// Creates a `SharedArrayBuffer` with an empty buffer.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            data: Arc::default(),
        }
    }

    /// Creates a `SharedArrayBuffer` from raw backing parts.
    #[doc(hidden)]
    #[must_use]
    pub fn from_parts(buffer: AlignedBox<[AtomicU8]>, current_len: Option<AtomicUsize>) -> Self {
        Self {
            data: Arc::new(Inner {
                buffer,
                current_len,
            }),
        }
    }

    /// Gets the length of this `SharedArrayBuffer`.
    #[doc(hidden)]
    #[must_use]
    pub fn len(&self, ordering: Ordering) -> usize {
        self.data
            .current_len
            .as_ref()
            .map_or_else(|| self.data.buffer.len(), |len| len.load(ordering))
    }

    /// Gets the maximum byte length of this `SharedArrayBuffer`.
    #[doc(hidden)]
    #[must_use]
    pub fn max_byte_len(&self) -> usize {
        self.data.buffer.len()
    }

    /// Gets the atomic current length if this buffer is growable.
    #[doc(hidden)]
    #[must_use]
    pub fn atomic_len(&self) -> Option<&AtomicUsize> {
        self.data.current_len.as_ref()
    }

    /// Gets the inner bytes of this `SharedArrayBuffer`.
    #[doc(hidden)]
    #[must_use]
    pub fn bytes(&self, ordering: Ordering) -> &[AtomicU8] {
        &self.data.buffer[..self.len(ordering)]
    }

    /// Gets the inner data of the buffer without accessing the current atomic length.
    #[track_caller]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn bytes_with_len(&self, len: usize) -> &[AtomicU8] {
        &self.data.buffer[..len]
    }

    /// Gets a pointer to the internal shared buffer.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn as_ptr(&self) -> *const AtomicU8 {
        (*self.data.buffer).as_ptr()
    }

    #[doc(hidden)]
    #[must_use]
    pub fn is_fixed_len(&self) -> bool {
        self.data.current_len.is_none()
    }
}

/// [`CreateSharedByteDataBlock ( size )`][spec] abstract operation.
///
/// Creates a new `Arc<Vec<AtomicU8>>` that can be used as a backing buffer for a [`SharedArrayBuffer`].
///
/// For more information, check the [spec][spec].
///
/// [spec]: https://tc39.es/ecma262/#sec-createsharedbytedatablock
#[doc(hidden)]
pub fn create_shared_byte_data_block(
    size: u64,
    context: &mut Context,
) -> JsResult<AlignedBox<[AtomicU8]>> {
    if size > context.host_hooks().max_buffer_size(context) {
        return Err(JsNativeError::range()
            .with_message(
                "cannot allocate a buffer that exceeds the maximum buffer size".to_string(),
            )
            .into());
    }

    super::check_buffer_reservation(size, context)?;
    let size = size.try_into().map_err(|e| {
        JsNativeError::range().with_message(format!("couldn't allocate the data block: {e}"))
    })?;

    if size == 0 {
        return Ok(AlignedVec::new(0).into_boxed_slice());
    }

    let mut buf = AlignedVec::<u8>::new(0);
    buf.try_reserve_exact(size)
        .map_err(|_| JsNativeError::range().with_message("Array buffer allocation failed"))?;
    buf.resize(size, 0);
    buf.shrink_to_fit();
    let (data, align, len, _) = buf.into_raw_parts();

    // SAFETY: `[u8]` must be transparently castable to `[AtomicU8]`.
    Ok(unsafe {
        AlignedBox::from_raw_parts(align, ptr::slice_from_raw_parts_mut(data.cast(), len))
    })
}
