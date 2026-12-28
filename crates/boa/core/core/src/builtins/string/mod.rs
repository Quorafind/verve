//! Core `String` iterator and ICU normalizers.
//!
//! ECMAScript `String` constructor, prototype methods, and `GetSubstitution` live in `boa_builtins::string`.

use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod string_iterator;
#[doc(hidden)]
pub use string_iterator::StringIterator;

/// Maximum ECMAScript string length (`2^32 - 1` code units).
#[doc(hidden)]
pub const MAX_STRING_LENGTH: usize = u32::MAX as usize;

/// The set of normalizers required for the `String.prototype.normalize` function.
#[derive(Debug)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct StringNormalizers {
    pub nfc: ComposingNormalizer,
    pub nfkc: ComposingNormalizer,
    pub nfd: DecomposingNormalizer,
    pub nfkd: DecomposingNormalizer,
}
