use core::any::TypeId;

use boa_heap::{Heap, Trace};
use boa_jit_abi::ObjectFlags;

use crate::JsValue;
use crate::builtins::OrdinaryObject;
use crate::heap::TracedValue;
use crate::object::cell::{
    AccessorPair, ElementsBox, ORDINARY_INOBJECT_SLOTS, alloc_native_cell_in,
    alloc_ordinary_cell_in, cell_header, cell_set_inobject,
};
use crate::object::shape::v2::{PropertyKind, ShapeCell, TempRoot, borrow_descriptors};
use crate::object::shape::{HeapShape, Shape};
use crate::object::slots::SlotArray;
use crate::object::{IndexedProperties, JsObject, NativeObject, cell_to_js_object};

/// Pre-built object template holding a shared [`ShapeCell`] bound to either ordinary or native
/// object layout.
#[derive(Debug, Clone, Trace)]
pub(crate) struct ObjectTemplate {
    shape: HeapShape,
}

impl ObjectTemplate {
    /// Creates an [`ObjectTemplate`] from a rooted [`Shape`] handle.
    #[inline]
    #[must_use]
    pub(crate) fn from_shape(shape: &Shape) -> Self {
        Self {
            shape: shape.to_heap_shape(),
        }
    }

    /// Checks if the template's shape has `prototype`.
    #[inline]
    #[must_use]
    pub(crate) fn has_prototype(&self, prototype: &JsObject) -> bool {
        self.shape.has_prototype(prototype)
    }

    /// Transitions the template to `prototype`.
    pub(crate) fn set_prototype(&mut self, prototype: JsObject, heap: &mut Heap) -> &mut Self {
        self.shape = self
            .shape
            .change_prototype_transition(&Some(prototype), heap);
        self
    }

    /// Returns the underlying [`HeapShape`] of this template.
    #[inline]
    #[must_use]
    pub(crate) const fn shape(&self) -> &HeapShape {
        &self.shape
    }

    /// Instantiates a JS object from this template with empty indexed properties.
    #[must_use]
    pub(crate) fn create_in<T: NativeObject>(
        &self,
        data: T,
        storage: Vec<JsValue>,
        heap: &mut Heap,
    ) -> JsObject {
        self.create_with_indexed_properties_in(data, storage, IndexedProperties::default(), heap)
    }

    /// Instantiates a JS object from this template with prebuilt indexed properties.
    ///
    /// Accessor entries in the template's descriptor table consume two consecutive values
    /// `(get, set)` from `storage` and pack them into a single [`AccessorPair`] cell so every
    /// property occupies exactly 1 slot.
    #[must_use]
    pub(crate) fn create_with_indexed_properties_in<T: NativeObject>(
        &self,
        data: T,
        storage: Vec<JsValue>,
        indexed_properties: IndexedProperties,
        heap: &mut Heap,
    ) -> JsObject {
        let is_ordinary = TypeId::of::<T>() == TypeId::of::<OrdinaryObject>();
        debug_assert_eq!(is_ordinary, self.shape.is_ordinary_kind());

        let shape_root = TempRoot::new(self.shape.cell_ptr());
        let packed = pack_template_values(&shape_root, storage, heap);
        let elem_root = if indexed_properties.is_empty() {
            None
        } else {
            Some(TempRoot::new(ElementsBox::alloc_in(
                indexed_properties,
                heap,
            )))
        };

        let inobj_cap = if is_ordinary {
            ORDINARY_INOBJECT_SLOTS
        } else {
            0
        };
        let out_count = packed.len().saturating_sub(inobj_cap);
        let slots_root = if out_count == 0 {
            None
        } else {
            let cap = u32::try_from(out_count).expect("template slot count fits in u32");
            let arr = SlotArray::alloc_in(cap, heap);
            for (idx, val) in packed[inobj_cap..].iter().enumerate() {
                let idx_u32 = u32::try_from(idx).expect("slot index fits in u32");
                arr.set(idx_u32, val.to_traced());
            }
            Some(TempRoot::new(arr.cell_ptr()))
        };

        let obj_cell = if is_ordinary {
            alloc_ordinary_cell_in(shape_root.cell_ptr(), ObjectFlags::EMPTY, heap)
        } else {
            let vtable = data.internal_methods();
            alloc_native_cell_in(
                shape_root.cell_ptr(),
                ObjectFlags::EMPTY,
                vtable,
                data,
                heap,
            )
        };

        let hdr = cell_header(obj_cell);
        if let Some(ref slots) = slots_root {
            hdr.set_slots(
                obj_cell,
                slots
                    .cell_ptr()
                    .to_raw_value()
                    .expect("SlotArray fits in RawValue"),
            );
        }
        if let Some(ref elems) = elem_root {
            hdr.set_elements(
                obj_cell,
                elems
                    .cell_ptr()
                    .to_raw_value()
                    .expect("ElementsBox fits in RawValue"),
            );
        }
        if is_ordinary {
            for (idx, val) in packed.iter().take(inobj_cap).enumerate() {
                cell_set_inobject(obj_cell, idx, val.to_traced());
            }
        }
        cell_to_js_object(obj_cell)
    }
}

enum PackedSlot {
    Value(JsValue),
    Cell(TempRoot),
}

impl PackedSlot {
    fn to_traced(&self) -> TracedValue {
        match self {
            Self::Value(v) => TracedValue::from_js_value(v.clone()),
            Self::Cell(root) => TracedValue::from_cell_ptr(root.cell_ptr()),
        }
    }
}

fn pack_template_values(
    shape_root: &TempRoot,
    storage: Vec<JsValue>,
    heap: &mut Heap,
) -> Vec<PackedSlot> {
    // SAFETY: `shape_root` keeps the template's `ShapeCell` live.
    let (prop_count, kinds): (usize, Vec<PropertyKind>) = {
        let sc = unsafe { ShapeCell::from_cell(shape_root.cell_ptr()) };
        let count = sc.property_count();
        if count == 0 {
            return Vec::new();
        }
        let desc = borrow_descriptors(sc.descriptors_ptr().expect("shared template descriptors"));
        let entries = desc.snapshot_prefix(count);
        (
            count as usize,
            entries.into_iter().map(|e| e.details.kind).collect(),
        )
    };
    let mut iter = storage.into_iter();
    let mut out = Vec::with_capacity(prop_count);
    for kind in kinds {
        match kind {
            PropertyKind::Data => {
                let v = iter.next().unwrap_or_else(JsValue::undefined);
                out.push(PackedSlot::Value(v));
            }
            PropertyKind::Accessor => {
                let get = iter.next().unwrap_or_else(JsValue::undefined);
                let set = iter.next().unwrap_or_else(JsValue::undefined);
                let pair = AccessorPair::alloc_in(get, set, heap);
                out.push(PackedSlot::Cell(TempRoot::new(pair)));
            }
        }
    }
    debug_assert!(iter.next().is_none());
    out
}
