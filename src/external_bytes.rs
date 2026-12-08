//! Single-threaded byte buffer accounted against `boa_heap`'s thread-local external memory.
//!
//! Large off-heap byte buffers held by GC-managed Web API objects (`fetch` `Request`/`Response`
//! bodies, stream collectors, `XMLHttpRequest` buffers) otherwise look tiny to the GC. Wrapping
//! them in [`ExternalBytes`] reports allocations and releases symmetrically on the isolate thread
//! so GC runs in proportion to real native memory pressure.

use std::marker::PhantomData;
use std::ops::Deref;

/// Single-threaded `Vec<u8>` whose heap capacity is tracked by `boa_heap`'s external-memory
/// accounting on the current isolate thread.
#[derive(Default, Debug, boa_heap::Trace)]
pub struct ExternalBytes {
    #[boa_heap(ignore)]
    bytes: Vec<u8>,
    #[boa_heap(ignore)]
    accounted: usize,
    /// Keeps `ExternalBytes` `!Send + !Sync` so alloc and free always hit the same thread-local
    /// counter.
    #[boa_heap(ignore)]
    _not_send: PhantomData<*const ()>,
}

impl ExternalBytes {
    /// Creates an empty tracked byte buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            accounted: 0,
            _not_send: PhantomData,
        }
    }

    /// Wraps an existing `Vec<u8>` and records its current heap capacity.
    #[must_use]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        let mut out = Self {
            bytes,
            accounted: 0,
            _not_send: PhantomData,
        };
        out.sync();
        out
    }

    /// Returns the buffered bytes as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Appends a slice and updates external-memory accounting.
    pub fn extend_from_slice(&mut self, slice: &[u8]) {
        self.bytes.extend_from_slice(slice);
        self.sync();
    }

    /// Appends bytes from an iterator and updates external-memory accounting.
    pub fn extend(&mut self, iter: impl IntoIterator<Item = u8>) {
        self.bytes.extend(iter);
        self.sync();
    }

    /// Drops the backing allocation immediately and releases its external-memory accounting.
    pub fn clear(&mut self) {
        self.bytes = Vec::new();
        self.sync();
    }

    /// Takes the underlying `Vec<u8>`, releasing this buffer's external-memory accounting.
    pub fn take_vec(&mut self) -> Vec<u8> {
        let out = std::mem::take(&mut self.bytes);
        self.sync();
        out
    }

    /// Consumes this buffer and returns the underlying `Vec<u8>`, releasing its external-memory
    /// accounting.
    #[must_use]
    pub fn into_vec(mut self) -> Vec<u8> {
        let out = std::mem::take(&mut self.bytes);
        self.sync();
        out
    }

    #[inline]
    fn sync(&mut self) {
        let now = self.bytes.capacity();
        if now > self.accounted {
            boa_heap::record_external_alloc(now - self.accounted);
        } else if now < self.accounted {
            boa_heap::record_external_free(self.accounted - now);
        }
        self.accounted = now;
    }
}

impl From<Vec<u8>> for ExternalBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::from_vec(bytes)
    }
}

impl Clone for ExternalBytes {
    fn clone(&self) -> Self {
        Self::from_vec(self.bytes.clone())
    }
}

impl Deref for ExternalBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for ExternalBytes {
    fn drop(&mut self) {
        if self.accounted > 0 {
            boa_heap::record_external_free(self.accounted);
            self.accounted = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ExternalBytes;

    #[test]
    fn accounting_is_symmetric_across_growth_clone_take_clear_and_drop() {
        let baseline = boa_heap::thread_external_bytes();
        {
            let mut buf = ExternalBytes::from_vec(vec![1u8; 4096]);
            assert!(boa_heap::thread_external_bytes() >= baseline + 4096);

            buf.extend_from_slice(&[2u8; 8192]);
            let after_grow = boa_heap::thread_external_bytes();
            assert!(after_grow >= baseline + 12_288);

            let cloned = buf.clone();
            assert!(boa_heap::thread_external_bytes() >= after_grow + 12_288);

            let raw = cloned.into_vec();
            assert_eq!(raw.len(), 12_288);
            assert_eq!(boa_heap::thread_external_bytes(), after_grow);

            let taken = buf.take_vec();
            assert_eq!(taken.len(), 12_288);
            assert_eq!(boa_heap::thread_external_bytes(), baseline);

            buf.extend(std::iter::repeat_n(3u8, 2048));
            assert!(boa_heap::thread_external_bytes() >= baseline + 2048);
            buf.clear();
            assert_eq!(boa_heap::thread_external_bytes(), baseline);

            let _dropped = ExternalBytes::from_vec(vec![4u8; 1024]);
            assert!(boa_heap::thread_external_bytes() >= baseline + 1024);
        }
        assert_eq!(boa_heap::thread_external_bytes(), baseline);
    }
}
