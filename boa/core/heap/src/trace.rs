//! GC tracing trait [`Trace`] and standard implementations for `boa_heap`.

#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use core::marker::PhantomData;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use boa_jit_abi::RawValue;

use crate::gc::Visitor;
use crate::handle::HeapCell;
use crate::member::{HeapValue, Member, WeakMember};
use crate::raw::{CellHeader, CellPtr, CellRef, CellShape, WeakSlot, weak_slot_ref};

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
}

impl_trace!(empty:
    (), bool, char, i8, i16, i32, i64, i128, isize,
    u8, u16, u32, u64, u128, usize, f32, f64, String, &'static str, CellHeader,
);
impl_trace!(iter: [T], Vec<T>, VecDeque<T>, BTreeSet<T>);
impl_trace!(direct:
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
    [T: Trace + Copy] Cell<T> => |s, v| s.get().trace(v);
    [T: Trace + ?Sized] RefCell<T> => |s, v| s.borrow().trace(v);
    [T: Trace, const N: usize] [T; N] => |s, v| for e in s { e.trace(v); };
    [T: Trace, S] HashSet<T, S> => |s, v| for e in s { e.trace(v); };
    [K: Trace, V: Trace, S] HashMap<K, V, S> => |s, v| for (k, x) in s { k.trace(v); x.trace(v); };
    [K: Trace, V: Trace] BTreeMap<K, V> => |s, v| for (k, x) in s { k.trace(v); x.trace(v); };
);
impl_trace!(tuples:
    (0: T0); (0: T0, 1: T1); (0: T0, 1: T1, 2: T2); (0: T0, 1: T1, 2: T2, 3: T3);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4); (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6);
    (0: T0, 1: T1, 2: T2, 3: T3, 4: T4, 5: T5, 6: T6, 7: T7);
);
