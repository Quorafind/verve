//! A Latin1 or UTF-16 encoded, reference counted, immutable string.

// Required per unsafe code standards to ensure every unsafe usage is properly documented.
// - `unsafe_op_in_unsafe_fn` will be warn-by-default in edition 2024:
//   https://github.com/rust-lang/rust/issues/71668#issuecomment-1189396860
// - `undocumented_unsafe_blocks` and `missing_safety_doc` requires a `Safety:` section in the
//   comment or doc of the unsafe block or function, respectively.
#![deny(
    unsafe_op_in_unsafe_fn,
    clippy::undocumented_unsafe_blocks,
    clippy::missing_safety_doc
)]
#![allow(clippy::module_name_repetitions)]

mod builder;
mod code_point;
mod common;
mod display;
mod iter;
mod str;
mod r#type;
mod vtable;

#[cfg(test)]
mod tests;

use self::iter::Windows;
use crate::display::{JsStrDisplayEscaped, JsStrDisplayLossy, JsStringDebugInfo};
use crate::iter::CodePointsIter;
use crate::r#type::{Latin1, Utf16};
pub use crate::vtable::StaticString;
use crate::vtable::{ExternalString, RopeString, SequenceString, SliceString};
#[doc(inline)]
pub use crate::{
    builder::{CommonJsStringBuilder, Latin1JsStringBuilder, Utf16JsStringBuilder},
    code_point::CodePoint,
    common::StaticJsStrings,
    iter::Iter,
    str::{JsStr, JsStrVariant},
};
use std::marker::PhantomData;
use std::{borrow::Cow, mem::ManuallyDrop};
use std::{
    convert::Infallible,
    hash::{Hash, Hasher},
    ptr::{self, NonNull},
    str::FromStr,
};
use vtable::JsStringVTable;

fn alloc_overflow() -> ! {
    panic!("detected overflow during string allocation")
}

/// Helper function to check if a `char` is trimmable.
pub(crate) const fn is_trimmable_whitespace(c: char) -> bool {
    // The rust implementation of `trim` does not regard the same characters whitespace as
    // ecma standard does.
    //
    // Rust uses \p{White_Space} by default, which also includes:
    // `\u{0085}' (next line)
    // And does not include:
    // '\u{FEFF}' (zero width non-breaking space)
    // Explicit whitespace: https://tc39.es/ecma262/#sec-white-space
    matches!(
        c,
        '\u{0009}' | '\u{000B}' | '\u{000C}' | '\u{0020}' | '\u{00A0}' | '\u{FEFF}' |
    // Unicode Space_Separator category
    '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' |
    // Line terminators: https://tc39.es/ecma262/#sec-line-terminators
    '\u{000A}' | '\u{000D}' | '\u{2028}' | '\u{2029}'
    )
}

/// Helper function to check if a `u8` latin1 character is trimmable.
pub(crate) const fn is_trimmable_whitespace_latin1(c: u8) -> bool {
    // The rust implementation of `trim` does not regard the same characters whitespace as
    // ecma standard does.
    //
    // Rust uses \p{White_Space} by default, which also includes:
    // `\u{0085}' (next line)
    // And does not include:
    // '\u{FEFF}' (zero width non-breaking space)
    // Explicit whitespace: https://tc39.es/ecma262/#sec-white-space
    matches!(
        c,
        0x09 | 0x0B | 0x0C | 0x20 | 0xA0 |
        // Line terminators: https://tc39.es/ecma262/#sec-line-terminators
        0x0A | 0x0D
    )
}

/// Byte offset of [`JsString`]'s embedded `len: usize` field from the raw string pointer.
pub const JS_STRING_LEN_OFFSET: usize = core::mem::offset_of!(JsStringVTable, len);
/// Byte offset of [`JsString`]'s embedded `kind: u8` field from the raw string pointer.
pub const JS_STRING_KIND_OFFSET: usize = core::mem::offset_of!(JsStringVTable, kind);
/// Discriminant byte for inline Latin-1 [`SequenceString`].
pub const JS_STRING_KIND_LATIN1_SEQ: u8 = JsStringKind::Latin1Sequence as u8;
/// Discriminant byte for [`StaticString`].
pub const JS_STRING_KIND_STATIC: u8 = JsStringKind::Static as u8;
/// Byte offset of inline Latin-1 bytes inside [`SequenceString`].
pub const JS_STRING_SEQ_DATA_OFFSET: usize = core::mem::offset_of!(SequenceString<Latin1>, data);
/// Byte offset of `StaticString::latin1_ptr` (`*const u8`, null for UTF-16).
pub const JS_STRING_STATIC_LATIN1_PTR_OFFSET: usize =
    core::mem::offset_of!(StaticString, latin1_ptr);

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(JS_STRING_LEN_OFFSET == 40);
    assert!(JS_STRING_KIND_OFFSET == 48);
    assert!(JS_STRING_KIND_LATIN1_SEQ == 0);
    assert!(JS_STRING_KIND_STATIC == 3);
    assert!(JS_STRING_SEQ_DATA_OFFSET == 64);
    assert!(JS_STRING_STATIC_LATIN1_PTR_OFFSET == 56);
};

/// The length, in code units, from which [`JsString::concat_lazy`] builds a rope instead of
/// copying: below it the copy costs about what the rope node's allocation does.
pub const ROPE_MIN_LEN: usize = 256;

/// Opaque type of a raw string pointer.
#[allow(missing_copy_implementations, missing_debug_implementations)]
pub struct RawJsString {
    // Make this non-send, non-sync, invariant and unconstructable.
    phantom_data: PhantomData<*mut ()>,
}

