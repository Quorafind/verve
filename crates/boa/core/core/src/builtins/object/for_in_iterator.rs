//! This module implements the `ForInIterator` object.
//!
//! More information:
//!  - [ECMAScript reference][spec]
//!
//! [spec]: https://tc39.es/ecma262/#sec-for-in-iterator-objects

use crate::{
    Context, JsData, JsResult, JsString, JsValue,
    error::JsNativeError,
    heap::HeapObj,
    object::{
        ErasedObjectData, JsObject, cell_try_borrow, cell_vtable,
        internal_methods::{
            InternalMethodPropertyContext, InternalObjectMethods, ORDINARY_INTERNAL_METHODS,
        },
        prototype::{HeapValidityCell, ensure_valid_cell, existing_valid_cell},
        shape::{HeapShape, ShapeView, v2::TempRoot},
    },
    property::PropertyKey,
};
use boa_heap::{CellPtr, Heap, Trace, mark_dirty_cell};
use rustc_hash::FxHashSet;
use std::collections::VecDeque;

const MAX_PROTO_CHAIN_DEPTH: usize = 1024;

#[inline]
fn has_ordinary_for_in_methods(vtable: &InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(
        vtable.__get_own_property__,
        ORDINARY_INTERNAL_METHODS.__get_own_property__,
    ) && std::ptr::fn_addr_eq(
        vtable.__get_prototype_of__,
        ORDINARY_INTERNAL_METHODS.__get_prototype_of__,
    ) && std::ptr::fn_addr_eq(
        vtable.__own_property_keys__,
        ORDINARY_INTERNAL_METHODS.__own_property_keys__,
    )
}

/// Checks that every prototype in the chain from `direct_proto` uses ordinary enumeration methods
/// and has neither indexed properties nor enumerable string keys.
fn prototype_chain_has_no_enumerable_keys(direct_proto: CellPtr) -> bool {
    let mut current = Some(direct_proto);
    for _ in 0..MAX_PROTO_CHAIN_DEPTH {
        let Some(proto_cell) = current else {
            return true;
        };
        if !has_ordinary_for_in_methods(cell_vtable(proto_cell)) {
            return false;
        }
        let Ok(proto_ref) = cell_try_borrow::<ErasedObjectData>(proto_cell) else {
            return false;
        };
        let proto_props = proto_ref.properties();
        let proto_sv = proto_props.shape();
        if !proto_props.indexed_properties_is_empty() || proto_sv.has_enumerable_string_key() {
            return false;
        }
        current = proto_sv.prototype_ptr();
    }
    false
}

/// Fast-path snapshot for iterating an ordinary object with no indexed properties whose entire
/// ordinary prototype chain has no indexed properties and no enumerable string keys.
///
/// Validates in two comparisons: receiver shape (+ unique count) and the direct prototype's
/// [`HeapValidityCell`].
#[derive(Debug, Clone, Trace)]
struct FastState {
    obj_shape: HeapShape,
    obj_unique_count: u32,
    proto_validity: Option<HeapValidityCell>,
    keys: Vec<JsString>,
    pos: usize,
}

impl FastState {
    fn try_new(obj: &JsObject, heap: Option<&mut Heap>) -> Option<Self> {
        if !has_ordinary_for_in_methods(obj.vtable()) {
            return None;
        }
        let (obj_shape_cell, obj_unique_count, direct_proto, keys) = {
            let obj_ref = obj.try_borrow().ok()?;
            let obj_props = obj_ref.properties();
            if !obj_props.indexed_properties_is_empty() {
                return None;
            }
            let obj_sv = obj_props.shape();
            let direct_proto = obj_sv.prototype_ptr();
            if let Some(proto_cell) = direct_proto
                && !prototype_chain_has_no_enumerable_keys(proto_cell)
            {
                return None;
            }
            let mut keys = Vec::new();
            obj_sv.collect_enumerable_string_keys(&mut keys);
            (
                obj_sv.cell_ptr(),
                obj_sv.unique_property_count(),
                direct_proto,
                keys,
            )
        };

        let Some(proto_cell) = direct_proto else {
            return Some(Self {
                obj_shape: ShapeView::from_cell(obj_shape_cell).to_heap_shape(),
                obj_unique_count,
                proto_validity: None,
                keys,
                pos: 0,
            });
        };

        // 命中时只读取已有标记，不分配堆对象。新建标记可能移动对象，需保留临时根。
        let (obj_shape_cell, validity_cell) = if let Some(valid) = existing_valid_cell(proto_cell) {
            (obj_shape_cell, valid)
        } else {
            let heap = heap?;
            let obj_shape_root = TempRoot::new(obj_shape_cell);
            let proto_root = TempRoot::new(proto_cell);
            let valid = ensure_valid_cell(proto_root.cell_ptr(), heap);
            (obj_shape_root.cell_ptr(), valid)
        };
        Some(Self {
            obj_shape: ShapeView::from_cell(obj_shape_cell).to_heap_shape(),
            obj_unique_count,
            proto_validity: Some(HeapValidityCell::from_cell_ptr(validity_cell)),
            keys,
            pos: 0,
        })
    }

