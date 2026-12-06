//! Spec-preserving dense fast paths for higher-order `Array.prototype` methods (`sort`, `map`,
//! `filter`, `reduce`) powered by zero-frame direct T2 callback invocation (JIT v2 J8).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cmp::Ordering;

use boa_heap::{RawValue, ValueTag};

use crate::{
    Context, JsObject, JsResult, JsValue,
    heap::TracedValue,
    object::elements::{Elements, value_to_element_traced},
};
use boa_jit_abi::ElementsKind;

use super::fast::array_species_is_default;
use super::{Array, compare_array_elements, stable_sort_by};

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
use crate::vm::opt::direct::js_value_to_raw_fast;
#[cfg(all(feature = "jit", target_arch = "x86_64"))]
use crate::vm::opt::{DirectT2Batch, DirectT2Callback};

/// Platform-neutral wrapper over [`DirectT2Callback`] (zero-cost no-op without x86-64 JIT).
pub(super) struct FastCallback {
    #[cfg(all(feature = "jit", target_arch = "x86_64"))]
    inner: DirectT2Callback,
}

impl FastCallback {
    #[inline]
    pub(super) fn new(callback: &JsObject) -> Self {
        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            Self {
                inner: DirectT2Callback::new(callback.clone()),
            }
        }
        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let _ = callback;
            Self {}
        }
    }

    #[cfg(all(feature = "jit", target_arch = "x86_64"))]
    #[inline]
    fn begin_batch(&mut self, context: &mut Context) -> Option<DirectT2Batch> {
        self.inner.begin_batch(context)
    }

    #[cfg(all(feature = "jit", target_arch = "x86_64"))]
    #[inline]
    fn begin_batch_with_alloc(&mut self, context: &mut Context) -> Option<DirectT2Batch> {
        self.inner.begin_batch_with_alloc(context)
    }

    #[cfg(all(feature = "jit", target_arch = "x86_64"))]
    #[inline]
    fn note_deopt(&mut self) {
        self.inner.note_deopt();
    }

    #[inline]
    #[cfg_attr(
        not(all(feature = "jit", target_arch = "x86_64")),
        allow(clippy::unused_self)
    )]
    fn call_2_bits(&mut self, a: &JsValue, b: &JsValue, context: &mut Context) -> Option<RawValue> {
        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let ra = js_value_to_raw_fast(a)?;
            let rb = js_value_to_raw_fast(b)?;
            self.inner.try_call_raw_bits(&[ra, rb], context)
        }
        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let _ = (a, b, context);
            None
        }
    }

    #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
    #[inline]
    #[allow(clippy::unused_self)]
    fn call_3(
        &mut self,
        a: &JsValue,
        k: u64,
        arr: &JsObject,
        context: &mut Context,
    ) -> Option<JsValue> {
        let _ = (a, k, arr, context);
        None
    }

    #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
    #[inline]
    #[allow(clippy::unused_self)]
    fn call_4(
        &mut self,
        acc: &JsValue,
        a: &JsValue,
        k: u64,
        arr: &JsObject,
        context: &mut Context,
    ) -> Option<JsValue> {
        let _ = (acc, a, k, arr, context);
        None
    }
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
#[inline]
fn u64_to_raw(k: u64) -> RawValue {
    if let Ok(i) = i32::try_from(k) {
        RawValue::from_i32(i)
    } else {
        #[allow(clippy::cast_precision_loss)]
        RawValue::from_f64(k as f64)
    }
}

#[inline]
fn raw_cmp_ordering(raw: RawValue) -> Option<Ordering> {
    if let Some(i) = raw.as_i32() {
        return Some(i.cmp(&0));
    }
    if let Some(f) = raw.as_f64() {
        return Some(f.partial_cmp(&0.0).unwrap_or(Ordering::Equal));
    }
    None
}

