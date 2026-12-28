//! When `const [key, value] = entry` can skip making `entry`.

use crate::{Context, object::protectors::ProtectorKind};

/// Whether array destructuring of a fresh two-element array into two names runs no user code.
///
/// Backed by the per-realm `ArrayIterator` protector.
#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn entry_destructuring_is_unobservable(context: &Context) -> bool {
    context.protectors().is_intact(ProtectorKind::ArrayIterator)
}
