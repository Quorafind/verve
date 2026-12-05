//! Sized, GC-traceable storage for type-erased closures, coroutines, and callbacks.
//!
//! Public constructors (`NativeFunction::from_closure*`, `NativeCoroutine::from_*`,
//! `SyntheticModuleInitializer::from_*`) do not take `&mut Heap`. They start in the
//! [`DeferredBox::Pending`] state backed by `Rc<Box<T>>` (so pre-heap `Clone` works),
//! and are internalized into a fixed-size [`HeapBox<ErasedStorage<T>>`] via
//! [`DeferredBox::materialize_in`] when placed inside a GC-managed object.

use std::rc::Rc;

use boa_heap::{Heap, Trace, Visitor};

use crate::heap::{HeapBox, RootedBox};

/// Reference-counted wrapper that forwards GC tracing to its pointee.
///
/// Only holds leaf erased closures/coroutines/callbacks whose JS references live in the GC
/// heap, so `Rc` cycles cannot occur.
pub(crate) struct TracedRc<T: Trace + 'static>(Rc<T>);

impl<T: Trace + 'static> TracedRc<T> {
    #[inline]
    pub(crate) fn new(value: T) -> Self {
        Self(Rc::new(value))
    }

    #[inline]
    pub(crate) fn try_unwrap(self) -> Result<T, Self> {
        Rc::try_unwrap(self.0).map_err(Self)
    }
}

impl<T: Trace + 'static> Clone for TracedRc<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: Trace + 'static> std::ops::Deref for TracedRc<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Trace + 'static> Trace for TracedRc<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        (*self.0).trace(visitor);
    }
}

/// Fixed-size in-heap wrapper around a dynamically dispatched `T: Trace + ?Sized`.
#[derive(Trace)]
pub(crate) enum ErasedStorage<T: Trace + ?Sized + 'static> {
    /// Unique ownership extracted from `Pending` with zero extra indirection.
    Owned(Box<T>),
    /// Shared fallback when a pending closure/callback was cloned prior to materialization.
    Shared(TracedRc<Box<T>>),
}

impl<T: Trace + ?Sized + 'static> ErasedStorage<T> {
    #[inline]
    pub(crate) fn as_inner(&self) -> &T {
        match self {
            Self::Owned(boxed) => boxed,
            Self::Shared(shared) => shared,
        }
    }
}

/// Deferred fixed-size heap box for `T: Trace + ?Sized + 'static`.
///
/// Starts in `Pending` before a `&mut Heap` is available and moves into `Heap(HeapBox<...>)`
/// on [`Self::materialize_in`].
#[derive(Trace)]
pub(crate) enum DeferredBox<T: Trace + ?Sized + 'static> {
    Pending(Option<TracedRc<Box<T>>>),
    Heap(HeapBox<ErasedStorage<T>>),
}

impl<T: Trace + ?Sized + 'static> Clone for DeferredBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Pending(rc) => Self::Pending(rc.clone()),
            Self::Heap(boxed) => Self::Heap(boxed.clone()),
        }
    }
}

impl<T: Trace + ?Sized + 'static> DeferredBox<T> {
    /// Creates a pending box without requiring `&mut Heap`.
    #[inline]
    #[must_use]
    pub(crate) fn pending(boxed: Box<T>) -> Self {
        Self::Pending(Some(TracedRc::new(boxed)))
    }

    /// Moves a pending box into `heap` as a fixed-size [`HeapBox<ErasedStorage<T>>`].
    ///
    /// No-op if already materialized.
    #[inline]
    pub(crate) fn materialize_in(&mut self, heap: &mut Heap) {
        if let Self::Pending(slot) = self
            && let Some(rc) = slot.take()
        {
            let storage = match rc.try_unwrap() {
                Ok(boxed) => ErasedStorage::Owned(boxed),
                Err(shared) => ErasedStorage::Shared(shared),
            };
            *self = Self::Heap(HeapBox::new_in(storage, heap));
        }
    }

    /// Borrows the underlying `T`.
    #[inline]
    #[must_use]
    pub(crate) fn as_inner(&self) -> &T {
        match self {
            Self::Pending(Some(rc)) => rc,
            Self::Pending(None) => unreachable!("DeferredBox::materialize_in never leaves None"),
            Self::Heap(boxed) => boxed.as_ref().as_inner(),
        }
    }

    /// Invokes `f` with the underlying `T` while rooting a materialized heap box across the call
    /// and marking it dirty on return so interior-mutable writes trigger the generational barrier.
    #[inline]
    pub(crate) fn call_rooted<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        match self {
            Self::Pending(Some(rc)) => f(rc),
            Self::Pending(None) => unreachable!("DeferredBox::materialize_in never leaves None"),
            Self::Heap(boxed) => {
                let rooted = RootedBox::from_heap_box(boxed);
                let result = f(rooted.as_inner());
                rooted.mark_dirty();
                result
            }
        }
    }
}