/// Strings can be represented internally by multiple kinds. This is used to identify
/// the storage kind of string.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum JsStringKind {
    /// A sequential memory slice of Latin1 bytes. See [`SequenceString`].
    Latin1Sequence = 0,

    /// A sequential memory slice of UTF-16 code units. See [`SequenceString`].
    Utf16Sequence = 1,

    /// A slice of an existing string. See [`SliceString`].
    Slice = 2,

    /// A static string that is valid for `'static` lifetime.
    Static = 3,

    /// A lazy concatenation of two strings, flattened on first read. See [`RopeString`].
    Rope = 4,

    /// An externally owned Latin1 or UTF-16 string with a drop hook. See [`ExternalString`].
    External = 5,
}

/// A Latin1 or UTF-16–encoded, reference counted, immutable string.
///
/// This is pretty similar to a <code>[Rc][std::rc::Rc]\<[\[u16\]][slice]\></code>, but without the
/// length metadata associated with the `Rc` fat pointer. Instead, the length of every string is
/// stored on the heap, along with its reference counter and its data.
///
/// The string can be latin1 (stored as a byte for space efficiency) or U16 encoding.
///
/// We define some commonly used string constants in an interner. For these strings, we don't allocate
/// memory on the heap to reduce the overhead of memory allocation and reference counting.
///
/// # Internal representation
///
/// The `ptr` field always points to a structure whose first field is a `JsStringVTable`.
/// This enables uniform vtable dispatch for all string operations without branching.
///
/// Because we ensure this invariant at every construction, we can directly point to this
/// type to allow for better optimization (and simpler code).
#[allow(clippy::module_name_repetitions)]
pub struct JsString {
    /// Pointer to the string data. Always points to a struct whose first field is
    /// `JsStringVTable`.
    ptr: NonNull<JsStringVTable>,
}

// `JsString` should always be thin-pointer sized.
static_assertions::assert_eq_size!(JsString, *const ());

impl<'a> From<&'a JsString> for JsStr<'a> {
    #[inline]
    fn from(value: &'a JsString) -> Self {
        value.as_str()
    }
}

impl<'a> IntoIterator for &'a JsString {
    type Item = u16;
    type IntoIter = Iter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl JsString {
    /// Create an iterator over the [`JsString`].
    #[inline]
    #[must_use]
    pub fn iter(&self) -> Iter<'_> {
        self.as_str().iter()
    }