#[inline]
const fn is_unmanaged_primitive(raw: RawValue) -> bool {
    matches!(
        raw.tag(),
        ValueTag::Int32 | ValueTag::Float64 | ValueTag::Bool | ValueTag::Null | ValueTag::Undefined
    )
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
#[inline]
const fn is_non_rc_raw(raw: RawValue) -> bool {
    !matches!(
        raw.tag(),
        ValueTag::String | ValueTag::Symbol | ValueTag::BigInt | ValueTag::Hole
    )
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
#[inline]
fn raw_to_boolean_fast(raw: RawValue) -> Option<bool> {
    match raw.tag() {
        ValueTag::Bool => raw.as_bool(),
        ValueTag::Int32 => raw.as_i32().map(|i| i != 0),
        ValueTag::Float64 => raw.as_f64().map(|f| f != 0.0 && !f.is_nan()),
        ValueTag::Null | ValueTag::Undefined => Some(false),
        _ => None,
    }
}

#[inline]
const fn join_primitive_raw_kind(kind: ElementsKind, raw: RawValue) -> ElementsKind {
    match raw.tag() {
        ValueTag::Int32 => match kind {
            ElementsKind::Empty | ElementsKind::PackedInt32 => ElementsKind::PackedInt32,
            ElementsKind::PackedNumber => ElementsKind::PackedNumber,
            _ => ElementsKind::PackedAny,
        },
        ValueTag::Float64 => match kind {
            ElementsKind::Empty | ElementsKind::PackedInt32 | ElementsKind::PackedNumber => {
                ElementsKind::PackedNumber
            }
            _ => ElementsKind::PackedAny,
        },
        _ => ElementsKind::PackedAny,
    }
}

#[inline]
const fn is_numeric_elements_kind(kind: ElementsKind) -> bool {
    matches!(
        kind,
        ElementsKind::PackedInt32
            | ElementsKind::PackedNumber
            | ElementsKind::HoleyInt32
            | ElementsKind::HoleyNumber
    )
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
enum RawOrJsOut {
    PrimitiveRaws(Vec<RawValue>, ElementsKind),
    /// Pre-allocated GC-rooted `ElementsCell` storing zero-finalizer `HeapString` and primitive
    /// outputs directly without intermediate `Vec<JsValue>` or `JsString` copies.
    HeapElements(crate::object::shape::v2::TempRoot, u32, u32),
    Values(Vec<JsValue>),
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
impl RawOrJsOut {
    fn with_capacity(cap: usize) -> Self {
        Self::PrimitiveRaws(Vec::with_capacity(cap), ElementsKind::Empty)
    }

    fn is_heap_elements(&self) -> bool {
        matches!(self, Self::HeapElements(_, _, _))
    }

    fn ensure_heap_elements(&mut self, total_len: usize, context: &mut Context) {
        if self.is_heap_elements() {
            return;
        }
        let cap = u32::try_from(total_len).expect("dense array length fits in u32");
        let elems = Elements::alloc_in(cap, &mut context.heap);
        let root = crate::object::shape::v2::TempRoot::new(elems.cell_ptr());
        let prev = core::mem::replace(self, Self::HeapElements(root, 0, cap));
        let Self::HeapElements(ref r, ref mut written, _) = *self else {
            unreachable!()
        };
        let target = Elements::from_cell(r.cell_ptr());
        match prev {
            Self::PrimitiveRaws(raws, _) => {
                for (i, raw) in raws.into_iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    target.set_raw(i as u32, TracedValue::from_non_rc_bits(raw.to_bits()));
                    *written += 1;
                }
            }
            Self::Values(vals) => {
                for (i, val) in vals.into_iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    target.set_raw(i as u32, TracedValue::from_js_value(val));
                    *written += 1;
                }
            }
            Self::HeapElements(_, _, _) => unreachable!(),
        }
    }

    #[inline]
    fn push_raw(&mut self, raw: RawValue) {
        match self {
            Self::PrimitiveRaws(raws, kind) if is_unmanaged_primitive(raw) => {
                *kind = join_primitive_raw_kind(*kind, raw);
                raws.push(raw);
            }
            Self::HeapElements(root, written, cap) if is_non_rc_raw(raw) && *written < *cap => {
                Elements::from_cell(root.cell_ptr())
                    .set_raw(*written, TracedValue::from_non_rc_bits(raw.to_bits()));
                *written += 1;
            }
            Self::HeapElements(root, written, cap) if *written < *cap => {
                Elements::from_cell(root.cell_ptr())
                    .set_raw(*written, TracedValue::clone_from_raw(raw));
                *written += 1;
            }
            Self::PrimitiveRaws(_, _) | Self::HeapElements(_, _, _) => {
                let js = TracedValue::clone_from_raw(raw).to_js_value();
                self.promote_to_values().push(js);
            }
            Self::Values(vals) => {
                vals.push(TracedValue::clone_from_raw(raw).to_js_value());
            }
        }
    }

    #[inline]
    fn push_js(&mut self, val: JsValue) {
        match self {
            Self::PrimitiveRaws(raws, kind) => {
                if let Some(raw) = js_value_to_raw_fast(&val)
                    && is_unmanaged_primitive(raw)
                {
                    *kind = join_primitive_raw_kind(*kind, raw);
                    raws.push(raw);
                    return;
                }
                self.promote_to_values().push(val);
            }
            Self::HeapElements(root, written, cap) if *written < *cap => {
                Elements::from_cell(root.cell_ptr())
                    .set_raw(*written, TracedValue::from_js_value(val));
                *written += 1;
            }
            Self::HeapElements(_, _, _) => {
                self.promote_to_values().push(val);
            }
            Self::Values(vals) => vals.push(val),
        }
    }

    #[cold]
    fn promote_to_values(&mut self) -> &mut Vec<JsValue> {
        let vals = match self {
            Self::PrimitiveRaws(raws, _) => raws
                .iter()
                .map(|&r| TracedValue::clone_from_raw(r).to_js_value())
                .collect(),
            Self::HeapElements(root, written, _) => {
                let elems = Elements::from_cell(root.cell_ptr());
                (0..*written)
                    .map(|i| elems.get_js_value(i).unwrap_or_default())
                    .collect()
            }
            Self::Values(vals) => return vals,
        };
        *self = Self::Values(vals);
        match self {
            Self::Values(vals) => vals,
            Self::PrimitiveRaws(_, _) | Self::HeapElements(_, _, _) => unreachable!(),
        }
    }

    fn into_values(self) -> Vec<JsValue> {
        match self {
            Self::PrimitiveRaws(raws, _) => raws
                .into_iter()
                .map(|r| TracedValue::clone_from_raw(r).to_js_value())
                .collect(),
            Self::HeapElements(root, written, _) => {
                let elems = Elements::from_cell(root.cell_ptr());
                (0..written)
                    .map(|i| elems.get_js_value(i).unwrap_or_default())
                    .collect()
            }
            Self::Values(vals) => vals,
        }
    }

    fn into_array(self, context: &mut Context) -> JsValue {
        match self {
            Self::PrimitiveRaws(raws, kind) => {
                let len = u32::try_from(raws.len()).expect("dense array length fits in u32");
                let elems = Elements::from_primitive_raws_in(&raws, &mut context.heap);
                context
                    .vm
                    .realm()
                    .intrinsics()
                    .templates()
                    .array()
                    .create_array_in(len, elems, kind, &mut context.heap)
                    .into()
            }
            Self::HeapElements(root, written, _) => {
                let elems = Some(Elements::from_cell(root.cell_ptr()));
                context
                    .vm
                    .realm()
                    .intrinsics()
                    .templates()
                    .array()
                    .create_array_in(written, elems, ElementsKind::PackedAny, &mut context.heap)
                    .into()
            }
            Self::Values(vals) => Array::create_array_from_list(vals, context).into(),
        }
    }
}

impl Array {
    /// Dense fast path for `Array.prototype.sort` with a JS comparator.
    ///
    /// Returns `Ok(Some(obj))` on fast completion or `Ok(None)` when the receiver is not a plain
    /// dense (packed or holey) array. Falls back per-element on comparator deopt or mutation.
    pub(super) fn sort_dense_fast(
        obj: &JsObject,
        len: u64,
        comparefn: &JsObject,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some((guard, dense_len)) = Self::plain_dense_or_holey_array(obj, context) else {
            return Ok(None);
        };
        if dense_len as u64 != len {
            return Ok(None);
        }
        let kind_before = guard.properties().elements_kind();
        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        if is_numeric_elements_kind(kind_before)
            && let Some(mut raw_items) = copy_dense_present_raws(guard.properties(), dense_len)
        {
            drop(guard);
            let mut fast = FastCallback::new(comparefn);
            let mut batch: Option<DirectT2Batch> = None;
            let mut batch_epoch = u64::MAX;
            stable_sort_by(&mut raw_items, |&x, &y| {
                let cur_epoch = context.heap.stats().collections;
                if batch.is_none() || batch_epoch != cur_epoch {
                    batch = fast.begin_batch(context);
                    batch_epoch = cur_epoch;
                }
                if let Some(b) = batch.as_mut() {
                    if let Some(raw) = b.call_2(x, y)
                        && let Some(ord) = raw_cmp_ordering(raw)
                    {
                        return Ok(ord);
                    }
                    batch = None;
                    fast.note_deopt();
                }
                let x_js = TracedValue::clone_from_raw(x).to_js_value();
                let y_js = TracedValue::clone_from_raw(y).to_js_value();
                compare_array_elements(&x_js, &y_js, Some(comparefn), context)
            })?;
            if raw_items.len() == dense_len
                && write_back_dense_raws_same_kind(obj, kind_before, &raw_items, context)
            {
                return Ok(Some(obj.clone().into()));
            }
            let item_count = raw_items.len();
            for (j, raw) in raw_items.into_iter().enumerate() {
                obj.set(
                    j,
                    TracedValue::clone_from_raw(raw).to_js_value(),
                    true,
                    context,
                )?;
            }
            for j in item_count..dense_len {
                obj.delete_property_or_throw(j, context)?;
            }
            return Ok(Some(obj.clone().into()));
        }

        let Some(mut items) = copy_dense_present_to_vec(guard.properties(), dense_len) else {
            return Ok(None);
        };
        drop(guard);

        let mut fast = FastCallback::new(comparefn);
        stable_sort_by(&mut items, |x, y| {
            match (x.is_undefined(), y.is_undefined()) {
                (true, true) => return Ok(Ordering::Equal),
                (true, false) => return Ok(Ordering::Greater),
                (false, true) => return Ok(Ordering::Less),
                _ => {}
            }
            if let Some(raw) = fast.call_2_bits(x, y, context)
                && let Some(ord) = raw_cmp_ordering(raw)
            {
                return Ok(ord);
            }
            compare_array_elements(x, y, Some(comparefn), context)
        })?;

        if items.len() == dense_len && write_back_dense_same_kind(obj, kind_before, &items, context)
        {
            return Ok(Some(obj.clone().into()));
        }
        let item_count = items.len();
        for (j, item) in items.into_iter().enumerate() {
            obj.set(j, item, true, context)?;
        }
        for j in item_count..dense_len {
            obj.delete_property_or_throw(j, context)?;
        }
        Ok(Some(obj.clone().into()))
    }

    /// Dense fast path for `Array.prototype.map` on a plain dense array with default species.
    pub(super) fn map_dense_fast(
        o: &JsObject,
        len: u64,
        callback: &JsObject,
        this_arg: &JsValue,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        if !o.is_array() || !array_species_is_default(context) || len == 0 {
            return Ok(None);
        }
        let Some((guard, dense_len)) = Self::plain_dense_or_holey_array(o, context) else {
            return Ok(None);
        };
        if dense_len as u64 != len || guard.properties().dense_elements().is_none() {
            return Ok(None);
        }
        drop(guard);

        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let mut out = RawOrJsOut::with_capacity(dense_len);
            let mut fast = FastCallback::new(callback);
            let mut k = 0u64;
            while k < len {
                if let Some((elems, arr_raw, limit)) = dense_elems_for_batch(o, len, context)
                    && let Some(mut batch) = fast.begin_batch_with_alloc(context)
                {
                    if batch.is_alloc_string() && !out.is_heap_elements() {
                        drop(batch);
                        out.ensure_heap_elements(dense_len, context);
                        continue;
                    }
                    let mut hit_hole = false;
                    while k < limit {
                        #[allow(clippy::cast_possible_truncation)]
                        let raw = elems.get_raw(k as u32);
                        if raw.is_hole() {
                            hit_hole = true;
                            break;
                        }
                        if !is_non_rc_raw(raw) {
                            break;
                        }
                        let Some(mapped) = batch.call_3(raw, u64_to_raw(k), arr_raw) else {
                            if !batch.is_tlab_exhausted() {
                                fast.note_deopt();
                            }
                            break;
                        };
                        out.push_raw(mapped);
                        k += 1;
                    }
                    drop(batch);
                    if hit_hole {
                        return finish_map_slow(
                            o,
                            len,
                            k,
                            out.into_values(),
                            callback,
                            this_arg,
                            context,
                        )
                        .map(Some);
                    }
                    if k >= len {
                        break;
                    }
                }
                let Some(k_val) = Self::dense_element_at(o, k) else {
                    return finish_map_slow(
                        o,
                        len,
                        k,
                        out.into_values(),
                        callback,
                        this_arg,
                        context,
                    )
                    .map(Some);
                };
                let mapped =
                    callback.call(this_arg, &[k_val, k.into(), o.clone().into()], context)?;
                out.push_js(mapped);
                k += 1;
            }
            Ok(Some(out.into_array(context)))
        }

        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let mut out = Vec::with_capacity(dense_len);
            let mut fast = FastCallback::new(callback);
            for k in 0..len {
                let Some(k_val) = Self::dense_element_at(o, k) else {
                    return finish_map_slow(o, len, k, out, callback, this_arg, context).map(Some);
                };
                let mapped = if let Some(v) = fast.call_3(&k_val, k, o, context) {
                    v
                } else {
                    callback.call(this_arg, &[k_val, k.into(), o.clone().into()], context)?
                };
                out.push(mapped);
            }
            Ok(Some(Self::create_array_from_list(out, context).into()))
        }
    }

    /// Dense fast path for `Array.prototype.filter` on a plain dense array with default species.
    pub(super) fn filter_dense_fast(
        o: &JsObject,
        len: u64,
        callback: &JsObject,
        this_arg: &JsValue,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        if !o.is_array() || !array_species_is_default(context) || len == 0 {
            return Ok(None);
        }
        let Some((guard, dense_len)) = Self::plain_dense_or_holey_array(o, context) else {
            return Ok(None);
        };
        if dense_len as u64 != len || guard.properties().dense_elements().is_none() {
            return Ok(None);
        }
        drop(guard);

        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let mut out = RawOrJsOut::with_capacity((dense_len / 4).clamp(16, 4096));
            let mut fast = FastCallback::new(callback);
            let mut k = 0u64;
            while k < len {
                if let Some((elems, arr_raw, limit)) = dense_elems_for_batch(o, len, context)
                    && let Some(mut batch) = fast.begin_batch(context)
                {
                    let mut hit_hole = false;
                    while k < limit {
                        #[allow(clippy::cast_possible_truncation)]
                        let raw = elems.get_raw(k as u32);
                        if raw.is_hole() {
                            hit_hole = true;
                            break;
                        }
                        if !is_non_rc_raw(raw) {
                            break;
                        }
                        let Some(res) = batch.call_3(raw, u64_to_raw(k), arr_raw) else {
                            fast.note_deopt();
                            break;
                        };
                        let selected = if let Some(b) = raw_to_boolean_fast(res) {
                            b
                        } else {
                            TracedValue::clone_from_raw(res).to_js_value().to_boolean()
                        };
                        if selected {
                            out.push_raw(raw);
                        }
                        k += 1;
                    }
                    if hit_hole {
                        return finish_filter_slow(
                            o,
                            len,
                            k,
                            out.into_values(),
                            callback,
                            this_arg,
                            context,
                        )
                        .map(Some);
                    }
                    if k >= len {
                        break;
                    }
                }
                let Some(k_val) = Self::dense_element_at(o, k) else {
                    return finish_filter_slow(
                        o,
                        len,
                        k,
                        out.into_values(),
                        callback,
                        this_arg,
                        context,
                    )
                    .map(Some);
                };
                let selected = callback
                    .call(
                        this_arg,
                        &[k_val.clone(), k.into(), o.clone().into()],
                        context,
                    )?
                    .to_boolean();
                if selected {
                    out.push_js(k_val);
                }
                k += 1;
            }
            Ok(Some(out.into_array(context)))
        }

        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let mut out = Vec::new();
            let mut fast = FastCallback::new(callback);
            for k in 0..len {
                let Some(k_val) = Self::dense_element_at(o, k) else {
                    return finish_filter_slow(o, len, k, out, callback, this_arg, context)
                        .map(Some);
                };
                let selected = if let Some(v) = fast.call_3(&k_val, k, o, context) {
                    v.to_boolean()
                } else {
                    callback
                        .call(
                            this_arg,
                            &[k_val.clone(), k.into(), o.clone().into()],
                            context,
                        )?
                        .to_boolean()
                };
                if selected {
                    out.push(k_val);
                }
            }
            Ok(Some(Self::create_array_from_list(out, context).into()))
        }
    }

    /// Dense fast path for `Array.prototype.reduce` on a plain dense array.
    pub(super) fn reduce_dense_fast(
        o: &JsObject,
        len: u64,
        callback: &JsObject,
        initial: Option<&JsValue>,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        if !o.is_array() || len == 0 {
            return Ok(None);
        }
        let Some((guard, dense_len)) = Self::plain_dense_or_holey_array(o, context) else {
            return Ok(None);
        };
        if dense_len as u64 != len || guard.properties().dense_elements().is_none() {
            return Ok(None);
        }
        drop(guard);

        let (mut acc, start_k) = if let Some(init) = initial {
            (init.clone(), 0u64)
        } else {
            let Some(first) = Self::dense_element_at(o, 0) else {
                return Ok(None);
            };
            (first, 1u64)
        };

        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let mut fast = FastCallback::new(callback);
            let mut k = start_k;
            while k < len {
                if let Some(mut acc_raw) = js_value_to_raw_fast(&acc)
                    && let Some((elems, arr_raw, limit)) = dense_elems_for_batch(o, len, context)
                    && let Some(mut batch) = fast.begin_batch(context)
                {
                    let mut advanced = false;
                    while k < limit {
                        #[allow(clippy::cast_possible_truncation)]
                        let elem_raw = elems.get_raw(k as u32);
                        if !is_non_rc_raw(elem_raw) {
                            break;
                        }
                        let Some(next_acc) =
                            batch.call_4(acc_raw, elem_raw, u64_to_raw(k), arr_raw)
                        else {
                            fast.note_deopt();
                            break;
                        };
                        acc_raw = next_acc;
                        advanced = true;
                        k += 1;
                        if !is_non_rc_raw(acc_raw) {
                            break;
                        }
                    }
                    if advanced {
                        acc = TracedValue::clone_from_raw(acc_raw).to_js_value();
                    }
                    if k >= len {
                        break;
                    }
                }
                let val = match Self::dense_element_at(o, k) {
                    Some(v) => Some(v),
                    None => o.try_get(k, context)?,
                };
                let Some(k_val) = val else {
                    k += 1;
                    continue;
                };
                acc = callback.call(
                    &JsValue::undefined(),
                    &[acc, k_val, k.into(), o.clone().into()],
                    context,
                )?;
                k += 1;
            }
            Ok(Some(acc))
        }

        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let mut fast = FastCallback::new(callback);
            for k in start_k..len {
                let val = match Self::dense_element_at(o, k) {
                    Some(v) => Some(v),
                    None => o.try_get(k, context)?,
                };
                let Some(k_val) = val else {
                    continue;
                };
                acc = if let Some(v) = fast.call_4(&acc, &k_val, k, o, context) {
                    v
                } else {
                    callback.call(
                        &JsValue::undefined(),
                        &[acc, k_val, k.into(), o.clone().into()],
                        context,
                    )?
                };
            }
            Ok(Some(acc))
        }
    }
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
#[inline]
fn dense_elems_for_batch(
    o: &JsObject,
    len: u64,
    context: &Context,
) -> Option<(Elements, RawValue, u64)> {
    let (guard, dense_len) = Array::plain_dense_or_holey_array(o, context)?;
    let elems = guard.properties().dense_elements()?;
    let limit = len.min(dense_len as u64).min(u64::from(elems.capacity()));
    let arr_raw = o.cell_ptr().to_raw_value()?;
    Some((elems, arr_raw, limit))
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
fn copy_dense_present_raws(
    props: crate::object::PropertiesView<'_>,
    len: usize,
) -> Option<Vec<RawValue>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let elems = props.dense_elements()?;
    let limit = len.min(elems.capacity() as usize);
    let mut out = Vec::with_capacity(limit);
    for i in 0..limit {
        #[allow(clippy::cast_possible_truncation)]
        let raw = elems.get_raw(i as u32);
        if !raw.is_hole() {
            if !is_unmanaged_primitive(raw) {
                return None;
            }
            out.push(raw);
        }
    }
    Some(out)
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
fn write_back_dense_raws_same_kind(
    obj: &JsObject,
    kind_before: ElementsKind,
    items: &[RawValue],
    context: &Context,
) -> bool {
    let Some((guard, cur_len)) = Array::plain_dense_or_holey_array(obj, context) else {
        return false;
    };
    if cur_len != items.len()
        || !obj.extensible()
        || !obj.array_length_writable()
        || guard.properties().elements_kind() != kind_before
    {
        return false;
    }
    let Some(elems) = guard.properties().dense_elements() else {
        return false;
    };
    if elems.is_cow() || (elems.capacity() as usize) < items.len() {
        return false;
    }
    elems.write_primitive_raws_in_place(items);
    true
}

fn copy_dense_present_to_vec(
    props: crate::object::PropertiesView<'_>,
    len: usize,
) -> Option<Vec<JsValue>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let elems = props.dense_elements()?;
    let limit = len.min(elems.capacity() as usize);
    let mut out = Vec::with_capacity(limit);
    for i in 0..limit {
        #[allow(clippy::cast_possible_truncation)]
        if let Some(val) = elems.get_js_value(i as u32) {
            out.push(val);
        }
    }
    Some(out)
}

