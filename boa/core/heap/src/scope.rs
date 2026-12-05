//! Lexical root scopes and rooted local handles: [`Scope`], [`Local`], and [`LocalValue`].

#![forbid(unsafe_code)]

use core::fmt;
use core::marker::PhantomData;
use std::rc::Rc;

use boa_jit_abi::RawValue;

use crate::handle::{Gc, HeapCell, NoGc, Value};
use crate::raw::{CellPtr, RawScopeSlot, ScopeArenaInner};

/// RAII guard popping a [`Scope`] frame on normal return or panic unwind.
pub(crate) struct ScopeGuard(Rc<ScopeArenaInner>, usize);
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        self.0.pop_frame(self.1);
    }
}

/// Active root scope created by [`crate::Heap::scope`]; `'s` prevents handles from escaping.
pub struct Scope<'s>(Rc<ScopeArenaInner>, usize, PhantomData<*mut &'s ()>);

impl<'s> Scope<'s> {
    pub(crate) fn enter(arena: Rc<ScopeArenaInner>) -> (Self, ScopeGuard) {
        let id = arena.push_frame();
        (
            Self(Rc::clone(&arena), id, PhantomData),
            ScopeGuard(arena, id),
        )
    }

    pub(crate) fn heap_id(&self) -> u64 {
        self.0.heap_id
    }

    fn root_raw(&self, raw: RawValue) -> LocalValue<'s> {
        LocalValue(self.0.alloc_slot(self.1, raw), self.heap_id(), PhantomData)
    }

    pub(crate) fn root_cell_ptr<T: HeapCell>(&self, ptr: CellPtr) -> Local<'s, T> {
        let raw = ptr.to_raw_value().expect("live cell fits in 48-bit ptr");
        Local(self.root_raw(raw), PhantomData)
    }

    /// Roots an unrooted [`Gc<'_, T>`] inside this scope, returning a [`Local<'s, T>`].
    #[must_use]
    pub fn root<T: HeapCell>(&self, value: Gc<'_, T>) -> Local<'s, T> {
        Local(self.root_raw(value.to_raw_value()), PhantomData)
    }

    /// Roots an unrooted [`Value<'_>`] inside this scope, returning a [`LocalValue<'s>`].
    #[must_use]
    pub fn root_value(&self, value: Value<'_>) -> LocalValue<'s> {
        self.root_raw(value.raw())
    }

    /// Promotes a [`Local<'s, T>`] into an enclosing `outer` scope so it outlives `self`.
    ///
    /// # Panics
    /// Panics if `outer` or `local` belongs to a different [`crate::Heap`].
    #[must_use]
    pub fn escape<'outer, T: HeapCell>(
        &self,
        outer: &Scope<'outer>,
        local: Local<'s, T>,
    ) -> Local<'outer, T> {
        Local(self.escape_value(outer, local.0), PhantomData)
    }

    /// Promotes a [`LocalValue<'s>`] into an enclosing `outer` scope so it outlives `self`.
    ///
    /// # Panics
    /// Panics if `outer` or `local` belongs to a different [`crate::Heap`].
    #[must_use]
    pub fn escape_value<'outer>(
        &self,
        outer: &Scope<'outer>,
        local: LocalValue<'s>,
    ) -> LocalValue<'outer> {
        assert_eq!(self.heap_id(), outer.heap_id(), "escape across Heaps");
        assert_eq!(self.heap_id(), local.1, "Local wrong Heap");
        outer.root_raw(local.raw())
    }
}

impl fmt::Debug for Scope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Scope(frame={})", self.1)
    }
}

/// Rooted handle to an arbitrary NaN-boxed value kept alive across GC for `'s`.
#[derive(Clone, Copy)]
pub struct LocalValue<'s>(RawScopeSlot, u64, PhantomData<&'s Scope<'s>>);

impl LocalValue<'_> {
    /// Reads this rooted value into an unrooted [`Value<'_>`] bound to `no_gc`.
    ///
    /// # Panics
    /// Panics if `no_gc` comes from a different [`crate::Heap`].
    #[must_use]
    pub fn get(self, no_gc: NoGc<'_>) -> Value<'_> {
        assert_eq!(self.1, no_gc.heap_id(), "LocalValue wrong Heap");
        Value::from_raw_in_window(self.0.get(), no_gc)
    }

    /// Returns the raw [`RawValue`] currently stored in this scope slot.
    #[must_use]
    pub fn raw(self) -> RawValue {
        self.0.get()
    }
}

/// Rooted handle to a heap cell of type `T`, kept alive across GC for the lifetime `'s`.
pub struct Local<'s, T: HeapCell>(LocalValue<'s>, PhantomData<*const T>);

impl<T: HeapCell> Local<'_, T> {
    /// Dereferences this rooted slot into an unrooted [`Gc<'_, T>`] bound to `no_gc`.
    ///
    /// # Panics
    /// Panics if `no_gc` comes from a different [`crate::Heap`].
    #[must_use]
    pub fn get(self, no_gc: NoGc<'_>) -> Gc<'_, T> {
        assert_eq!(self.0.1, no_gc.heap_id(), "Local wrong Heap");
        Gc::from_live(self.cell_ptr(), no_gc)
    }

    /// Returns the current [`CellPtr`] stored in this scope slot.
    ///
    /// # Panics
    /// Panics if the slot does not hold a valid object pointer.
    #[must_use]
    pub fn cell_ptr(self) -> CellPtr {
        CellPtr::from_object_raw_value(self.0.raw()).expect("Local<T> holds object CellPtr")
    }

    pub(crate) const fn heap_id(self) -> u64 {
        self.0.1
    }
}

macro_rules! impl_local_traits {
    ($v:ident, $l:ident) => {
        impl PartialEq for $v<'_> {
            fn eq(&self, o: &Self) -> bool {
                self.1 == o.1 && self.raw() == o.raw()
            }
        }
        impl Eq for $v<'_> {}
        impl fmt::Debug for $v<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("LocalValue").field(&self.raw()).finish()
            }
        }
        impl<T: HeapCell> Clone for $l<'_, T> {
            fn clone(&self) -> Self {
                *self
            }
        }
        impl<T: HeapCell> Copy for $l<'_, T> {}
        impl<T: HeapCell> PartialEq for $l<'_, T> {
            fn eq(&self, o: &Self) -> bool {
                self.0 == o.0
            }
        }
        impl<T: HeapCell> Eq for $l<'_, T> {}
        impl<T: HeapCell> fmt::Debug for $l<'_, T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("Local").field(&self.cell_ptr()).finish()
            }
        }
    };
}
impl_local_traits!(LocalValue, Local);
