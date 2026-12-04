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
        JsObject,
        internal_methods::{InternalMethodPropertyContext, ORDINARY_INTERNAL_METHODS},
        shape::HeapShape,
    },
    property::PropertyKey,
};
use boa_heap::Trace;
use rustc_hash::FxHashSet;
use std::collections::VecDeque;

/// Fast-path snapshot for iterating an ordinary object with no indexed properties
/// whose prototype chain ends at `null` or at an ordinary prototype with no enumerable keys
/// (the common `Object.prototype` case).
#[derive(Debug, Clone, Trace)]
struct FastState {
    obj_shape: HeapShape,
    obj_unique_count: u32,
    proto: Option<HeapObj>,
    proto_shape: Option<HeapShape>,
    proto_unique_count: u32,
    keys: Vec<JsString>,
    pos: usize,
}

impl FastState {
    fn try_new(obj: &HeapObj) -> Option<Self> {
        if !std::ptr::eq(obj.vtable(), &raw const ORDINARY_INTERNAL_METHODS) {
            return None;
        }
        let obj_ref = obj.try_borrow().ok()?;
        let obj_props = obj_ref.properties();
        if !obj_props.indexed_properties_is_empty() {
            return None;
        }
        let obj_shape_view = obj_props.shape();
        let obj_shape = obj_shape_view.to_heap_shape();
        let obj_unique_count = obj_shape_view.unique_property_count();
        let proto = obj_shape_view.prototype();

        let (proto_shape, proto_unique_count) = if let Some(ref proto_obj) = proto {
            if !std::ptr::eq(proto_obj.vtable(), &raw const ORDINARY_INTERNAL_METHODS) {
                return None;
            }
            let proto_ref = proto_obj.try_borrow().ok()?;
            let proto_props = proto_ref.properties();
            let proto_sv = proto_props.shape();
            if proto_sv.prototype().is_some()
                || !proto_props.indexed_properties_is_empty()
                || proto_sv.has_enumerable_string_key()
            {
                return None;
            }
            let ps = proto_sv.to_heap_shape();
            let pc = proto_sv.unique_property_count();
            (Some(ps), pc)
        } else {
            (None, 0)
        };

        let mut keys = Vec::new();
        obj_shape_view.collect_enumerable_string_keys(&mut keys);
        Some(Self {
            obj_shape,
            obj_unique_count,
            proto: proto.map(HeapObj::from_js_object),
            proto_shape,
            proto_unique_count,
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
        if let (Some(proto), Some(proto_shape)) = (&self.proto, &self.proto_shape) {
            let Ok(proto_ref) = proto.try_borrow() else {
                return false;
            };
            let proto_props = proto_ref.properties();
            let proto_sv = proto_props.shape();
            if !proto_props.indexed_properties_is_empty()
                || !proto_sv.same_heap_shape(proto_shape)
                || proto_sv.unique_property_count() != self.proto_unique_count
            {
                return false;
            }
        }
        true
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
pub(crate) struct ForInIterator {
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
    ///
    /// More information:
    ///  - [ECMA reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createforiniterator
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
            // Detached old dictionary shape: preserve visited/remaining boundary from cached keys.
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

    /// Steps the `ForInIterator` without running JavaScript, returning `Err(())` if the slow path
    /// (which may invoke traps or allocate prototype walks) is needed.
    #[cfg(feature = "jit")]
    pub(crate) fn advance_quietly(iterator_obj: &JsObject) -> Result<Option<JsValue>, ()> {
        if !iterator_obj.is::<Self>() || iterator_obj.try_borrow_mut().is_err() {
            return Err(());
        }
        let mut guard = iterator_obj.downcast_mut::<Self>().ok_or(())?;
        let iterator = &mut *guard;
        if iterator.done {
            return Ok(None);
        }
        if let Some(ref mut fast) = iterator.fast {
            if !fast.is_still_valid(&iterator.object) {
                return Err(());
            }
            return if fast.pos < fast.keys.len() {
                let key = fast.keys[fast.pos].clone();
                fast.pos += 1;
                Ok(Some(JsValue::new(key)))
            } else {
                iterator.done = true;
                iterator.fast = None;
                Ok(None)
            };
        }
        if !iterator.object_was_visited
            && let Some(mut fast) = FastState::try_new(&iterator.object)
        {
            return if fast.pos < fast.keys.len() {
                let key = fast.keys[fast.pos].clone();
                fast.pos += 1;
                iterator.fast = Some(fast);
                Ok(Some(JsValue::new(key)))
            } else {
                iterator.done = true;
                Ok(None)
            };
        }
        Err(())
    }

    /// Advances the `ForInIterator`, returning the next enumerable property key or `None` when
    /// exhausted, without allocating `{ value, done }` result objects.
    pub(crate) fn advance(
        iterator_obj: &JsObject,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let mut iterator = iterator_obj
            .downcast_mut::<Self>()
            .ok_or_else(|| JsNativeError::typ().with_message("`this` is not a ForInIterator"))?;

        if iterator.done {
            return Ok(None);
        }

        // Continue on fast path if active and unmodified.
        if let Some(mut fast) = iterator.fast.take() {
            if fast.is_still_valid(&iterator.object) {
                return if fast.pos < fast.keys.len() {
                    let key = fast.keys[fast.pos].clone();
                    fast.pos += 1;
                    iterator.fast = Some(fast);
                    Ok(Some(JsValue::new(key)))
                } else {
                    iterator.done = true;
                    Ok(None)
                };
            }
            iterator.deopt_fast(&fast);
        } else if !iterator.object_was_visited
            && let Some(mut fast) = FastState::try_new(&iterator.object)
        {
            return if fast.pos < fast.keys.len() {
                let key = fast.keys[fast.pos].clone();
                fast.pos += 1;
                iterator.fast = Some(fast);
                Ok(Some(JsValue::new(key)))
            } else {
                iterator.done = true;
                Ok(None)
            };
        }

        let mut object = iterator.object.to_js_object();
        loop {
            if !iterator.object_was_visited {
                // Skip scanning the terminal ordinary prototype (typically `Object.prototype`)
                // when it has no indexed properties and no enumerable string keys.
                let skip_terminal =
                    std::ptr::eq(object.vtable(), &raw const ORDINARY_INTERNAL_METHODS)
                        && object.try_borrow().is_ok_and(|obj_ref| {
                            let props = obj_ref.properties();
                            let sv = props.shape();
                            sv.prototype().is_none()
                                && props.indexed_properties_is_empty()
                                && !sv.has_enumerable_string_key()
                        });
                if skip_terminal {
                    iterator.done = true;
                    return Ok(None);
                }

                let keys = object
                    .__own_property_keys__(&mut InternalMethodPropertyContext::new(context))?;
                for k in keys {
                    match k {
                        PropertyKey::String(ref k) => {
                            iterator.remaining_keys.push_back(k.clone());
                        }
                        PropertyKey::Index(i) => {
                            iterator.remaining_keys.push_back(i.get().into());
                        }
                        PropertyKey::Symbol(_) => {}
                    }
                }
                iterator.object_was_visited = true;
            }
            while let Some(r) = iterator.remaining_keys.pop_front() {
                if !iterator.visited_keys.contains(&r)
                    && let Some(desc) = object.__get_own_property__(
                        &PropertyKey::from(r.clone()),
                        &mut InternalMethodPropertyContext::new(context),
                    )?
                {
                    iterator.visited_keys.insert(r.clone());
                    if desc.expect_enumerable() {
                        return Ok(Some(JsValue::new(r)));
                    }
                }
            }
            let proto = object.prototype().clone();
            if let Some(o) = proto {
                object = o;
            } else {
                iterator.done = true;
                return Ok(None);
            }
            iterator.object = HeapObj::from_js_object(object.clone());
            iterator.object_was_visited = false;
        }
    }
}
