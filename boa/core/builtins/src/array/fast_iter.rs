//! Spec-preserving dense fast paths for higher-order `Array.prototype` methods (`sort`, `map`,
//! `filter`, `reduce`) powered by zero-frame direct T2 callback invocation (JIT v2 J8).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cmp::Ordering;

use boa_heap::RawValue;
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
use boa_heap::ValueTag;

use boa_core::{
    Context, JsObject, JsResult, JsValue, heap::TracedValue, object::elements::Elements,
    object::elements::value_to_element_traced,
};
use boa_jit_abi::ElementsKind;

use super::fast::array_species_is_default;
use super::{Array, compare_array_elements, stable_sort_by};

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
use boa_core::vm::jit::{
    DirectT2Batch, DirectT2Callback, T2FastRegFn, hooks as jit_hooks, js_value_to_raw_fast,
};

/// Platform-neutral wrapper over [`DirectT2Callback`] (zero-cost no-op without x86-64/AArch64 JIT).
pub(super) struct FastCallback {
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    inner: Option<Box<dyn DirectT2Callback>>,
}

impl FastCallback {
    #[inline]
    pub(super) fn new(callback: &JsObject) -> Self {
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Self {
                inner: (jit_hooks().create_direct_callback)(callback.clone()),
            }
        }
        #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            let _ = callback;
            Self {}
        }
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    fn begin_batch(&mut self, context: &mut Context) -> Option<Box<dyn DirectT2Batch>> {
        self.inner.as_mut()?.begin_batch(context)
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    fn begin_batch_with_alloc(&mut self, context: &mut Context) -> Option<Box<dyn DirectT2Batch>> {
        self.inner.as_mut()?.begin_batch_with_alloc(context)
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    fn note_deopt(&mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.note_deopt();
        }
    }

    #[inline]
    #[cfg_attr(
        not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
        allow(clippy::unused_self)
    )]
    fn call_2_bits(&mut self, a: &JsValue, b: &JsValue, context: &mut Context) -> Option<RawValue> {
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let ra = js_value_to_raw_fast(a)?;
            let rb = js_value_to_raw_fast(b)?;
            self.inner.as_mut()?.try_call_raw_bits(&[ra, rb], context)
        }
        #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            let _ = (a, b, context);
            None
        }
    }

    #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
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

    #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
