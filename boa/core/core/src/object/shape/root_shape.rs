use core::any::TypeId;

use boa_heap::{Heap, Trace};
use boa_jit_abi::{ElementsKind, InstanceType};

use crate::JsValue;
use crate::builtins::{
    Array, DataView, OrdinaryObject, array_buffer::ArrayBuffer, function::OrdinaryFunction,
    map::ordered_map::OrderedMap, typed_array::TypedArray,
};
use crate::object::NativeObject;
use crate::object::cell::{
    ARRAY_BUFFER_INOBJECT_START_WORDS, ARRAY_BUFFER_OBJECT_CELL_KIND, ARRAY_INOBJECT_START_WORDS,
    ARRAY_OBJECT_CELL_KIND, DATA_VIEW_INOBJECT_START_WORDS, DATA_VIEW_OBJECT_CELL_KIND,
    FUNCTION_INOBJECT_START_WORDS, FUNCTION_OBJECT_CELL_KIND, MAP_INOBJECT_START_WORDS,
    MAP_OBJECT_CELL_KIND, NATIVE_INOBJECT_START_WORDS, NATIVE_OBJECT_CELL_KIND,
    ORDINARY_INOBJECT_SLOTS, ORDINARY_INOBJECT_START_WORDS, ORDINARY_OBJECT_CELL_KIND,
    TYPED_ARRAY_INOBJECT_START_WORDS, TYPED_ARRAY_OBJECT_CELL_KIND,
};

use super::HeapShape;
use super::v2::{ShapeCell, TempRoot};

/// Root [`ShapeCell`] family (`ordinary`, `array`, `array_buffer`, `typed_array`, `data_view`,
/// `function`, and `native`) from which all shared transition trees originate.
#[derive(Debug, Clone, Trace)]
pub struct RootShape {
    ordinary: HeapShape,
    array: HeapShape,
    array_buffer: HeapShape,
    typed_array: HeapShape,
    data_view: HeapShape,
    function: HeapShape,
    map: HeapShape,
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
        let mut mk = |k, it, s, c| {
            TempRoot::new(ShapeCell::root_in(
                k,
                it,
                ElementsKind::Empty,
                s,
                c,
                None,
                heap,
            ))
        };
        let ord = mk(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ORDINARY_INOBJECT_START_WORDS,
            ORDINARY_INOBJECT_SLOTS as u16,
        );
        let arr = mk(
            &ARRAY_OBJECT_CELL_KIND,
            InstanceType::Array,
            ARRAY_INOBJECT_START_WORDS,
            0,
        );
        let ab = mk(
            &ARRAY_BUFFER_OBJECT_CELL_KIND,
            InstanceType::ArrayBuffer,
            ARRAY_BUFFER_INOBJECT_START_WORDS,
            0,
        );
        let ta = mk(
            &TYPED_ARRAY_OBJECT_CELL_KIND,
            InstanceType::TypedArray,
            TYPED_ARRAY_INOBJECT_START_WORDS,
            0,
        );
        let dv = mk(
            &DATA_VIEW_OBJECT_CELL_KIND,
            InstanceType::DataView,
            DATA_VIEW_INOBJECT_START_WORDS,
            0,
        );
        let func = mk(
            &FUNCTION_OBJECT_CELL_KIND,
            InstanceType::Function,
            FUNCTION_INOBJECT_START_WORDS,
            0,
        );
        let map = mk(
            &MAP_OBJECT_CELL_KIND,
            InstanceType::Map,
            MAP_INOBJECT_START_WORDS,
            0,
        );
        let nat = mk(
            &NATIVE_OBJECT_CELL_KIND,
            InstanceType::Boxed,
            NATIVE_INOBJECT_START_WORDS,
            0,
        );
        let to_heap = |r: TempRoot| HeapShape::from_cell_ptr(r.cell_ptr());
        Self {
            ordinary: to_heap(ord),
            array: to_heap(arr),
            array_buffer: to_heap(ab),
            typed_array: to_heap(ta),
            data_view: to_heap(dv),
            function: to_heap(func),
            map: to_heap(map),
            native: to_heap(nat),
        }
    }

    /// Root shared shape for [`OrdinaryObjectCell`] instances.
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

    /// Root shared shape for [`FunctionObjectCell`] instances (`OrdinaryFunction`).
    #[inline]
    #[must_use]
    pub(crate) const fn function(&self) -> &HeapShape {
        &self.function
    }

    /// Root shared shape for 56B [`NativeObjectCell`] instances.
    #[inline]
    #[must_use]
    pub(crate) const fn native(&self) -> &HeapShape {
        &self.native
    }

    /// Selects the root shape matching `T`.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn for_type<T: NativeObject>(&self) -> &HeapShape {
        if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            &self.ordinary
        } else if TypeId::of::<T>() == TypeId::of::<Array>() {
            &self.array
        } else if TypeId::of::<T>() == TypeId::of::<ArrayBuffer>() {
            &self.array_buffer
        } else if TypeId::of::<T>() == TypeId::of::<TypedArray>() {
            &self.typed_array
        } else if TypeId::of::<T>() == TypeId::of::<DataView>() {
            &self.data_view
        } else if TypeId::of::<T>() == TypeId::of::<OrdinaryFunction>() {
            &self.function
        } else if TypeId::of::<T>() == TypeId::of::<OrderedMap<JsValue>>() {
            &self.map
        } else {
            &self.native
        }
    }
}