    fn is_still_valid(&self, obj: &HeapObj) -> bool {
        let Ok(obj_ref) = obj.try_borrow() else {
            return false;
        };
        let obj_props = obj_ref.properties();
        let obj_sv = obj_props.shape();
        if !obj_props.indexed_properties_is_empty()
            || !obj_sv.same_heap_shape(&self.obj_shape)
            || obj_sv.unique_property_count() != self.obj_unique_count
        {
            return false;
        }
        self.proto_validity
            .as_ref()
            .is_none_or(HeapValidityCell::is_valid)
    }

    fn next_key(&mut self) -> Option<JsValue> {
        let key = self.keys.get(self.pos)?.clone();
        self.pos += 1;
        Some(JsValue::new(key))
    }
}

/// The `ForInIterator` object represents an iteration over some specific object.
/// It implements the iterator protocol.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#sec-for-in-iterator-objects
#[derive(Debug, Clone, Trace, JsData)]
#[doc(hidden)]
pub struct ForInIterator {
    object: HeapObj,
    fast: Option<FastState>,
    done: bool,
    visited_keys: FxHashSet<JsString>,
    remaining_keys: VecDeque<JsString>,
    object_was_visited: bool,
}

impl ForInIterator {
    fn new(object: JsObject) -> Self {
        Self {
            object: HeapObj::from_js_object(object),
            fast: None,
            done: false,
            visited_keys: FxHashSet::default(),
            remaining_keys: VecDeque::default(),
            object_was_visited: false,
        }
    }

