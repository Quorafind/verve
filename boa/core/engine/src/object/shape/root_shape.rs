use core::any::TypeId;

use boa_heap::{Heap, Trace};
use boa_jit_abi::{ElementsKind, InstanceType};

use crate::builtins::{Array, OrdinaryObject};
use crate::object::NativeObject;
use crate::object::cell::{
    ARRAY_INOBJECT_START_WORDS, ARRAY_OBJECT_CELL_KIND, NATIVE_INOBJECT_START_WORDS,
    NATIVE_OBJECT_CELL_KIND, ORDINARY_INOBJECT_SLOTS, ORDINARY_INOBJECT_START_WORDS,
    ORDINARY_OBJECT_CELL_KIND,
};

use super::HeapShape;
use super::v2::{ShapeCell, TempRoot};

/// Root [`ShapeCell`] triple (`ordinary` for 64B [`OrdinaryObjectCell`], `array` for 40B
/// [`ArrayObjectCell`], and `native` for 56B [`NativeObjectCell`]) from which all shared
/// transition trees originate.
#[derive(Debug, Clone, Trace)]
pub struct RootShape {
    ordinary: HeapShape,
    array: HeapShape,
    native: HeapShape,
}

impl Default for RootShape {
    #[inline]
    fn default() -> Self {
        crate::object::with_fallback_heap(Self::new_in)
    }
}

impl RootShape {
    /// Creates a new [`RootShape`] allocated in `heap`.
    #[inline]
    #[must_use]
    pub fn new_in(heap: &mut Heap) -> Self {
        let ord_root = TempRoot::new(ShapeCell::root_in(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            ORDINARY_INOBJECT_START_WORDS,
            ORDINARY_INOBJECT_SLOTS as u16,
            None,
            heap,
        ));
        let arr_root = TempRoot::new(ShapeCell::root_in(
            &ARRAY_OBJECT_CELL_KIND,
            InstanceType::Array,
            ElementsKind::Empty,
            ARRAY_INOBJECT_START_WORDS,
            0,
            None,
            heap,
        ));
        let native = ShapeCell::root_in(
            &NATIVE_OBJECT_CELL_KIND,
            InstanceType::Boxed,
            ElementsKind::Empty,
            NATIVE_INOBJECT_START_WORDS,
            0,
            None,
            heap,
        );
        Self {
            ordinary: HeapShape::from_cell_ptr(ord_root.cell_ptr()),
            array: HeapShape::from_cell_ptr(arr_root.cell_ptr()),
            native: HeapShape::from_cell_ptr(native),
        }
    }

    /// Root shared shape for 64B [`OrdinaryObjectCell`] instances.
    #[inline]
    #[must_use]
    pub(crate) const fn ordinary(&self) -> &HeapShape {
        &self.ordinary
    }

    /// Root shared shape for 40B [`ArrayObjectCell`] instances.
    #[inline]
    #[must_use]
    pub(crate) const fn array(&self) -> &HeapShape {
        &self.array
    }

    /// Root shared shape for 56B [`NativeObjectCell`] instances.
    #[inline]
    #[must_use]
    pub(crate) const fn native(&self) -> &HeapShape {
        &self.native
    }

    /// Selects the root shape matching `T` (`ordinary` for [`OrdinaryObject`], `array` for
    /// [`Array`], `native` otherwise).
    #[inline]
    #[must_use]
    pub(crate) fn for_type<T: NativeObject>(&self) -> &HeapShape {
        if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            &self.ordinary
        } else if TypeId::of::<T>() == TypeId::of::<Array>() {
            &self.array
        } else {
            &self.native
        }
    }
}