    /// Create an iterator over overlapping subslices of length size.
    #[inline]
    #[must_use]
    pub fn windows(&self, size: usize) -> Windows<'_> {
        self.as_str().windows(size)
    }

    /// Decodes a [`JsString`] into a [`String`], replacing invalid data with its escaped representation
    /// in 4 digit hexadecimal.
    #[inline]
    #[must_use]
    pub fn to_std_string_escaped(&self) -> String {
        self.display_escaped().to_string()
    }

    /// Decodes a [`JsString`] into a [`String`], replacing invalid data with the
    /// replacement character U+FFFD.
    #[inline]
    #[must_use]
    pub fn to_std_string_lossy(&self) -> String {
        self.display_lossy().to_string()
    }

    /// Whether two [`JsString`]s are the same allocation, and not merely equal strings.
    ///
    /// A caller that derives something from a string — the UTF-16 form of a Latin-1 one, say —
    /// can keep it for the next call on the same allocation: a string's contents never change,
    /// so the same allocation always has the same text, and a clone shares it.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }

    /// Decodes a [`JsString`] into a [`String`], returning an error if the string contains unpaired
    /// surrogates.
    ///
    /// # Errors
    ///
    /// [`FromUtf16Error`][std::string::FromUtf16Error] if it contains any invalid data.
    #[inline]
    pub fn to_std_string(&self) -> Result<String, std::string::FromUtf16Error> {
        self.as_str().to_std_string()
    }

    /// Decodes a [`JsString`] into an iterator of [`Result<String, u16>`], returning surrogates as
    /// errors.
    #[inline]
    #[allow(clippy::missing_panics_doc)]
    pub fn to_std_string_with_surrogates(
        &self,
    ) -> impl Iterator<Item = Result<String, u16>> + use<'_> {
        let mut iter = self.code_points().peekable();

        std::iter::from_fn(move || {
            let cp = iter.next()?;
            let char = match cp {
                CodePoint::Unicode(c) => c,
                CodePoint::UnpairedSurrogate(surr) => return Some(Err(surr)),
            };

            let mut string = String::from(char);

            while let Some(cp) = iter.peek().and_then(|cp| match cp {
                CodePoint::Unicode(c) => Some(*c),
                CodePoint::UnpairedSurrogate(_) => None,
            }) {
                string.push(cp);
                iter.next().expect("iter.peek() ensures that next is Some");
            }

            Some(Ok(string))
        })
    }

    /// Maps the valid segments of an UTF16 string and leaves the unpaired surrogates unchanged.
    #[inline]
    #[must_use]
    pub fn map_valid_segments<F>(&self, mut f: F) -> Self
    where
        F: FnMut(String) -> String,
    {
        let mut text = Vec::new();

        for part in self.to_std_string_with_surrogates() {
            match part {
                Ok(string) => text.extend(f(string).encode_utf16()),
                Err(surr) => text.push(surr),
            }
        }

        Self::from(&text[..])
    }

    /// Gets an iterator of all the Unicode codepoints of a [`JsString`].
    #[inline]
    #[must_use]
    pub fn code_points(&self) -> CodePointsIter<'_> {
        (self.vtable().code_points)(self.ptr)
    }

    /// Get the variant of this string.
    #[inline]
    #[must_use]
    pub fn variant(&self) -> JsStrVariant<'_> {
        self.as_str().variant()
    }

    /// Abstract operation `StringIndexOf ( string, searchValue, fromIndex )`
    ///
    /// Note: Instead of returning an isize with `-1` as the "not found" value, we make use of the
    /// type system and return <code>[Option]\<usize\></code> with [`None`] as the "not found" value.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-stringindexof
    #[inline]
    #[must_use]
    pub fn index_of(&self, search_value: JsStr<'_>, from_index: usize) -> Option<usize> {
        self.as_str().index_of(search_value, from_index)
    }

    /// Abstract operation `CodePointAt( string, position )`.
    ///
    /// The abstract operation `CodePointAt` takes arguments `string` (a String) and `position` (a
    /// non-negative integer) and returns a Record with fields `[[CodePoint]]` (a code point),
    /// `[[CodeUnitCount]]` (a positive integer), and `[[IsUnpairedSurrogate]]` (a Boolean). It
    /// interprets string as a sequence of UTF-16 encoded code points, as described in 6.1.4, and reads
    /// from it a single code point starting with the code unit at index `position`.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-codepointat
    ///
    /// # Panics
    ///
    /// If `position` is smaller than size of string.
    #[inline]
    #[must_use]
    pub fn code_point_at(&self, position: usize) -> CodePoint {
        self.as_str().code_point_at(position)
    }

    /// Abstract operation `StringToNumber ( str )`
    ///
    /// More information:
    /// - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-stringtonumber
    #[inline]
    #[must_use]
    pub fn to_number(&self) -> f64 {
        self.as_str().to_number()
    }

    /// Get the length of the [`JsString`].
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.vtable().len
    }

    /// Return true if the [`JsString`] is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Convert the [`JsString`] into a [`Vec<U16>`].
    #[inline]
    #[must_use]
    pub fn to_vec(&self) -> Vec<u16> {
        self.as_str().to_vec()
    }

    /// Check if the [`JsString`] contains a byte.
    #[inline]
    #[must_use]
    pub fn contains(&self, element: u8) -> bool {
        self.as_str().contains(element)
    }

    /// Trim whitespace from the start and end of the [`JsString`].
    #[inline]
    #[must_use]
    pub fn trim(&self) -> JsString {
        // Calculate both bounds directly to avoid intermediate allocations.
        let (start, end) = match self.variant() {
            JsStrVariant::Latin1(v) => {
                let Some(start) = v.iter().position(|c| !is_trimmable_whitespace_latin1(*c)) else {
                    return StaticJsStrings::EMPTY_STRING;
                };
                let end = v
                    .iter()
                    .rposition(|c| !is_trimmable_whitespace_latin1(*c))
                    .unwrap_or(start);
                (start, end)
            }
            JsStrVariant::Utf16(v) => {
                let Some(start) = v.iter().copied().position(|r| {
                    !char::from_u32(u32::from(r)).is_some_and(is_trimmable_whitespace)
                }) else {
                    return StaticJsStrings::EMPTY_STRING;
                };
                let end = v
                    .iter()
                    .copied()
                    .rposition(|r| {
                        !char::from_u32(u32::from(r)).is_some_and(is_trimmable_whitespace)
                    })
                    .unwrap_or(start);
                (start, end)
            }
        };

        // SAFETY: `position(...)` and `rposition(...)` cannot exceed the length of the string.
        unsafe { Self::slice_unchecked(self, start, end + 1) }
    }

    /// Trim whitespace from the start of the [`JsString`].
    #[inline]
    #[must_use]
    pub fn trim_start(&self) -> JsString {
        let Some(start) = (match self.variant() {
            JsStrVariant::Latin1(v) => v.iter().position(|c| !is_trimmable_whitespace_latin1(*c)),
            JsStrVariant::Utf16(v) => v
                .iter()
                .copied()
                .position(|r| !char::from_u32(u32::from(r)).is_some_and(is_trimmable_whitespace)),
        }) else {
            return StaticJsStrings::EMPTY_STRING;
        };

        // SAFETY: `position(...)` cannot exceed the length of the string.
        unsafe { Self::slice_unchecked(self, start, self.len()) }
    }

    /// Trim whitespace from the end of the [`JsString`].
    #[inline]
    #[must_use]
    pub fn trim_end(&self) -> JsString {
        let Some(end) = (match self.variant() {
            JsStrVariant::Latin1(v) => v.iter().rposition(|c| !is_trimmable_whitespace_latin1(*c)),
            JsStrVariant::Utf16(v) => v
                .iter()
                .copied()
                .rposition(|r| !char::from_u32(u32::from(r)).is_some_and(is_trimmable_whitespace)),
        }) else {
            return StaticJsStrings::EMPTY_STRING;
        };

        // SAFETY: `rposition(...)` cannot exceed the length of the string. `end` is the first
        //         character that is not trimmable, therefore we need to add 1 to it.
        unsafe { Self::slice_unchecked(self, 0, end + 1) }
    }

    /// Returns true if needle is a prefix of the [`JsStr`].
    #[inline]
    #[must_use]
    // We check the size, so this should never panic.
    #[allow(clippy::missing_panics_doc)]
    pub fn starts_with(&self, needle: JsStr<'_>) -> bool {
        self.as_str().starts_with(needle)
    }

    /// Returns `true` if `needle` is a suffix of the [`JsStr`].
    #[inline]
    #[must_use]
    // We check the size, so this should never panic.
    #[allow(clippy::missing_panics_doc)]
    pub fn ends_with(&self, needle: JsStr<'_>) -> bool {
        self.as_str().ends_with(needle)
    }

    /// Get the `u16` code unit at index. This does not parse any characters if there
    /// are pairs, it is simply the index of the `u16` elements.
    #[inline]
    #[must_use]
    pub fn code_unit_at(&self, index: usize) -> Option<u16> {
        self.as_str().get(index)
    }

    /// Get the element at the given index, or [`None`] if the index is out of range.
    #[inline]
    #[must_use]
    pub fn get<I>(&self, index: I) -> Option<JsString>
    where
        I: JsStringSliceIndex,
    {
        index.get(self)
    }

    /// Get the element at the given index, or panic.
    ///
    /// # Panics
    /// If the index returns `None`, this will panic.
    #[inline]
    #[must_use]
    pub fn get_expect<I>(&self, index: I) -> JsString
    where
        I: JsStringSliceIndex,
    {
        index.get(self).expect("Unexpected get()")
    }

    /// Gets a displayable escaped string. This may be faster and has fewer
    /// allocations than `format!("{}", str.to_string_escaped())` when
    /// displaying.
    #[inline]
    #[must_use]
    pub fn display_escaped(&self) -> JsStrDisplayEscaped<'_> {
        JsStrDisplayEscaped::from(self)
    }

    /// Gets a displayable lossy string. This may be faster and has fewer
    /// allocations than `format!("{}", str.to_string_lossy())` when displaying.
    #[inline]
    #[must_use]
    pub fn display_lossy(&self) -> JsStrDisplayLossy<'_> {
        self.as_str().display_lossy()
    }

    /// Get a debug displayable info and metadata for this string.
    #[inline]
    #[must_use]
    pub fn debug_info(&self) -> JsStringDebugInfo<'_> {
        self.into()
    }

    /// Consumes the [`JsString`], returning the internal pointer.
    ///
    /// To avoid a memory leak the pointer must be converted back to a `JsString` using
    /// [`JsString::from_raw`].
    #[inline]
    #[must_use]
    pub fn into_raw(self) -> NonNull<RawJsString> {
        ManuallyDrop::new(self).ptr.cast()
    }

    /// Constructs a `JsString` from the internal pointer.
    ///
    /// The raw pointer must have been previously returned by a call to
    /// [`JsString::into_raw`].
    ///
    /// # Safety
    ///
    /// This function is unsafe because improper use may lead to memory unsafety,
    /// even if the returned `JsString` is never accessed.
    #[inline]
    #[must_use]
    pub const unsafe fn from_raw(ptr: NonNull<RawJsString>) -> Self {
        Self { ptr: ptr.cast() }
    }

    /// Constructs a `JsString` from a reference to a `VTable`.
    ///
    /// # Safety
    ///
    /// This function is unsafe because improper use may lead to memory unsafety,
    /// even if the returned `JsString` is never accessed.
    #[inline]
    #[must_use]
    pub(crate) const unsafe fn from_ptr(ptr: NonNull<JsStringVTable>) -> Self {
        Self { ptr }
    }
}

