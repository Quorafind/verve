//! Generic GC-managed cell wrapper [`ManagedCell<T>`] with per-type static [`CellShape`].

#![forbid(unsafe_code)]

use core::any::TypeId;
use core::fmt;
use core::mem::{align_of, needs_drop, offset_of, size_of};

use boa_jit_abi::CELL_ALIGN;

use crate::gc::Visitor;
use crate::handle::HeapCell;
use crate::raw::{
    CellHeader, CellKind, CellRef, CellShape, SizeRule, drop_managed_payload, ref_managed_payload,
};
use crate::trace::Trace;

/// Generic fixed-size heap cell wrapping any `T: Trace + 'static` with automatic tracing and drop.
///
/// The leading [`CellHeader`] points to the monomorphized static [`CellShape`] returned by
/// [`managed_shape::<T>()`], eliminating per-type `CellKind` boilerplate for migrated engine types.
#[repr(C)]
pub struct ManagedCell<T: Trace + 'static> {
    header: CellHeader,
    value: T,
}

impl<T: Trace + 'static> ManagedCell<T> {
    /// Wraps `value` in a `ManagedCell<T>` stamped with [`managed_shape::<T>()`].
    ///
    /// # Panics
    ///
    /// Panics if `align_of::<T>() > CELL_ALIGN` (8 bytes).
    #[must_use]
    pub const fn new(value: T) -> Self {
        assert!(
            align_of::<T>() <= CELL_ALIGN,
            "ManagedCell<T> requires align_of::<T>() <= CELL_ALIGN"
        );
        Self {
            header: CellHeader::new(managed_shape::<T>()),
            value,
        }
    }

    /// Returns the leading [`CellHeader`] of this managed cell.
    #[must_use]
    pub const fn header(&self) -> &CellHeader {
        &self.header
    }

    /// Borrows the wrapped value stored inside this managed cell.
    #[must_use]
    pub const fn value(&self) -> &T {
        &self.value
    }

    /// Returns the byte offset of `value` relative to the start of [`ManagedCell<T>`].
    #[must_use]
    pub(crate) const fn value_offset() -> usize {
        offset_of!(Self, value)
    }
}

impl<T: Trace + 'static> HeapCell for ManagedCell<T> {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

impl<T: Trace + 'static> Trace for ManagedCell<T> {
    fn trace(&self, visitor: &mut Visitor) {
        self.value.trace(visitor);
    }
}

impl<T: Trace + fmt::Debug + 'static> fmt::Debug for ManagedCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ManagedCell").field(&self.value).finish()
    }
}

trait ManagedShapeSpec: Trace + 'static {
    const KIND: CellKind;
    const SHAPE: CellShape;
}

impl<T: Trace + 'static> ManagedShapeSpec for T {
    const KIND: CellKind = CellKind {
        name: "ManagedCell",
        size: SizeRule::Fixed(size_of::<ManagedCell<T>>()),
        trace: trace_managed::<T>,
        finalize: if needs_drop::<T>() {
            Some(finalize_managed::<T>)
        } else {
            None
        },
        type_id: TypeId::of::<ManagedCell<T>>,
    };
    const SHAPE: CellShape = CellShape { kind: &Self::KIND };
}

/// Returns the monomorphized static [`CellShape`] descriptor for [`ManagedCell<T>`].
#[must_use]
pub const fn managed_shape<T: Trace + 'static>() -> &'static CellShape {
    &<T as ManagedShapeSpec>::SHAPE
}

fn trace_managed<T: Trace + 'static>(cell: CellRef<'_>, visitor: &mut Visitor) {
    let payload = ref_managed_payload::<T>(cell, ManagedCell::<T>::value_offset());
    payload.trace(visitor);
}

fn finalize_managed<T: Trace + 'static>(cell: CellRef<'_>) {
    drop_managed_payload::<T>(cell, ManagedCell::<T>::value_offset());
}