fn write_back_dense_same_kind(
    obj: &JsObject,
    kind_before: ElementsKind,
    items: &[JsValue],
    context: &Context,
) -> bool {
    let Some((guard, cur_len)) = Array::plain_dense_or_holey_array(obj, context) else {
        return false;
    };
    if cur_len != items.len()
        || !obj.extensible()
        || !obj.array_length_writable()
        || guard.properties().elements_kind() != kind_before
    {
        return false;
    }
    let Some(elems) = guard.properties().dense_elements() else {
        return false;
    };
    if elems.is_cow() || (elems.capacity() as usize) < items.len() {
        return false;
    }
    for (i, item) in items.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        elems.set_raw(i as u32, value_to_element_traced(item));
    }
    true
}

fn finish_map_slow(
    o: &JsObject,
    len: u64,
    from_k: u64,
    done: Vec<JsValue>,
    callback: &JsObject,
    this_arg: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let a = Array::array_create(len, None, context)?;
    for (i, v) in done.into_iter().enumerate() {
        a.create_data_property_or_throw(i, v, context)?;
    }
    for k in from_k..len {
        if let Some(k_val) = o.try_get(k, context)? {
            let mapped = callback.call(this_arg, &[k_val, k.into(), o.clone().into()], context)?;
            a.create_data_property_or_throw(k, mapped, context)?;
        }
    }
    Ok(a.into())
}

fn finish_filter_slow(
    o: &JsObject,
    len: u64,
    from_k: u64,
    done: Vec<JsValue>,
    callback: &JsObject,
    this_arg: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let a = Array::array_create(0, None, context)?;
    let mut to = 0u32;
    for v in done {
        a.create_data_property_or_throw(to, v, context)?;
        to += 1;
    }
    for k in from_k..len {
        if let Some(element) = o.try_get(k, context)? {
            let selected = callback
                .call(
                    this_arg,
                    &[element.clone(), k.into(), o.clone().into()],
                    context,
                )?
                .to_boolean();
            if selected {
                a.create_data_property_or_throw(to, element, context)?;
                to += 1;
            }
        }
    }
    Ok(a.into())
}