// `&JsStr<'static>` must always be aligned so it can be tagged.
static_assertions::const_assert!(align_of::<*const JsStr<'static>>() >= 2);

/// Dealing with inner types.
impl JsString {
    /// Check if this is a static string.
    #[inline]
    #[must_use]
    pub fn is_static(&self) -> bool {
        // Check the vtable kind tag
        self.vtable().kind == JsStringKind::Static
    }

    /// Get the vtable for this string.
    #[inline]
    #[must_use]
    const fn vtable(&self) -> &JsStringVTable {
        // SAFETY: All JsString variants have vtable as the first field (embedded directly).
        unsafe { self.ptr.as_ref() }
    }

    /// Create a [`JsString`] from a [`StaticString`] instance. This is assumed that the
    /// static string referenced is available for the duration of the `JsString` instance
    /// returned.
    #[inline]
    #[must_use]
    pub const fn from_static(str: &'static StaticString) -> Self {
        Self {
            ptr: NonNull::from_ref(str).cast(),
        }
    }

    /// Creates a [`JsString`] backed by externally owned Latin-1 bytes, invoking `on_drop` once
    /// the last reference to the string is dropped.
    ///
    /// # Safety
    ///
    /// - If `len > 0`, `ptr` must be non-null and valid for reads of `len` bytes for the entire
    ///   lifetime of the returned [`JsString`], and the bytes must not be mutated.
    #[must_use]
    pub unsafe fn from_external_latin1(
        ptr: *const u8,
        len: usize,
        on_drop: Option<Box<dyn FnOnce()>>,
    ) -> Self {
        let slice = if len == 0 {
            &[]
        } else {
            // SAFETY: guaranteed by caller when `len > 0`.
            unsafe { std::slice::from_raw_parts(ptr, len) }
        };
        // SAFETY: backing slice remains valid until `on_drop` fires.
        unsafe { ExternalString::create(JsStr::latin1(slice), on_drop) }
    }

    /// Creates a [`JsString`] backed by externally owned UTF-16 code units, invoking `on_drop`
    /// once the last reference to the string is dropped.
    ///
    /// # Safety
    ///
    /// - If `len > 0`, `ptr` must be non-null, aligned to `align_of::<u16>()`, and valid for
    ///   reads of `len` `u16` units for the entire lifetime of the returned [`JsString`], and the
    ///   units must not be mutated.
    #[must_use]
    pub unsafe fn from_external_utf16(
        ptr: *const u16,
        len: usize,
        on_drop: Option<Box<dyn FnOnce()>>,
    ) -> Self {
        let slice = if len == 0 {
            &[]
        } else {
            // SAFETY: guaranteed by caller when `len > 0`.
            unsafe { std::slice::from_raw_parts(ptr, len) }
        };
        // SAFETY: backing slice remains valid until `on_drop` fires.
        unsafe { ExternalString::create(JsStr::utf16(slice), on_drop) }
    }

    /// The one-code-unit string of `unit`: when it is Latin-1, as `str[i]`, `charAt` and
    /// `String.fromCharCode` of one unit mostly are, a static string, with no lookup and no
    /// allocation.
    #[inline]
    #[must_use]
    pub fn from_code_unit(unit: u16) -> Self {
        match u8::try_from(unit) {
            Ok(byte) => StaticJsStrings::latin1_char(byte),
            Err(_) => Self::from_slice_skip_interning(JsStr::utf16(&[unit])),
        }
    }

    /// Create a [`JsString`] from an existing `JsString` and start, end
    /// range. `end` is 1 past the last character (or `== data.len()`
    /// for the last character).
    ///
    /// # Safety
    /// It is the responsibility of the caller to ensure:
    ///   - `start` <= `end`. If `start` == `end`, the string is empty.
    ///   - `end` <= `data.len()`.
    #[inline]
    #[must_use]
    pub unsafe fn slice_unchecked(data: &JsString, start: usize, end: usize) -> Self {
        let len = end - start;
        if len == 0 {
            return StaticJsStrings::EMPTY_STRING;
        }
        // Safety: invariant stated by this whole function.
        // A flattened rope is sliced through its flat string, so the slice does not keep the node.
        let data = RopeString::flat_of(data).unwrap_or(data);
        if len == 1 {
            match data.as_str().variant() {
                JsStrVariant::Latin1(bytes) => {
                    // SAFETY: `start < end <= data.len()`.
                    let b = unsafe { *bytes.get_unchecked(start) };
                    return StaticJsStrings::latin1_char(b);
                }
                JsStrVariant::Utf16(units) => {
                    // SAFETY: `start < end <= data.len()`.
                    let u = unsafe { *units.get_unchecked(start) };
                    if let Ok(b) = u8::try_from(u) {
                        return StaticJsStrings::latin1_char(b);
                    }
                }
            }
        }
        // Short Latin-1 slices (2..=16 bytes) are smaller and faster as inline `SequenceString`
        // than an 80-byte `Box<SliceString>` pinning a large parent string with extra RC churn.
        if len <= 16
            && let JsStrVariant::Latin1(bytes) = data.as_str().variant()
        {
            // SAFETY: `start < end <= data.len()`.
            let sub = unsafe { bytes.get_unchecked(start..end) };
            let seq = SequenceString::<Latin1>::allocate(len);
            // SAFETY: `seq` was freshly allocated for `len` bytes and is uniquely owned.
            unsafe {
                ptr::copy_nonoverlapping(sub.as_ptr(), (*seq.as_ptr()).data().cast_mut(), len);
            }
            return Self { ptr: seq.cast() };
        }
        // SAFETY: Same invariant as above.
        let slice = Box::new(unsafe { SliceString::new(data, start, end) });

        Self {
            ptr: NonNull::from(Box::leak(slice)).cast(),
        }
    }

    /// Create a [`JsString`] from an existing `JsString` and start, end
    /// range. Returns None if the start/end is invalid.
    #[inline]
    #[must_use]
    pub fn slice(&self, p1: usize, mut p2: usize) -> JsString {
        if p2 > self.len() {
            p2 = self.len();
        }
        if p1 >= p2 {
            StaticJsStrings::EMPTY_STRING
        } else {
            // SAFETY: We just checked the conditions.
            unsafe { Self::slice_unchecked(self, p1, p2) }
        }
    }

    /// Get the kind of this string (for debugging/introspection).
    #[inline]
    #[must_use]
    pub(crate) fn kind(&self) -> JsStringKind {
        self.vtable().kind
    }

    /// Returns the heap payload size in bytes directly owned by a flat sequence string without
    /// flattening a lazy rope or counting static/slice/external wrappers.
    #[inline]
    #[must_use]
    pub fn flat_heap_bytes(&self) -> usize {
        match self.kind() {
            JsStringKind::Latin1Sequence => self.len(),
            JsStringKind::Utf16Sequence => self.len().saturating_mul(2),
            JsStringKind::Slice
            | JsStringKind::Static
            | JsStringKind::Rope
            | JsStringKind::External => 0,
        }
    }

    /// Get the inner pointer as a reference of type T.
    ///
    /// # Safety
    /// This should only be used when the inner type has been validated via `kind()`.
    /// Using an unvalidated inner type is undefined behaviour.
    #[inline]
    pub(crate) unsafe fn as_inner<T>(&self) -> &T {
        // SAFETY: Caller must ensure the type matches.
        unsafe { self.ptr.cast::<T>().as_ref() }
    }
}

impl JsString {
    /// Obtains the underlying [`&[u16]`][slice] slice of a [`JsString`]
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> JsStr<'_> {
        (self.vtable().as_str)(self.ptr)
    }

    /// Creates a new [`JsString`] from the concatenation of `x` and `y`.
    #[inline]
    #[must_use]
    pub fn concat(x: JsStr<'_>, y: JsStr<'_>) -> Self {
        Self::concat_array(&[x, y])
    }

    /// Creates the concatenation of `x` and `y`, copying nothing when it is long.
    ///
    /// Short results are built like [`JsString::concat`]. From [`ROPE_MIN_LEN`] code units up the
    /// result is a rope that reads the two halves only when its content is first needed, so that
    /// appending to a string in a loop takes linear time overall. Reading the string before every
    /// append (which flattens it) brings the quadratic cost back.
    #[inline]
    #[must_use]
    pub fn concat_lazy(x: &JsString, y: &JsString) -> Self {
        if x.is_empty() {
            return y.clone();
        }
        if y.is_empty() {
            return x.clone();
        }
        let Some(len) = x.len().checked_add(y.len()) else {
            alloc_overflow()
        };
        if len < ROPE_MIN_LEN {
            return Self::concat(x.as_str(), y.as_str());
        }
        RopeString::append_short(x, y, len)
            .unwrap_or_else(|| RopeString::new(x.clone(), y.clone(), len))
    }

    /// Attempts to append `rhs` onto a uniquely-owned `Rope` (`refcount == 1`) in place,
    /// preserving the exact underlying pointer identity on `Ok`.
    ///
    /// # Errors
    ///
    /// Returns `Err(self)` untouched when `self` is shared, not a `Rope`, or cannot be extended
    /// in place.
    #[inline]
    pub fn try_append_str_in_place(self, rhs: JsStr<'_>) -> Result<Self, Self> {
        if rhs.is_empty() {
            return Ok(self);
        }
        let Some(len) = self.len().checked_add(rhs.len()) else {
            alloc_overflow()
        };
        RopeString::try_append_str_in_place(self, rhs, len)
    }

    /// Creates a buffered `Rope` directly from `left` + short `rhs` without an intermediate
    /// unflattened node, so subsequent unique appends mutate the tail buffer in place.
    #[inline]
    #[must_use]
    pub fn new_appended_rope(left: Self, rhs: JsStr<'_>) -> Self {
        if rhs.is_empty() {
            return left;
        }
        if left.is_empty() {
            return Self::from(rhs);
        }
        let Some(len) = left.len().checked_add(rhs.len()) else {
            alloc_overflow()
        };
        RopeString::new_appended(left, rhs, len)
    }

    /// Consumes `x` and appends `rhs`, mutating a uniquely-owned `Rope` buffer in place when
    /// possible (`refcount == 1`), avoiding both `RopeString` node allocation and `Rc` cloning.
    #[inline]
    #[must_use]
    pub fn concat_str_owned(x: Self, rhs: JsStr<'_>) -> Self {
        if rhs.is_empty() {
            return x;
        }
        if x.is_empty() {
            return Self::from(rhs);
        }
        let Some(len) = x.len().checked_add(rhs.len()) else {
            alloc_overflow()
        };
        match RopeString::try_append_str_in_place(x, rhs, len) {
            Ok(mutated) => mutated,
            Err(x) => {
                if len >= 64 && rhs.len() <= 256 {
                    return RopeString::new_appended(x, rhs, len);
                }
                if len < ROPE_MIN_LEN {
                    return Self::concat(x.as_str(), rhs);
                }
                let y = Self::from(rhs);
                RopeString::append_short(&x, &y, len).unwrap_or_else(|| RopeString::new(x, y, len))
            }
        }
    }

    /// Consumes `x` and appends `y`, mutating a uniquely-owned `Rope` buffer in place when
    /// possible (`refcount == 1`).
    #[inline]
    #[must_use]
    pub fn concat_lazy_owned(x: Self, y: &Self) -> Self {
        if y.is_empty() {
            return x;
        }
        if x.is_empty() {
            return y.clone();
        }
        let Some(len) = x.len().checked_add(y.len()) else {
            alloc_overflow()
        };
        if y.len() <= 256 && y.kind() != JsStringKind::Rope {
            return Self::concat_str_owned(x, y.as_str());
        }
        if len < ROPE_MIN_LEN {
            return Self::concat(x.as_str(), y.as_str());
        }
        RopeString::append_short(&x, y, len).unwrap_or_else(|| RopeString::new(x, y.clone(), len))
    }

    /// Creates the concatenation of `x` and the decimal digits of `n`, as `x + n` is in
    /// JavaScript, without building a string for `n` when the result is short.
    #[inline]
    #[must_use]
    pub fn concat_i32(x: &JsString, n: i32) -> Self {
        Self::concat_digits(x, n, false)
    }

    /// Creates the concatenation of the decimal digits of `n` and `x`, as `n + x` is in
    /// JavaScript; see [`JsString::concat_i32`].
    #[inline]
    #[must_use]
    pub fn concat_i32_before(n: i32, x: &JsString) -> Self {
        Self::concat_digits(x, n, true)
    }

    fn concat_digits(x: &JsString, n: i32, digits_first: bool) -> Self {
        let mut buffer = itoa::Buffer::new();
        let digits = buffer.format(n).as_bytes();
        let Some(len) = x.len().checked_add(digits.len()) else {
            alloc_overflow()
        };
        // A rope is never shorter than `ROPE_MIN_LEN`, so below it `x` is read without flattening.
        if len < ROPE_MIN_LEN {
            let digits = JsStr::latin1(digits);
            return if digits_first {
                Self::concat(digits, x.as_str())
            } else {
                Self::concat(x.as_str(), digits)
            };
        }
        let digits = Self::from(n);
        if digits_first {
            Self::concat_lazy(&digits, x)
        } else {
            Self::concat_lazy(x, &digits)
        }
    }

    /// Allocates a Latin-1 [`JsString`] of exact length `len` and initializes its buffer in place
    /// via `fill`, avoiding intermediate heap allocations and extra copies.
    ///
    /// # Safety
    ///
    /// `fill` must initialize all `len` bytes in the provided mutable buffer before returning.
    #[inline]
    #[must_use]
    pub unsafe fn from_latin1_uninit_with<F: FnOnce(&mut [u8])>(len: usize, fill: F) -> Self {
        if len == 0 {
            return StaticJsStrings::EMPTY_STRING;
        }
        if len == 1 {
            let mut b = [0u8; 1];
            fill(&mut b);
            return StaticJsStrings::latin1_char(b[0]);
        }
        let ptr = SequenceString::<Latin1>::allocate(len);
        // SAFETY: `SequenceString::<Latin1>::allocate(len)` allocates a valid writable buffer of
        // `len` bytes at `size_of::<SequenceString<Latin1>>()`. `fill` is required by our safety
        // contract to write all `len` bytes before returning.
        let data = unsafe {
            let start = ptr
                .as_ptr()
                .cast::<u8>()
                .add(size_of::<SequenceString<Latin1>>());
            std::slice::from_raw_parts_mut(start, len)
        };
        fill(data);
        Self { ptr: ptr.cast() }
    }

    /// Creates a new [`JsString`] from the concatenation of every element of
    /// `strings`.
    #[inline]
    #[must_use]
    pub fn concat_array(strings: &[JsStr<'_>]) -> Self {
        let mut latin1_encoding = true;
        let mut full_count = 0usize;
        for string in strings {
            let Some(sum) = full_count.checked_add(string.len()) else {
                alloc_overflow()
            };
            if !string.is_latin1() {
                latin1_encoding = false;
            }
            full_count = sum;
        }
        if full_count == 0 {
            return StaticJsStrings::EMPTY_STRING;
        }
        if full_count == 1 && latin1_encoding {
            for string in strings {
                if let Some(bytes) = string.as_latin1()
                    && let Some(&b) = bytes.first()
                {
                    return StaticJsStrings::latin1_char(b);
                }
            }
        }

        let (ptr, data_offset) = if latin1_encoding {
            let p = SequenceString::<Latin1>::allocate(full_count);
            (p.cast::<u8>(), size_of::<SequenceString<Latin1>>())
        } else {
            let p = SequenceString::<Utf16>::allocate(full_count);
            (p.cast::<u8>(), size_of::<SequenceString<Utf16>>())
        };

        // SAFETY: `allocate_*_seq` guarantees that `ptr` is a valid pointer to a sequence string.
        let mut data = unsafe {
            let seq_ptr = ptr.as_ptr();
            seq_ptr.add(data_offset)
        };
        for &string in strings {
            // SAFETY:
            // The sum of all `count` for each `string` equals `full_count`, and since we're
            // iteratively writing each of them to `data`, `copy_non_overlapping` always stays
            // in-bounds for `count` reads of each string and `full_count` writes to `data`.
            //
            // Each `string` must be properly aligned to be a valid slice, and `data` must be
            // properly aligned by `allocate_seq`.
            //
            // `allocate_seq` must return a valid pointer to newly allocated memory, meaning
            // `ptr` and all `string`s should never overlap.
            unsafe {
                // NOTE: The alignment is checked when we allocate the array.
                #[allow(clippy::cast_ptr_alignment)]
                match (latin1_encoding, string.variant()) {
                    (true, JsStrVariant::Latin1(s)) => {
                        let count = s.len();
                        ptr::copy_nonoverlapping(s.as_ptr(), data.cast::<u8>(), count);
                        data = data.cast::<u8>().add(count).cast::<u8>();
                    }
                    (false, JsStrVariant::Latin1(s)) => {
                        let count = s.len();
                        for (i, byte) in s.iter().enumerate() {
                            *data.cast::<u16>().add(i) = u16::from(*byte);
                        }
                        data = data.cast::<u16>().add(count).cast::<u8>();
                    }
                    (false, JsStrVariant::Utf16(s)) => {
                        let count = s.len();
                        ptr::copy_nonoverlapping(s.as_ptr(), data.cast::<u16>(), count);
                        data = data.cast::<u16>().add(count).cast::<u8>();
                    }
                    (true, JsStrVariant::Utf16(_)) => {
                        unreachable!("Already checked that it's latin1 encoding")
                    }
                }
            }
        }

        Self { ptr: ptr.cast() }
    }

    /// Creates a new [`JsString`] from `data`, without checking if the string is in the interner.
    fn from_slice_skip_interning(string: JsStr<'_>) -> Self {
        let count = string.len();

        // SAFETY:
        // - We read `count = data.len()` elements from `data`, which is within the bounds of the slice.
        // - `allocate_*_seq` must allocate at least `count` elements, which allows us to safely
        //   write at least `count` elements.
        // - `allocate_*_seq` should already take care of the alignment of `ptr`, and `data` must be
        //   aligned to be a valid slice.
        // - `allocate_*_seq` must return a valid pointer to newly allocated memory, meaning `ptr`
        //   and `data` should never overlap.
        unsafe {
            // NOTE: The alignment is checked when we allocate the array.
            #[allow(clippy::cast_ptr_alignment)]
            match string.variant() {
                JsStrVariant::Latin1(s) => {
                    let ptr = SequenceString::<Latin1>::allocate(count);
                    let data = (&raw mut (*ptr.as_ptr()).data)
                        .cast::<<Latin1 as r#type::StringType>::Byte>();
                    ptr::copy_nonoverlapping(s.as_ptr(), data, count);
                    Self { ptr: ptr.cast() }
                }
                JsStrVariant::Utf16(s) => {
                    let ptr = SequenceString::<Utf16>::allocate(count);
                    let data = (&raw mut (*ptr.as_ptr()).data)
                        .cast::<<Utf16 as r#type::StringType>::Byte>();
                    ptr::copy_nonoverlapping(s.as_ptr(), data, count);
                    Self { ptr: ptr.cast() }
                }
            }
        }
    }

    /// Creates a new [`JsString`] from `data`.
    fn from_js_str(string: JsStr<'_>) -> Self {
        if let Some(s) = StaticJsStrings::get_string(&string) {
            return s;
        }
        Self::from_slice_skip_interning(string)
    }

    /// Gets the number of `JsString`s which point to this allocation.
    #[inline]
    #[must_use]
    pub fn refcount(&self) -> Option<usize> {
        (self.vtable().refcount)(self.ptr)
    }
}

impl Clone for JsString {
    #[inline]
    fn clone(&self) -> Self {
        (self.vtable().clone)(self.ptr)
    }
}

impl Default for JsString {
    #[inline]
    fn default() -> Self {
        StaticJsStrings::EMPTY_STRING
    }
}

impl Drop for JsString {
    #[inline]
    fn drop(&mut self) {
        (self.vtable().drop)(self.ptr);
    }
}

impl std::fmt::Debug for JsString {
    #[inline]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("JsString")
            .field(&self.display_escaped().to_string())
            .finish()
    }
}

