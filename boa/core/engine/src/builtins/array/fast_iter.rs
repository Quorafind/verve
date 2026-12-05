//! Spec-preserving dense fast paths for higher-order `Array.prototype` methods (`sort`, `map`,
//! `filter`, `reduce`) powered by zero-frame direct T2 callback invocation (JIT v2 J8).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cmp::Ordering;

use boa_heap::RawValue;

use crate::{Context, JsObject, JsResult, JsValue, object::elements::value_to_element_traced};
use boa_jit_abi::ElementsKind;

use super::fast::array_species_is_default;
use super::{Array, compare_array_elements, stable_sort_by};

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
use crate::vm::opt::DirectT2Callback;
#[cfg(all(feature = "jit", target_arch = "x86_64"))]
use crate::vm::opt::direct::js_value_to_raw_fast;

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

    #[inline]
    #[cfg_attr(
        not(all(feature = "jit", target_arch = "x86_64")),
        allow(clippy::unused_self)
    )]
    fn call_3(
        &mut self,
        a: &JsValue,
        k: u64,
        arr: &JsObject,
        context: &mut Context,
    ) -> Option<JsValue> {
        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let ra = js_value_to_raw_fast(a)?;
            let rk = u64_to_raw(k);
            let ro = arr.cell_ptr().to_raw_value()?;
            self.inner.try_call_raw(&[ra, rk, ro], context)
        }
        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let _ = (a, k, arr, context);
            None
        }
    }

    #[inline]
    #[cfg_attr(
        not(all(feature = "jit", target_arch = "x86_64")),
        allow(clippy::unused_self)
    )]
    fn call_4(
        &mut self,
        acc: &JsValue,
        a: &JsValue,
        k: u64,
        arr: &JsObject,
        context: &mut Context,
    ) -> Option<JsValue> {
        #[cfg(all(feature = "jit", target_arch = "x86_64"))]
        {
            let racc = js_value_to_raw_fast(acc)?;
            let ra = js_value_to_raw_fast(a)?;
            let rk = u64_to_raw(k);
            let ro = arr.cell_ptr().to_raw_value()?;
            self.inner.try_call_raw(&[racc, ra, rk, ro], context)
        }
        #[cfg(not(all(feature = "jit", target_arch = "x86_64")))]
        {
            let _ = (acc, a, k, arr, context);
            None
        }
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

        let mut out = Vec::new();
        let mut fast = FastCallback::new(callback);
        for k in 0..len {
            let Some(k_val) = Self::dense_element_at(o, k) else {
                return finish_filter_slow(o, len, k, out, callback, this_arg, context).map(Some);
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