const fn is_unmanaged_primitive(raw: RawValue) -> bool {
    matches!(
        raw.tag(),
        ValueTag::Int32 | ValueTag::Float64 | ValueTag::Bool | ValueTag::Null | ValueTag::Undefined
    )
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
const fn is_non_rc_raw(raw: RawValue) -> bool {
    !matches!(
        raw.tag(),
        ValueTag::String | ValueTag::Symbol | ValueTag::BigInt | ValueTag::Hole
    )
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
enum RawOrJsOut {
    PrimitiveRaws(Vec<RawValue>, ElementsKind),
    /// Pre-allocated GC-rooted `ElementsCell` storing zero-finalizer `HeapString` and primitive
    /// outputs directly without intermediate `Vec<JsValue>` or `JsString` copies.
    HeapElements(
        boa_core::object::shape::v2::TempRoot,
        u32,
        u32,
        ElementsKind,
    ),
    Values(Vec<JsValue>),
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
impl RawOrJsOut {
    fn with_capacity(cap: usize) -> Self {
        Self::PrimitiveRaws(Vec::with_capacity(cap), ElementsKind::Empty)
    }

    fn is_heap_elements(&self) -> bool {
        matches!(self, Self::HeapElements(_, _, _, _))
    }

    fn ensure_heap_elements(&mut self, total_len: usize, context: &mut Context) {
        if self.is_heap_elements() {
            return;
        }
        let cap = u32::try_from(total_len).expect("dense array length fits in u32");
        let elems = Elements::alloc_in(cap, &mut context.heap);
        let root = boa_core::object::shape::v2::TempRoot::new(elems.cell_ptr());
        let prev = core::mem::replace(self, Self::HeapElements(root, 0, cap, ElementsKind::Empty));
        let Self::HeapElements(ref r, ref mut written, _, ref mut kind) = *self else {
            unreachable!()
        };
        let target = Elements::from_cell(r.cell_ptr());
        match prev {
            Self::PrimitiveRaws(raws, prev_kind) => {
                *kind = prev_kind;
                for (i, raw) in raws.into_iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    target.set_raw_primitive_fast(i as u32, raw);
                    *written += 1;
                }
            }
            Self::Values(vals) => {
                *kind = ElementsKind::PackedAny;
                for (i, val) in vals.into_iter().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    target.set_raw(i as u32, TracedValue::from_js_value(val));
                    *written += 1;
                }
            }
            Self::HeapElements(_, _, _, _) => unreachable!(),
        }
    }

    #[inline]
    fn push_raw(&mut self, raw: RawValue) {
        match self {
            Self::PrimitiveRaws(raws, kind) if is_unmanaged_primitive(raw) => {
                *kind = join_primitive_raw_kind(*kind, raw);
                raws.push(raw);
            }
            Self::HeapElements(root, written, cap, kind) if *written < *cap => {
                if is_unmanaged_primitive(raw) {
                    *kind = join_primitive_raw_kind(*kind, raw);
                    Elements::from_cell(root.cell_ptr()).set_raw_primitive_fast(*written, raw);
                } else if is_non_rc_raw(raw) {
                    *kind = ElementsKind::PackedAny;
                    Elements::from_cell(root.cell_ptr())
                        .set_raw(*written, TracedValue::from_non_rc_bits(raw.to_bits()));
                } else {
                    *kind = ElementsKind::PackedAny;
                    Elements::from_cell(root.cell_ptr())
                        .set_raw(*written, TracedValue::clone_from_raw(raw));
                }
                *written += 1;
            }
            Self::PrimitiveRaws(_, _) | Self::HeapElements(_, _, _, _) => {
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
            Self::HeapElements(root, written, cap, kind) if *written < *cap => {
                if let Some(raw) = js_value_to_raw_fast(&val)
                    && is_unmanaged_primitive(raw)
                {
                    *kind = join_primitive_raw_kind(*kind, raw);
                    Elements::from_cell(root.cell_ptr()).set_raw_primitive_fast(*written, raw);
                } else {
                    *kind = ElementsKind::PackedAny;
                    Elements::from_cell(root.cell_ptr())
                        .set_raw(*written, TracedValue::from_js_value(val));
                }
                *written += 1;
            }
            Self::HeapElements(_, _, _, _) => {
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
            Self::HeapElements(root, written, _, _) => {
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
            Self::PrimitiveRaws(_, _) | Self::HeapElements(_, _, _, _) => unreachable!(),
        }
    }

    fn into_values(self) -> Vec<JsValue> {
        match self {
            Self::PrimitiveRaws(raws, _) => raws
                .into_iter()
                .map(|r| TracedValue::clone_from_raw(r).to_js_value())
                .collect(),
            Self::HeapElements(root, written, _, _) => {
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
            Self::HeapElements(root, written, _, kind) => {
                let elems = Some(Elements::from_cell(root.cell_ptr()));
                let final_kind = if written == 0 {
                    ElementsKind::Empty
                } else {
                    kind
                };
                context
                    .vm
                    .realm()
                    .intrinsics()
                    .templates()
                    .array()
                    .create_array_in(written, elems, final_kind, &mut context.heap)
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
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if is_numeric_elements_kind(kind_before) {
            let mut fast = FastCallback::new(comparefn);
            // Zero-copy in-place fast path when receiver is a non-COW numeric array (packed or
            // full holey without holes/undefined) and comparator has a `fast_reg` T2 entry.
            let can_sort_in_place = obj.extensible()
                && obj.array_length_writable()
                && guard
                    .properties()
                    .dense_elements()
                    .is_some_and(|e| !e.is_cow() && (e.capacity() as usize) >= dense_len);
            if can_sort_in_place {
                let elems = guard
                    .properties()
                    .dense_elements()
                    .expect("verified dense elements");
                let all_numeric = !kind_before.is_holey()
                    || (0..dense_len).all(|i| {
                        #[allow(clippy::cast_possible_truncation)]
                        let r = elems.get_raw(i as u32);
                        matches!(r.tag(), ValueTag::Int32 | ValueTag::Float64)
                    });
                drop(guard);
                if all_numeric
                    && let Some(mut batch) = fast.begin_batch(context)
                    && let Some((func, jcx_ptr, env_bits)) = batch.fast_reg_2_parts()
                {
                    // SAFETY: `elems` is a live non-COW numeric `ElementsCell` with
                    // `capacity >= dense_len` and every slot in `0..dense_len` verified Int32/Float64;
                    // `func` is pure read-only (zero GC, zero mutation).
                    let slice = unsafe { elems.as_primitive_raws_mut(dense_len) };
                    let in_place_res = try_stable_sort_raw_fast_reg(slice, func, jcx_ptr, env_bits);
                    drop(batch);
                    match in_place_res {
                        Ok(()) => return Ok(Some(obj.clone().into())),
                        Err(fallback_items) => {
                            fast.note_deopt();
                            let mut raw_items = fallback_items;
                            sort_raw_items_general(&mut raw_items, &mut fast, comparefn, context)?;
                            if raw_items.len() == dense_len
                                && write_back_dense_raws_same_kind(
                                    obj,
                                    kind_before,
                                    &raw_items,
                                    context,
                                )
                            {
                                return Ok(Some(obj.clone().into()));
                            }
                            return finish_raw_sort_writeback(obj, dense_len, raw_items, context);
                        }
                    }
                }
                // Comparator not yet T2-compiled or array contains holes/undefined: copy present elements once.
                let Some((guard2, _)) = Self::plain_dense_or_holey_array(obj, context) else {
                    return Ok(None);
                };
                if let Some(mut raw_items) = copy_dense_present_raws(guard2.properties(), dense_len)
                {
                    drop(guard2);
                    sort_raw_items_general(&mut raw_items, &mut fast, comparefn, context)?;
                    if raw_items.len() == dense_len
                        && write_back_dense_raws_same_kind(obj, kind_before, &raw_items, context)
                    {
                        return Ok(Some(obj.clone().into()));
                    }
                    return finish_raw_sort_writeback(obj, dense_len, raw_items, context);
                }
                return Ok(None);
            }
            if let Some(mut raw_items) = copy_dense_present_raws(guard.properties(), dense_len) {
                drop(guard);
                sort_raw_items_general(&mut raw_items, &mut fast, comparefn, context)?;
                if raw_items.len() == dense_len
                    && write_back_dense_raws_same_kind(obj, kind_before, &raw_items, context)
                {
                    return Ok(Some(obj.clone().into()));
                }
                return finish_raw_sort_writeback(obj, dense_len, raw_items, context);
            }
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

        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let mut out = if dense_len >= 1024 {
                let mut o_buf = RawOrJsOut::with_capacity(0);
                o_buf.ensure_heap_elements(dense_len, context);
                o_buf
            } else {
                RawOrJsOut::with_capacity(dense_len)
            };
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
                    if !batch.is_alloc_string()
                        && let Some((func, jcx_ptr, env_bits, uses_env)) = batch.fast_reg_3_parts()
                        && let RawOrJsOut::HeapElements(
                            ref root,
                            ref mut written,
                            cap,
                            ref mut kind,
                        ) = out
                        && (*written as usize) + (limit - k) as usize <= cap as usize
                    {
                        let out_elems = Elements::from_cell(root.cell_ptr());
                        let third = if uses_env {
                            env_bits
                        } else {
                            arr_raw.to_bits()
                        };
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
                            // SAFETY: `func` is a verified pure read-only `T2FastRegFn` leaf entry.
                            let bits = unsafe {
                                func(jcx_ptr, raw.to_bits(), u64_to_raw(k).to_bits(), third)
                            };
                            if bits == boa_jit_abi::HOLE_BITS {
                                fast.note_deopt();
                                break;
                            }
                            let mapped = RawValue::from_bits(bits);
                            if !is_unmanaged_primitive(mapped) {
                                out.push_raw(mapped);
                                k += 1;
                                break;
                            }
                            *kind = join_primitive_raw_kind(*kind, mapped);
                            out_elems.set_raw_primitive_fast(*written, mapped);
                            *written += 1;
                            k += 1;
                        }
                    } else {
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

        #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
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

        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let mut out = RawOrJsOut::with_capacity((dense_len / 4).clamp(16, 262_144));
            let mut fast = FastCallback::new(callback);
            let mut k = 0u64;
            while k < len {
                if let Some((elems, arr_raw, limit)) = dense_elems_for_batch(o, len, context)
                    && let Some(mut batch) = fast.begin_batch(context)
                {
                    let mut hit_hole = false;
                    if let Some((func, jcx_ptr, env_bits, uses_env)) = batch.fast_reg_3_parts()
                        && let RawOrJsOut::PrimitiveRaws(ref mut raws, ref mut kind) = out
                    {
                        let third = if uses_env {
                            env_bits
                        } else {
                            arr_raw.to_bits()
                        };
                        while k < limit {
                            #[allow(clippy::cast_possible_truncation)]
                            let raw = elems.get_raw(k as u32);
                            if raw.is_hole() {
                                hit_hole = true;
                                break;
                            }
                            if !is_unmanaged_primitive(raw) {
                                break;
                            }
                            // SAFETY: `func` is a verified pure read-only `T2FastRegFn` leaf entry.
                            let bits = unsafe {
                                func(jcx_ptr, raw.to_bits(), u64_to_raw(k).to_bits(), third)
                            };
                            if bits == boa_jit_abi::HOLE_BITS {
                                fast.note_deopt();
                                break;
                            }
                            let res = RawValue::from_bits(bits);
                            let selected = if let Some(b) = raw_to_boolean_fast(res) {
                                b
                            } else {
                                TracedValue::clone_from_raw(res).to_js_value().to_boolean()
                            };
                            if selected {
                                *kind = join_primitive_raw_kind(*kind, raw);
                                raws.push(raw);
                            }
                            k += 1;
                        }
                    } else {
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

        #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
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

        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let mut fast = FastCallback::new(callback);
            let mut k = start_k;
            while k < len {
                if let Some(mut acc_raw) = js_value_to_raw_fast(&acc)
                    && let Some((elems, arr_raw, limit)) = dense_elems_for_batch(o, len, context)
                    && let Some(mut batch) = fast.begin_batch(context)
                {
                    let mut advanced = false;
                    if let Some((func, jcx_ptr, env_bits, uses_env)) = batch.fast_reg_3_parts() {
                        while k < limit {
                            #[allow(clippy::cast_possible_truncation)]
                            let elem_raw = elems.get_raw(k as u32);
                            if !is_non_rc_raw(elem_raw) {
                                break;
                            }
                            let third = if uses_env {
                                env_bits
                            } else {
                                u64_to_raw(k).to_bits()
                            };
                            // SAFETY: `func` is a verified pure read-only `T2FastRegFn` leaf entry.
                            let bits = unsafe {
                                func(jcx_ptr, acc_raw.to_bits(), elem_raw.to_bits(), third)
                            };
                            if bits == boa_jit_abi::HOLE_BITS {
                                fast.note_deopt();
                                break;
                            }
                            acc_raw = RawValue::from_bits(bits);
                            advanced = true;
                            k += 1;
                            if !is_non_rc_raw(acc_raw) {
                                break;
                            }
                        }
                    } else {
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

        #[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn cmp_fast_reg_gt(
    func: T2FastRegFn,
    jcx: *mut boa_jit_abi::JitContext,
    env_bits: u64,
    a: RawValue,
    b: RawValue,
) -> Option<bool> {
    // SAFETY: `func` is a verified pure read-only `T2FastRegFn` leaf entry.
    let bits = unsafe { func(jcx, a.to_bits(), b.to_bits(), env_bits) };
    if (bits >> 48) == (boa_jit_abi::INT32_TAG >> 48) {
        #[allow(clippy::cast_possible_truncation)]
        return Some((bits as i32) > 0);
    }
    if bits == boa_jit_abi::HOLE_BITS {
        return None;
    }
    raw_cmp_ordering(RawValue::from_bits(bits)).map(|ord| ord == Ordering::Greater)
}

/// Zero-copy, zero-`Vec::push`, pointer-based stable bottom-up merge sort directly over `items`
/// using a pure read-only register-passed `T2FastRegFn` comparator.
///
/// On comparator deoptimization (`HOLE_BITS` or non-numeric result), returns `Err(perm)` holding
/// an intact permutation of all original elements so the caller can finish stably via JS fallback.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn try_stable_sort_raw_fast_reg(
    items: &mut [RawValue],
    func: T2FastRegFn,
    jcx: *mut boa_jit_abi::JitContext,
    env_bits: u64,
) -> Result<(), Vec<RawValue>> {
    const RUN: usize = 32;
    let len = items.len();
    if len < 2 {
        return Ok(());
    }

    // 1. Sort each `RUN`-element block with shift-based insertion sort (zero extra swaps).
    let mut start = 0usize;
    while start < len {
        let end = (start + RUN).min(len);
        for i in (start + 1)..end {
            let key = items[i];
            let Some(gt0) = cmp_fast_reg_gt(func, jcx, env_bits, items[i - 1], key) else {
                return Err(items.to_vec());
            };
            if !gt0 {
                continue;
            }
            items[i] = items[i - 1];
            let mut j = i - 1;
            while j > start {
                let Some(gt) = cmp_fast_reg_gt(func, jcx, env_bits, items[j - 1], key) else {
                    items[j] = key;
                    return Err(items.to_vec());
                };
                if !gt {
                    break;
                }
                items[j] = items[j - 1];
                j -= 1;
            }
            items[j] = key;
        }
        start = end;
    }

    if len <= RUN {
        return Ok(());
    }

    // 2. Ping-pong bottom-up pointer merge with a single pre-allocated scratch buffer.
    merge_runs_raw_fast_reg(items, RUN, func, jcx, env_bits)
}

/// Bottom-up pointer merge over `items` whose blocks of size `init_width` are already sorted.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn merge_runs_raw_fast_reg(
    items: &mut [RawValue],
    init_width: usize,
    func: T2FastRegFn,
    jcx: *mut boa_jit_abi::JitContext,
    env_bits: u64,
) -> Result<(), Vec<RawValue>> {
    let len = items.len();
    let mut scratch = vec![RawValue::UNDEFINED; len];
    let mut in_scratch = false;
    let mut width = init_width;
    while width < len {
        let (src, dst): (&[RawValue], &mut [RawValue]) = if in_scratch {
            (&scratch, items)
        } else {
            (items, &mut scratch)
        };
        let src_ptr = src.as_ptr();
        let dst_ptr = dst.as_mut_ptr();
        let mut lo = 0usize;
        while lo < len {
            let mid = (lo + width).min(len);
            let hi = (lo + width * 2).min(len);
            if mid == hi {
                // SAFETY: Non-overlapping slices within `0..len`.
                unsafe {
                    core::ptr::copy_nonoverlapping(src_ptr.add(lo), dst_ptr.add(lo), hi - lo);
                }
                break;
            }
            // SAFETY: `mid - 1 < mid < len`.
            let (left_last, right_first) = unsafe { (*src_ptr.add(mid - 1), *src_ptr.add(mid)) };
            let Some(need_merge) = cmp_fast_reg_gt(func, jcx, env_bits, left_last, right_first)
            else {
                return Err(if in_scratch { scratch } else { items.to_vec() });
            };
            if !need_merge {
                // SAFETY: Non-overlapping slices within `0..len`.
                unsafe {
                    core::ptr::copy_nonoverlapping(src_ptr.add(lo), dst_ptr.add(lo), hi - lo);
                }
                lo = hi;
                continue;
            }
            let mut l = lo;
            let mut r = mid;
            let mut out = lo;
            // SAFETY: `lo <= l < mid`, `mid <= r < hi <= len`, `out == lo + (l-lo) + (r-mid) < hi`.
            unsafe {
                let mut lv = *src_ptr.add(l);
                let mut rv = *src_ptr.add(r);
                loop {
                    let Some(take_right) = cmp_fast_reg_gt(func, jcx, env_bits, lv, rv) else {
                        return Err(if in_scratch { scratch } else { items.to_vec() });
                    };
                    if take_right {
                        dst_ptr.add(out).write(rv);
                        out += 1;
                        r += 1;
                        if r == hi {
                            core::ptr::copy_nonoverlapping(
                                src_ptr.add(l),
                                dst_ptr.add(out),
                                mid - l,
                            );
                            break;
                        }
                        rv = *src_ptr.add(r);
                    } else {
                        dst_ptr.add(out).write(lv);
                        out += 1;
                        l += 1;
                        if l == mid {
                            core::ptr::copy_nonoverlapping(
                                src_ptr.add(r),
                                dst_ptr.add(out),
                                hi - r,
                            );
                            break;
                        }
                        lv = *src_ptr.add(l);
                    }
                }
            }
            lo = hi;
        }
        in_scratch = !in_scratch;
        width *= 2;
    }

    if in_scratch {
        items.copy_from_slice(&scratch);
    }
    Ok(())
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn cmp_raw_general_gt(
    x: RawValue,
    y: RawValue,
    batch: &mut Option<Box<dyn DirectT2Batch>>,
    slow_calls: &mut u32,
    fast: &mut FastCallback,
    comparefn: &JsObject,
    context: &mut Context,
) -> JsResult<bool> {
    if let Some(b) = batch.as_mut() {
        if let Some(raw) = b.call_2(x, y)
            && let Some(ord) = raw_cmp_ordering(raw)
        {
            return Ok(ord == Ordering::Greater);
        }
        *batch = None;
        fast.note_deopt();
    }
    let x_js = TracedValue::clone_from_raw(x).to_js_value();
    let y_js = TracedValue::clone_from_raw(y).to_js_value();
    let ord = compare_array_elements(&x_js, &y_js, Some(comparefn), context)?;
    *slow_calls = slow_calls.wrapping_add(1);
    if *slow_calls == 1 || slow_calls.trailing_zeros() >= 5 {
        *batch = fast.begin_batch(context);
    }
    Ok(ord == Ordering::Greater)
}

/// Fallible pointer-based stable merge sort over `RawValue`s supporting mid-sort T2 warmup and
/// transparent deoptimization back to `compare_array_elements`.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn sort_raw_items_general(
    raw_items: &mut [RawValue],
    fast: &mut FastCallback,
    comparefn: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    const RUN: usize = 32;
    let len = raw_items.len();
    if len < 2 {
        return Ok(());
    }
    let mut batch: Option<Box<dyn DirectT2Batch>> = fast.begin_batch(context);
    let mut slow_calls = 0u32;

    let mut start = 0usize;
    while start < len {
        let end = (start + RUN).min(len);
        for i in (start + 1)..end {
            let key = raw_items[i];
            if !cmp_raw_general_gt(
                raw_items[i - 1],
                key,
                &mut batch,
                &mut slow_calls,
                fast,
                comparefn,
                context,
            )? {
                continue;
            }
            raw_items[i] = raw_items[i - 1];
            let mut j = i - 1;
            while j > start
                && cmp_raw_general_gt(
                    raw_items[j - 1],
                    key,
                    &mut batch,
                    &mut slow_calls,
                    fast,
                    comparefn,
                    context,
                )?
            {
                raw_items[j] = raw_items[j - 1];
                j -= 1;
            }
            raw_items[j] = key;
        }
        start = end;
    }

    if len <= RUN {
        return Ok(());
    }

    // If insertion sort warmed the comparator into a `fast_reg` T2 entry, finish the entire
    // merge phase with the zero-branch pointer loop (90%+ of comparisons on large arrays).
    if let Some(b) = batch.as_mut()
        && let Some((func, jcx_ptr, env_bits)) = b.fast_reg_2_parts()
    {
        match merge_runs_raw_fast_reg(raw_items, RUN, func, jcx_ptr, env_bits) {
            Ok(()) => return Ok(()),
            Err(perm) => {
                raw_items.copy_from_slice(&perm);
                drop(batch);
                fast.note_deopt();
                return sort_raw_items_general(raw_items, fast, comparefn, context);
            }
        }
    }

    let mut scratch = vec![RawValue::UNDEFINED; len];
    let mut in_scratch = false;
    let mut width = RUN;
    while width < len {
        let (src, dst): (&[RawValue], &mut [RawValue]) = if in_scratch {
            (&scratch, raw_items)
        } else {
            (raw_items, &mut scratch)
        };
        let mut lo = 0usize;
        while lo < len {
            let mid = (lo + width).min(len);
            let hi = (lo + width * 2).min(len);
            if mid == hi
                || !cmp_raw_general_gt(
                    src[mid - 1],
                    src[mid],
                    &mut batch,
                    &mut slow_calls,
                    fast,
                    comparefn,
                    context,
                )?
            {
                dst[lo..hi].copy_from_slice(&src[lo..hi]);
                lo = hi;
                continue;
            }
            let (mut l, mut r, mut out) = (lo, mid, lo);
            while l < mid && r < hi {
                if cmp_raw_general_gt(
                    src[l],
                    src[r],
                    &mut batch,
                    &mut slow_calls,
                    fast,
                    comparefn,
                    context,
                )? {
                    dst[out] = src[r];
                    r += 1;
                } else {
                    dst[out] = src[l];
                    l += 1;
                }
                out += 1;
            }
            if l < mid {
                dst[out..out + (mid - l)].copy_from_slice(&src[l..mid]);
            } else if r < hi {
                dst[out..out + (hi - r)].copy_from_slice(&src[r..hi]);
            }
            lo = hi;
        }
        in_scratch = !in_scratch;
        width *= 2;
    }
    if in_scratch {
        raw_items.copy_from_slice(&scratch);
    }
    Ok(())
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn finish_raw_sort_writeback(
    obj: &JsObject,
    dense_len: usize,
    raw_items: Vec<RawValue>,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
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
    Ok(Some(obj.clone().into()))
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn copy_dense_present_raws(
    props: boa_core::object::PropertiesView<'_>,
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

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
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
    props: boa_core::object::PropertiesView<'_>,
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

/// Checks in O(1) whether `array_like` is an ordinary object with no own indexed properties
/// inheriting directly from untouched `Object.prototype` while `NoElements` protector is intact.
#[inline]
fn is_empty_plain_array_like(
    array_like: &JsObject,
    obj_proto_addr: usize,
    context: &Context,
) -> bool {
    if !array_like.is_ordinary()
        || !context
            .protectors()
            .is_intact(boa_core::object::protectors::ProtectorKind::NoElements)
    {
        return false;
    }
    let guard = array_like.borrow();
    let props = guard.properties();
    !props.is_dictionary_elements()
        && props.dense_elements().is_none()
        && props.prototype_cell_addr() == obj_proto_addr
}

/// Fast path for `Array.from({ length: N }[, mapfn[, thisArg]])` when constructing a default
/// `Array` from a plain empty-indexed array-like object. Pre-allocates the dense `Elements`
/// backing once, skips `N` prototype-chain `[[Get]]` lookups when `array_like` stays index-free,
/// and invokes pure / nursery-string T2 `mapfn` callbacks via zero-frame `DirectT2Batch`.
pub(super) fn try_from_empty_array_like_fast(
    this: &JsValue,
    array_like: &JsObject,
    len: u64,
    mapping: Option<&JsObject>,
    this_arg: &JsValue,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    const MAX_FAST_FROM_LEN: u64 = 1_000_000;
    if len > MAX_FAST_FROM_LEN {
        return Ok(None);
    }
    let array_ctor = context.intrinsics().constructors().array().constructor();
    let is_default_array = this.as_constructor().is_none_or(|c| c == array_ctor);
    if !is_default_array {
        return Ok(None);
    }
    let obj_proto_addr = context
        .intrinsics()
        .constructors()
        .object()
        .prototype()
        .cell_ptr()
        .addr();
    if !is_empty_plain_array_like(array_like, obj_proto_addr, context) {
        return Ok(None);
    }
    if len == 0 {
        return Ok(Some(Array::array_create(0, None, context)?.into()));
    }

    #[allow(clippy::cast_possible_truncation)]
    let len_u32 = len as u32;
    let elems = Elements::alloc_in(len_u32, &mut context.heap);
    let elem_root = boa_core::object::shape::v2::TempRoot::new(elems.cell_ptr());

    let Some(mapfn) = mapping else {
        let live = Elements::from_cell(elem_root.cell_ptr());
        for k in 0..len_u32 {
            live.set_raw(k, TracedValue::undefined());
        }
        let arr = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .array()
            .create_array_in(
                len_u32,
                Some(live),
                ElementsKind::PackedAny,
                &mut context.heap,
            );
        return Ok(Some(arr.into()));
    };

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    let mut fast_cb = this_arg.is_undefined().then(|| FastCallback::new(mapfn));

    let mut k = 0u32;
    while k < len_u32 {
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if (k == 0 || (k & 31) == 0)
            && let Some(ref mut cb) = fast_cb
            && is_empty_plain_array_like(array_like, obj_proto_addr, context)
            && let Some(mut batch) = cb.begin_batch_with_alloc(context)
        {
            let elems_live = Elements::from_cell(elem_root.cell_ptr());
            let mut deopted = false;
            while k < len_u32 {
                #[allow(clippy::cast_possible_wrap)]
                let idx_raw = RawValue::from_i32(k as i32);
                let Some(ret_raw) = batch.call_2(RawValue::UNDEFINED, idx_raw) else {
                    deopted = !batch.is_tlab_exhausted();
                    break;
                };
                if batch.is_tlab_exhausted() {
                    break;
                }
                let traced = TracedValue::clone_from_raw(ret_raw);
                elems_live.set_raw(k, traced);
                k += 1;
            }
            drop(batch);
            if deopted {
                cb.note_deopt();
            }
            if k >= len_u32 {
                break;
            }
        }

        let k_val = if is_empty_plain_array_like(array_like, obj_proto_addr, context) {
            JsValue::undefined()
        } else {
            array_like.get(k, context)?
        };
        let mapped = mapfn.call(this_arg, &[k_val, k.into()], context)?;
        let traced = value_to_element_traced(&mapped);
        Elements::from_cell(elem_root.cell_ptr()).set_raw(k, traced);
        k += 1;
    }

    let live_elems = Elements::from_cell(elem_root.cell_ptr());
    let arr = context
        .vm
        .realm()
        .intrinsics()
        .templates()
        .array()
        .create_array_in(
            len_u32,
            Some(live_elems),
            ElementsKind::PackedAny,
            &mut context.heap,
        );
    Ok(Some(arr.into()))
}
