//! GC tracing trait [`Trace`] and standard implementations for `boa_heap`.

#![forbid(unsafe_code)]

use core::any::TypeId;
use core::cell::{Cell, OnceCell, RefCell};
use core::marker::PhantomData;
use core::num::{
    NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8,
    NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
};
use core::sync::atomic;
use core::time::Duration;
use std::borrow::{Cow, ToOwned};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Instant, SystemTime};

use boa_jit_abi::RawValue;

use crate::gc::Visitor;
use crate::handle::HeapCell;
use crate::member::{HeapValue, Member, WeakMember};
use crate::raw::{
    CellHeader, CellPtr, CellRef, CellShape, WeakSlot, trace_cell_in_place, weak_slot_ref,
};

/// Reports all GC-managed outgoing references held by a heap-traced value.
pub trait Trace {
    /// Visits every GC reference reachable from `self`.
    fn trace(&self, visitor: &mut Visitor);
}

/// Adapter connecting a fixed-size `T: Trace` cell to [`crate::CellKind::trace`].
pub fn trace_cell<T: Trace + 'static>(
    cell: CellRef<'_>,
    expected_shape: &'static CellShape,
    visitor: &mut Visitor,
) {
    if let Some(value) = cell.downcast_ref::<T>(expected_shape) {
        value.trace(visitor);
    }
}