impl Eq for JsString {}

macro_rules! impl_from_number_for_js_string {
    ($($module: ident => $($ty:ty),+)+) => {
        $(
            $(
                impl From<$ty> for JsString {
                    #[inline]
                    fn from(value: $ty) -> Self {
                        JsString::from_slice_skip_interning(JsStr::latin1(
                            $module::Buffer::new().format(value).as_bytes(),
                        ))
                    }
                }
            )+
        )+
    };
}

impl_from_number_for_js_string!(
    itoa => i8, i16, i32, i64, i128, u8, u16, u32, u64, u128, isize, usize
    ryu_js => f32, f64
);

impl From<&[u16]> for JsString {
    #[inline]
    fn from(s: &[u16]) -> Self {
        JsString::from_js_str(JsStr::utf16(s))
    }
}

impl From<&str> for JsString {
    #[inline]
    fn from(s: &str) -> Self {
        if s.is_ascii() {
            let js_str = JsStr::latin1(s.as_bytes());
            return StaticJsStrings::get_string(&js_str)
                .unwrap_or_else(|| JsString::from_slice_skip_interning(js_str));
        }
        // Non-ASCII but still Latin1-encodable (U+0080..=U+00FF): chars map 1-to-1 to u8.
        if s.chars().all(|c| c as u32 <= 0xFF) {
            let mut bytes = Latin1JsStringBuilder::with_capacity(s.chars().count());
            bytes.extend(s.chars().map(|c| c as u8));
            return StaticJsStrings::get_string(&JsStr::latin1(bytes.as_slice()))
                // SAFETY: 上面已逐字符验证均在 Latin-1 范围内。
                .unwrap_or_else(|| unsafe { bytes.build_as_latin1() });
        }
        // Function.prototype.toString 可能一次转换整段多语言源码。按实际码元数
        // 在最终字符串中编码，避免临时 Vec 反复扩容和向最终缓冲区复制。
        let mut units = Utf16JsStringBuilder::with_capacity(s.encode_utf16().count());
        units.extend(s.encode_utf16());
        units.build()
    }
}

