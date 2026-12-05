//! `VTable` implementation for [`ExternalString`], backed by externally owned memory.

use std::cell::Cell;
use std::process::abort;
use std::ptr::NonNull;

use crate::iter::CodePointsIter;
use crate::vtable::JsStringVTable;
use crate::{JsStr, JsString, JsStringKind};

/// A string whose backing bytes or UTF-16 code units are owned externally (for example by a
/// Node-API native addon) and released through a drop hook once the last reference goes away.
#[repr(C)]
pub(crate) struct ExternalString {
    /// Embedded `VTable` - must be the first field for vtable dispatch.
    vtable: JsStringVTable,
    inner: JsStr<'static>,
    refcount: Cell<usize>,
    drop_fn: Option<Box<dyn FnOnce()>>,
}

impl ExternalString {
    /// Allocates a new external string referencing `inner` and running `on_drop` when the final
    /// reference is dropped.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that the memory behind `inner` remains valid, immutable, and
    /// properly aligned for the entire lifetime of the returned [`JsString`] (until `on_drop`
    /// runs or the process exits).
    pub(crate) unsafe fn create(
        inner: JsStr<'static>,
        on_drop: Option<Box<dyn FnOnce()>>,
    ) -> JsString {
        let len = inner.len();
        let boxed = Box::new(Self {
            vtable: JsStringVTable {
                clone: external_clone,
                drop: external_drop,
                as_str: external_as_str,
                code_points: external_code_points,
                refcount: external_refcount,
                len,
                kind: JsStringKind::External,
            },
            inner,
            refcount: Cell::new(1),
            drop_fn: on_drop,
        });
        let ptr = NonNull::from(Box::leak(boxed)).cast::<JsStringVTable>();
        // SAFETY: `ExternalString` is `#[repr(C)]` with `vtable` as its first field.
        unsafe { JsString::from_ptr(ptr) }
    }
}

#[inline]
fn external_clone(vtable: NonNull<JsStringVTable>) -> JsString {
    // SAFETY: This is part of the `ExternalString` vtable validated on construction.
    let this: &ExternalString = unsafe { vtable.cast().as_ref() };
    let Some(strong) = this.refcount.get().checked_add(1) else {
        abort();
    };
    this.refcount.set(strong);
    // SAFETY: `vtable` points to a live `ExternalString` with incremented refcount.
    unsafe { JsString::from_ptr(vtable) }
}

#[inline]
fn external_drop(vtable: NonNull<JsStringVTable>) {
    // SAFETY: This is part of the `ExternalString` vtable validated on construction.
    let this: &ExternalString = unsafe { vtable.cast().as_ref() };
    let Some(new) = this.refcount.get().checked_sub(1) else {
        abort();
    };
    this.refcount.set(new);
    if new != 0 {
        return;
    }

    // SAFETY: This is the last reference, so reclaiming the `Box<ExternalString>` is safe.
    let mut boxed = unsafe { Box::from_raw(vtable.cast::<ExternalString>().as_ptr()) };
    if let Some(on_drop) = boxed.drop_fn.take() {
        on_drop();
    }
    drop(boxed);
}

#[inline]
fn external_as_str(vtable: NonNull<JsStringVTable>) -> JsStr<'static> {
    // SAFETY: This is part of the `ExternalString` vtable validated on construction.
    let this: &ExternalString = unsafe { vtable.cast().as_ref() };
    this.inner
}

#[inline]
fn external_code_points(vtable: NonNull<JsStringVTable>) -> CodePointsIter<'static> {
    CodePointsIter::new(external_as_str(vtable))
}

#[inline]
#[allow(clippy::unnecessary_wraps)]
fn external_refcount(vtable: NonNull<JsStringVTable>) -> Option<usize> {
    // SAFETY: This is part of the `ExternalString` vtable validated on construction.
    let this: &ExternalString = unsafe { vtable.cast().as_ref() };
    Some(this.refcount.get())
}
