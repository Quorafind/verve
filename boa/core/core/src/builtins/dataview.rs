//! Core `DataView` internal representation (`JsData`).
//!
//! ECMAScript constructor and prototype methods live in `boa_builtins::dataview`.

use boa_heap::Trace;

use crate::{JsData, builtins::array_buffer::BufferObject};

/// The internal representation of a `DataView` object.
#[derive(Debug, Clone, JsData)]
pub struct DataView {
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub viewed_array_buffer: BufferObject,
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub byte_length: Option<u64>,
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub byte_offset: u64,
}

impl Trace for DataView {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

impl DataView {
    /// Abstract operation [`GetViewByteLength ( viewRecord )`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-getviewbytelength
    #[doc(hidden)]
    #[must_use]
    pub fn byte_length(&self, buf_byte_len: usize) -> u64 {
        debug_assert!(!self.is_out_of_bounds(buf_byte_len));
        if let Some(byte_length) = self.byte_length {
            return byte_length;
        }
        buf_byte_len as u64 - self.byte_offset
    }

    /// Abstract operation [`IsViewOutOfBounds ( viewRecord )`][spec].
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isviewoutofbounds
    #[doc(hidden)]
    #[must_use]
    pub fn is_out_of_bounds(&self, buf_byte_len: usize) -> bool {
        let buf_byte_len = buf_byte_len as u64;
        let byte_offset_end = self
            .byte_length
            .map_or(buf_byte_len, |byte_length| byte_length + self.byte_offset);
        self.byte_offset > buf_byte_len || byte_offset_end > buf_byte_len
    }
}