impl From<JsStr<'_>> for JsString {
    #[inline]
    fn from(value: JsStr<'_>) -> Self {
        StaticJsStrings::get_string(&value)
            .unwrap_or_else(|| JsString::from_slice_skip_interning(value))
    }
}

impl From<&[JsString]> for JsString {
    #[inline]
    fn from(value: &[JsString]) -> Self {
        Self::concat_array(&value.iter().map(Self::as_str).collect::<Vec<_>>()[..])
    }
}

impl<const N: usize> From<&[JsString; N]> for JsString {
    #[inline]
    fn from(value: &[JsString; N]) -> Self {
        Self::concat_array(&value.iter().map(Self::as_str).collect::<Vec<_>>()[..])
    }
}

impl From<String> for JsString {
    #[inline]
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl<'a> From<Cow<'a, str>> for JsString {
    #[inline]
    fn from(s: Cow<'a, str>) -> Self {
        match s {
            Cow::Borrowed(s) => s.into(),
            Cow::Owned(s) => s.into(),
        }
    }
}

impl<const N: usize> From<&[u16; N]> for JsString {
    #[inline]
    fn from(s: &[u16; N]) -> Self {
        Self::from(&s[..])
    }
}

impl Hash for JsString {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialOrd for JsStr<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsString {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(&other.as_str())
    }
}

impl PartialEq for JsString {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<JsString> for [u16] {
    #[inline]
    fn eq(&self, other: &JsString) -> bool {
        if self.len() != other.len() {
            return false;
        }
        for (x, y) in self.iter().copied().zip(other.iter()) {
            if x != y {
                return false;
            }
        }
        true
    }
}

impl<const N: usize> PartialEq<JsString> for [u16; N] {
    #[inline]
    fn eq(&self, other: &JsString) -> bool {
        self[..] == *other
    }
}

impl PartialEq<[u16]> for JsString {
    #[inline]
    fn eq(&self, other: &[u16]) -> bool {
        other == self
    }
}

impl<const N: usize> PartialEq<[u16; N]> for JsString {
    #[inline]
    fn eq(&self, other: &[u16; N]) -> bool {
        *self == other[..]
    }
}

impl PartialEq<str> for JsString {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for JsString {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<JsString> for str {
    #[inline]
    fn eq(&self, other: &JsString) -> bool {
        other == self
    }
}

impl PartialEq<JsStr<'_>> for JsString {
    #[inline]
    fn eq(&self, other: &JsStr<'_>) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<JsString> for JsStr<'_> {
    #[inline]
    fn eq(&self, other: &JsString) -> bool {
        other == self
    }
}

impl PartialOrd for JsString {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for JsString {
    type Err = Infallible;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from(s))
    }
}

/// Similar to [`std::ops::RangeBounds`] but custom implemented for getting direct indices.
// TODO: remove [`str::JsSliceIndex`] and rename this when `JsStr` is no more.
pub trait JsStringSliceIndex {
    /// Get the substring (or `None` if outside the string).
    fn get(self, str: &JsString) -> Option<JsString>;
}

macro_rules! impl_js_string_slice_index {
    ($($type:ty),+ $(,)?) => {
        $(
        impl JsStringSliceIndex for $type {
            fn get(self, str: &JsString) -> Option<JsString> {
                let start = match std::ops::RangeBounds::<usize>::start_bound(&self) {
                    std::ops::Bound::Included(start) => *start,
                    std::ops::Bound::Excluded(start) => *start + 1,
                    std::ops::Bound::Unbounded => 0,
                };

                let end = match std::ops::RangeBounds::<usize>::end_bound(&self) {
                    std::ops::Bound::Included(end) => *end + 1,
                    std::ops::Bound::Excluded(end) => *end,
                    std::ops::Bound::Unbounded => str.len(),
                };

                if end > str.len() || start > end {
                    None
                } else {
                    // SAFETY: we just checked the indices.
                    Some(unsafe { JsString::slice_unchecked(str, start, end) })
                }
            }
        }
        )+
    };
}

impl_js_string_slice_index!(
    std::ops::Range<usize>,
    std::ops::RangeInclusive<usize>,
    std::ops::RangeTo<usize>,
    std::ops::RangeToInclusive<usize>,
    std::ops::RangeFrom<usize>,
    std::ops::RangeFull,
);