    /// `CreateForInIterator( object )`
    ///
    /// Creates a new iterator over the given object, stepped directly via
    /// [`Stepper::ForIn`](crate::builtins::iterable::Stepper::ForIn) without allocating a `next`
    /// function object or per-step iterator result objects.
    pub(crate) fn create_for_in_iterator(object: JsObject, context: &mut Context) -> JsObject {
        JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().constructors().iterator().prototype(),
            Self::new(object),
            &mut context.heap,
        )
        .upcast()
    }

    /// Transitions an invalidated [`FastState`] into the exact equivalent slow-path state.
    fn deopt_fast(&mut self, fast: &FastState) {
        let next_key = fast.keys.get(fast.pos);
        let shape_keys = fast.obj_shape.keys();
        if shape_keys.is_empty() && !fast.keys.is_empty() {
            for key in &fast.keys[..fast.pos] {
                self.visited_keys.insert(key.clone());
            }
            for key in &fast.keys[fast.pos..] {
                self.remaining_keys.push_back(key.clone());
            }
            self.object_was_visited = true;
            return;
        }
        let mut reached_remaining = false;
        for key in shape_keys {
            let PropertyKey::String(name) = key else {
                continue;
            };
            if !reached_remaining && next_key.is_some_and(|next| next == &name) {
                reached_remaining = true;
            }
            if reached_remaining {
                self.remaining_keys.push_back(name);
            } else {
                self.visited_keys.insert(name);
            }
        }
        self.object_was_visited = true;
    }

    fn install_fast(&mut self, mut fast: FastState, iterator_obj: &JsObject) -> Option<JsValue> {
        if let Some(val) = fast.next_key() {
            self.fast = Some(fast);
            mark_dirty_cell(iterator_obj.cell_ptr());
            Some(val)
        } else {
            self.done = true;
            None
        }
    }

    fn advance_slow(&mut self, context: &mut Context) -> JsResult<Option<JsValue>> {
        let mut object = self.object.to_js_object();
        loop {
            if !self.object_was_visited {
                let skip_terminal = has_ordinary_for_in_methods(object.vtable())
                    && object.try_borrow().is_ok_and(|obj_ref| {
                        let props = obj_ref.properties();
                        let sv = props.shape();
                        sv.prototype().is_none()
                            && props.indexed_properties_is_empty()
                            && !sv.has_enumerable_string_key()
                    });
                if skip_terminal {
                    self.done = true;
                    return Ok(None);
                }

                let keys = object
                    .__own_property_keys__(&mut InternalMethodPropertyContext::new(context))?;
                for k in keys {
                    match k {
                        PropertyKey::String(ref k) => self.remaining_keys.push_back(k.clone()),
                        PropertyKey::Index(i) => self.remaining_keys.push_back(i.get().into()),
                        PropertyKey::Symbol(_) => {}
                    }
                }
                self.object_was_visited = true;
            }
            while let Some(r) = self.remaining_keys.pop_front() {
                if !self.visited_keys.contains(&r)
                    && let Some(desc) = object.__get_own_property__(
                        &PropertyKey::from(r.clone()),
                        &mut InternalMethodPropertyContext::new(context),
                    )?
                {
                    self.visited_keys.insert(r.clone());
                    if desc.expect_enumerable() {
                        return Ok(Some(JsValue::new(r)));
                    }
                }
            }
            let Some(proto) = object.prototype() else {
                self.done = true;
                return Ok(None);
            };
            object = proto;
            self.object = HeapObj::from_js_object(object.clone());
            self.object_was_visited = false;
        }
    }

    /// Advances the `ForInIterator`, returning the next enumerable property key or `None` when
    /// exhausted, without allocating `{ value, done }` result objects.
    pub(crate) fn advance(
        iterator_obj: &JsObject,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let try_init_target = {
            let mut iterator = iterator_obj.downcast_mut::<Self>().ok_or_else(|| {
                JsNativeError::typ().with_message("`this` is not a ForInIterator")
            })?;
            if iterator.done {
                return Ok(None);
            }
            if let Some(mut fast) = iterator.fast.take() {
                if fast.is_still_valid(&iterator.object) {
                    if let Some(val) = fast.next_key() {
                        iterator.fast = Some(fast);
                        return Ok(Some(val));
                    }
                    iterator.done = true;
                    return Ok(None);
                }
                iterator.deopt_fast(&fast);
                None
            } else if !iterator.object_was_visited {
                Some(iterator.object.to_js_object())
            } else {
                None
            }
        };

        // Release `iterator_obj` borrow before allocating a `ValidityCell` on `context.heap`.
        if let Some(target) = try_init_target
            && let Some(fast) = FastState::try_new(&target, Some(&mut context.heap))
        {
            let mut iterator = iterator_obj.downcast_mut::<Self>().ok_or_else(|| {
                JsNativeError::typ().with_message("`this` is not a ForInIterator")
            })?;
            return Ok(iterator.install_fast(fast, iterator_obj));
        }

        let mut iterator = iterator_obj
            .downcast_mut::<Self>()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not a ForInIterator"))?;
        let res = iterator.advance_slow(context);
        drop(iterator);
        mark_dirty_cell(iterator_obj.cell_ptr());
        res
    }

    /// Creates a standard `ForInIterator` for `boa_jit` runtime helpers.
    #[doc(hidden)]
    #[must_use]
    pub fn create_for_in_iterator_jit(object: JsObject, context: &mut Context) -> JsObject {
        Self::create_for_in_iterator(object, context)
    }

    /// Reconstructs a mid-iteration `ForInIterator` during T2 deoptimization, preserving the
    /// exact ECMA-262 `visited_keys` / `remaining_keys` boundary.
    #[doc(hidden)]
    #[must_use]
    pub fn create_for_in_iterator_at(
        object: JsObject,
        visited: Vec<JsString>,
        remaining: Vec<JsString>,
        context: &mut Context,
    ) -> JsObject {
        let mut iter = Self::new(object);
        iter.object_was_visited = true;
        iter.visited_keys.extend(visited);
        iter.remaining_keys.extend(remaining);
        JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            context.intrinsics().constructors().iterator().prototype(),
            iter,
            &mut context.heap,
        )
        .upcast()
    }

    /// Collects `(obj_shape_cell, proto_validity_cell, enumerable_string_keys)` for a plain
    /// non-dictionary ordinary object whose prototype chain has no indexed properties and no
    /// enumerable string keys (used by T2 `for...in` enum-cache lowering).
    #[doc(hidden)]
    pub fn try_collect_fast_for_in_keys(
        obj_cell: CellPtr,
        heap: &mut Heap,
    ) -> Option<(CellPtr, Option<CellPtr>, Vec<JsString>)> {
        if !has_ordinary_for_in_methods(cell_vtable(obj_cell)) {
            return None;
        }
        let (obj_shape_cell, direct_proto, keys) = {
            let obj_ref = cell_try_borrow::<ErasedObjectData>(obj_cell).ok()?;
            let obj_props = obj_ref.properties();
            if !obj_props.indexed_properties_is_empty() {
                return None;
            }
            let obj_sv = obj_props.shape();
            if obj_sv.is_unique() {
                return None;
            }
            let direct_proto = obj_sv.prototype_ptr();
            if let Some(proto_cell) = direct_proto
                && !prototype_chain_has_no_enumerable_keys(proto_cell)
            {
                return None;
            }
            let mut keys = Vec::new();
            obj_sv.collect_enumerable_string_keys(&mut keys);
            (obj_sv.cell_ptr(), direct_proto, keys)
        };
        let Some(proto_cell) = direct_proto else {
            return Some((obj_shape_cell, None, keys));
        };
        if let Some(valid) = existing_valid_cell(proto_cell) {
            return Some((obj_shape_cell, Some(valid), keys));
        }
        let obj_shape_root = TempRoot::new(obj_shape_cell);
        let proto_root = TempRoot::new(proto_cell);
        let valid = ensure_valid_cell(proto_root.cell_ptr(), heap);
        Some((obj_shape_root.cell_ptr(), Some(valid), keys))
    }
}