macro_rules! impl_trace {
    (empty: $($ty:ty),* $(,)?) => {
        $(impl Trace for $ty { #[inline] fn trace(&self, _: &mut Visitor) {} })*
    };
    (iter: $($ty:ty),* $(,)?) => {
        $(impl<T: Trace> Trace for $ty {
            #[inline] fn trace(&self, v: &mut Visitor) { for e in self { e.trace(v); } }
        })*
    };
    (direct: $([$($gen:tt)*] $ty:ty => |$s:ident, $v:ident| $body:expr;)*) => {
        $(impl<$($gen)*> Trace for $ty {
            #[inline] fn trace(&self, $v: &mut Visitor) { let $s = self; $body }
        })*
    };
    (tuples: $(($($idx:tt : $name:ident),+));* $(;)?) => {
        $(impl<$($name: Trace),+> Trace for ($($name,)+) {
            #[inline] fn trace(&self, v: &mut Visitor) { $(self.$idx.trace(v);)+ }
        })*
    };
    (fn_one: $ty:ty $(, $arg:ident)*) => {
        impl<Ret $(, $arg)*> Trace for $ty {
            #[inline] fn trace(&self, _: &mut Visitor) {}
        }
    };
    (fn_group:) => {
        impl_trace!(fn_one: extern "Rust" fn() -> Ret);
        impl_trace!(fn_one: extern "C" fn() -> Ret);
        impl_trace!(fn_one: unsafe extern "Rust" fn() -> Ret);
        impl_trace!(fn_one: unsafe extern "C" fn() -> Ret);
    };
    (fn_group: $($arg:ident),+) => {
        impl_trace!(fn_one: extern "Rust" fn($($arg),+) -> Ret, $($arg),+);
        impl_trace!(fn_one: extern "C" fn($($arg),+) -> Ret, $($arg),+);
        impl_trace!(fn_one: extern "C" fn($($arg),+, ...) -> Ret, $($arg),+);
        impl_trace!(fn_one: unsafe extern "Rust" fn($($arg),+) -> Ret, $($arg),+);
        impl_trace!(fn_one: unsafe extern "C" fn($($arg),+) -> Ret, $($arg),+);
        impl_trace!(fn_one: unsafe extern "C" fn($($arg),+, ...) -> Ret, $($arg),+);
    };
    (fns: $(($($arg:ident),*));* $(;)?) => {
        $(impl_trace!(fn_group: $($arg),*);)*
    };
}

impl_trace!(empty:
    (), bool, char, i8, i16, i32, i64, i128, isize,
    u8, u16, u32, u64, u128, usize, f32, f64,
    String, str, Rc<str>, TypeId, Path, PathBuf,
    Instant, SystemTime, Duration, CellHeader,
    NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize,
    NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
);
#[cfg(target_has_atomic = "8")]
impl_trace!(empty: atomic::AtomicBool, atomic::AtomicI8, atomic::AtomicU8);
#[cfg(target_has_atomic = "16")]
impl_trace!(empty: atomic::AtomicI16, atomic::AtomicU16);
#[cfg(target_has_atomic = "32")]
impl_trace!(empty: atomic::AtomicI32, atomic::AtomicU32);
#[cfg(target_has_atomic = "64")]
impl_trace!(empty: atomic::AtomicI64, atomic::AtomicU64);
#[cfg(target_has_atomic = "ptr")]
impl_trace!(empty: atomic::AtomicIsize, atomic::AtomicUsize);

impl_trace!(iter: [T], Vec<T>, VecDeque<T>, BTreeSet<T>, BinaryHeap<T>, LinkedList<T>);
impl_trace!(direct:
    [T: ?Sized] &'static T => |_s, _v| {};
    [T: ?Sized] PhantomData<T> => |_s, _v| {};
    [] RawValue => |s, v| v.visit_raw_value(*s);
    [] CellPtr => |s, v| v.visit_cell(*s);
    [] WeakSlot => |s, v| v.visit_weak_slot(weak_slot_ref(s));
    [T: HeapCell] Member<T> => |s, v| Self::trace(s, v);
    [] HeapValue => |s, v| Self::trace(s, v);
    [T: HeapCell] WeakMember<T> => |s, v| Self::trace(s, v);
    [T: Trace] Option<T> => |s, v| if let Some(x) = s { x.trace(v); };
    [T: Trace, E: Trace] Result<T, E> => |s, v| match s { Ok(x) => x.trace(v), Err(e) => e.trace(v) };
    [T: Trace + ?Sized] Box<T> => |s, v| (**s).trace(v);
    [T: Trace + ?Sized] Cell<T> => |s, v| trace_cell_in_place(s, v);
    [T: Trace + ?Sized] RefCell<T> => |s, v| s.borrow().trace(v);
    [T: Trace] OnceCell<T> => |s, v| if let Some(x) = s.get() { x.trace(v); };
    [T: Trace, const N: usize] [T; N] => |s, v| for e in s { e.trace(v); };
    [T: Trace, S] HashSet<T, S> => |s, v| for e in s { e.trace(v); };
    [K: Trace, V: Trace, S] HashMap<K, V, S> => |s, v| for (k, x) in s { k.trace(v); x.trace(v); };
    [K: Trace, V: Trace] BTreeMap<K, V> => |s, v| for (k, x) in s { k.trace(v); x.trace(v); };
);
impl<T: ToOwned + ?Sized> Trace for Cow<'static, T>
where
    T::Owned: Trace,
{
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        if let Self::Owned(value) = self {
            value.trace(visitor);
        }
    }
}
impl_trace!(tuples:
    (0: T0); (0: T0, 1: T1); (0: T0, 1: T1, 2: T2); (0: T0, 1: T1, 2: T2, 3: T3);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4); (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7, 8: T8);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7, 8: T8, 9: T9);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7, 8: T8, 9: T9, 10: T10);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7, 8: T8, 9: T9, 10: T10, 11: T11);
);
impl_trace!(fns:
    ();
    (A);
    (A, B);
    (A, B, C);
    (A, B, C, D);
    (A, B, C, D, E);
    (A, B, C, D, E, F);
    (A, B, C, D, E, F, G);
    (A, B, C, D, E, F, G, H);
    (A, B, C, D, E, F, G, H, I);
    (A, B, C, D, E, F, G, H, I, J);
    (A, B, C, D, E, F, G, H, I, J, K);
    (A, B, C, D, E, F, G, H, I, J, K, L);
);

#[cfg(feature = "thin-vec")]
impl_trace!(iter: thin_vec::ThinVec<T>);

#[cfg(feature = "arrayvec")]
impl_trace!(direct:
    [T: Trace, const N: usize] arrayvec::ArrayVec<T, N> => |s, v| for e in s { e.trace(v); };
);

#[cfg(feature = "boa_string")]
impl_trace!(empty: boa_string::JsString);

#[cfg(feature = "icu")]
impl_trace!(empty: icu_locale_core::LanguageIdentifier, icu_locale_core::Locale);

#[cfg(feature = "either")]
impl_trace!(direct:
    [L: Trace, R: Trace] either::Either<L, R> => |s, v| match s {
        either::Either::Left(l) => l.trace(v),
        either::Either::Right(r) => r.trace(v),
    };
);
