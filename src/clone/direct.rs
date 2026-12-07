//! Fast in-isolate `structuredClone` directly between `JsValue`s without intermediate `Tree`
//! serialization, JS `Object.prototype.toString`, or JS `Object.keys`.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use boa_engine::{
    Context, JsBigInt, JsObject, JsResult, JsString, JsSymbol, JsValue,
    builtins::typed_array::TypedArrayKind,
    js_string,
    object::builtins::{JsArray, JsDate, JsRegExp},
    property::{PropertyDescriptor, PropertyKey},
};

use crate::native::{js_text, object, text_of, type_error};
use crate::web::{clone_blob_object, clone_error, clone_error_at};

/// Zero-seed hasher specialized for `JsObject::identity_hash()` (`u32`).
#[derive(Default)]
pub(crate) struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        let mut x = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 32;
        self.0 = x;
    }
}

/// Move-stable `O(1)` cycle map for same-isolate structured cloning.
pub(crate) type SeenMap = HashMap<JsObject, JsObject, BuildHasherDefault<IdentityHasher>>;

/// Direct same-isolate structured cloner with cached target-realm `Object.prototype` and a
/// stack-allocated 4-slot shape verification cache.
struct DirectCloner<'a> {
    seen: &'a mut SeenMap,
    obj_proto: JsObject,
    shape_cache: [(u32, u16, u32); 4],
}

/// Deep-clones `value` directly within `context`'s current realm, reusing `seen` for transferred
/// ports and cycles.
pub(crate) fn clone_value_direct(
    value: &JsValue,
    seen: &mut SeenMap,
    context: &mut Context,
) -> JsResult<JsValue> {
    if !value.is_object() {
        if value.is_symbol() {
            return Err(clone_error(context, value));
        }
        return Ok(value.clone());
    }
    let obj_proto = context.intrinsics().constructors().object().prototype();
    let mut cloner = DirectCloner {
        seen,
        obj_proto,
        shape_cache: [(0, 0, 0); 4],
    };
    cloner.clone_value(value, context)
}

impl DirectCloner<'_> {
    fn clone_value(&mut self, value: &JsValue, context: &mut Context) -> JsResult<JsValue> {
        let Some(source) = value.as_object() else {
            if value.is_symbol() {
                return Err(clone_error(context, value));
            }
            return Ok(value.clone());
        };
        if let Some(copy) = self.seen.get(&source) {
            return Ok(copy.clone().into());
        }

        match source.fast_clone_kind() {
            JsObject::CLONE_KIND_ORDINARY => self.clone_ordinary(value, &source, context),
            JsObject::CLONE_KIND_ARRAY => self.clone_array(&source, context),
            JsObject::CLONE_KIND_MAP => self.clone_map(&source, context),
            JsObject::CLONE_KIND_ARRAY_BUFFER => self.clone_array_buffer(&source, context),
            JsObject::CLONE_KIND_TYPED_ARRAY => self.clone_typed_array(value, &source, context),
            JsObject::CLONE_KIND_DATA_VIEW => self.clone_data_view(value, &source, context),
            JsObject::CLONE_KIND_FUNCTION => Err(clone_error(context, value)),
            JsObject::CLONE_KIND_PROXY => {
                if crate::clone::refused(&source, context) {
                    return Err(clone_error(context, value));
                }
                self.clone_ordinary_fallback(&source, context)
            }
            _ => self.clone_other(value, &source, context),
        }
    }

    #[inline]
    fn clone_ordinary(
        &mut self,
        value: &JsValue,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        if let Some((inobj_used, out_used)) =
            source.check_plain_ordinary_shape(&self.obj_proto, &mut self.shape_cache)
            && let Some(copy) = source.try_clone_ordinary_with_layout(
                inobj_used,
                out_used,
                self,
                |cloner, copy| {
                    cloner.seen.insert(source.clone(), copy);
                },
                Self::clone_value,
                context,
            )?
        {
            return Ok(copy.into());
        }
        if crate::clone::refused(source, context) {
            return Err(clone_error(context, value));
        }
        if source.has_own_property(js_string!("__bytes"), context)? {
            let copy = clone_blob_object(value, source, context)?;
            if let Some(obj) = copy.as_object() {
                self.seen.insert(source.clone(), obj);
            }
            return Ok(copy);
        }
        self.clone_ordinary_fallback(source, context)
    }

    fn clone_ordinary_fallback(
        &mut self,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let copy = JsObject::with_object_proto_in(self.obj_proto.clone(), context.heap_mut());
        self.seen.insert(source.clone(), copy.clone());
        if let Some(entries) = source.try_ordinary_enumerable_data_entries() {
            for (key, item) in entries {
                let cloned = if item.is_object() || item.is_symbol() {
                    self.clone_value(&item, context)?
                } else {
                    item
                };
                copy.create_data_property_or_throw(key, cloned, context)?;
            }
            return Ok(copy.into());
        }
        self.copy_own_native(source, &copy, context)?;
        Ok(copy.into())
    }

    #[inline]
    fn clone_array(&mut self, source: &JsObject, context: &mut Context) -> JsResult<JsValue> {
        if let Some(copy) = source.try_clone_array_fast(
            self,
            |cloner, copy| {
                cloner.seen.insert(source.clone(), copy);
            },
            Self::clone_value,
            context,
        )? {
            return Ok(copy.into());
        }
        let copy: JsObject = JsArray::new(context)?.into();
        self.seen.insert(source.clone(), copy.clone());
        let length = source.get(js_string!("length"), context)?;
        copy.set(js_string!("length"), length, false, context)?;
        self.copy_own_native(source, &copy, context)?;
        Ok(copy.into())
    }

    #[inline]
    fn clone_map(&mut self, source: &JsObject, context: &mut Context) -> JsResult<JsValue> {
        if let Some(copy) = source.try_clone_map_fast(
            self,
            |cloner, copy| {
                cloner.seen.insert(source.clone(), copy);
            },
            Self::clone_value,
            context,
        )? {
            return Ok(copy.into());
        }
        Err(type_error("a map object"))
    }

    #[inline]
    fn clone_array_buffer(
        &mut self,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let Some(block) = source.copy_array_buffer_bytes() else {
            return Err(clone_error_at(context, "ArrayBuffer is detached."));
        };
        let copy = JsObject::new_array_buffer_from_block_fast(block, context);
        self.seen.insert(source.clone(), copy.clone());
        Ok(copy.into())
    }

    fn clone_typed_array(
        &mut self,
        value: &JsValue,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let Some((kind, buffer, byte_offset, array_length, is_shared)) =
            source.typed_array_clone_info()
        else {
            return Err(clone_error(context, value));
        };
        if is_shared {
            return Err(clone_error(context, value));
        }
        let cloned_buf_val = self.clone_value(&buffer.into(), context)?;
        let cloned_buf = cloned_buf_val
            .as_object()
            .ok_or_else(|| type_error("not a buffer"))?;
        if let Some(copy) = JsObject::try_new_typed_array_view_fast(
            kind,
            &cloned_buf,
            byte_offset,
            array_length,
            context,
        ) {
            self.seen.insert(source.clone(), copy.clone());
            return Ok(copy.into());
        }
        // Fallback for resized / out-of-bounds views via the standard constructor.
        let ctor = typed_array_ctor(kind, context);
        let offset_val = JsValue::from(byte_offset as f64);
        let copy = if let Some(len) = array_length {
            ctor.construct(
                &[cloned_buf.into(), offset_val, JsValue::from(len as f64)],
                None,
                context,
            )?
        } else {
            ctor.construct(&[cloned_buf.into(), offset_val], None, context)?
        };
        self.seen.insert(source.clone(), copy.clone());
        Ok(copy.into())
    }

    fn clone_data_view(
        &mut self,
        value: &JsValue,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let Some((buffer, byte_offset, byte_length, is_shared)) = source.data_view_clone_info()
        else {
            return Err(clone_error(context, value));
        };
        if is_shared {
            return Err(clone_error(context, value));
        }
        let cloned_buf_val = self.clone_value(&buffer.into(), context)?;
        let cloned_buf = cloned_buf_val
            .as_object()
            .ok_or_else(|| type_error("not a buffer"))?;
        if let Some(copy) =
            JsObject::try_new_data_view_fast(&cloned_buf, byte_offset, byte_length, context)
        {
            self.seen.insert(source.clone(), copy.clone());
            return Ok(copy.into());
        }
        let ctor = context
            .intrinsics()
            .constructors()
            .data_view()
            .constructor();
        let offset_val = JsValue::from(byte_offset as f64);
        let copy = if let Some(len) = byte_length {
            ctor.construct(
                &[cloned_buf.into(), offset_val, JsValue::from(len as f64)],
                None,
                context,
            )?
        } else {
            ctor.construct(&[cloned_buf.into(), offset_val], None, context)?
        };
        self.seen.insert(source.clone(), copy.clone());
        Ok(copy.into())
    }

    fn clone_other(
        &mut self,
        value: &JsValue,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        if source.is_callable() || crate::dom_events::is_platform_object(source) {
            return Err(clone_error(context, value));
        }
        if let Some(copy) = source.try_clone_set_fast(
            self,
            |cloner, copy| {
                cloner.seen.insert(source.clone(), copy);
            },
            Self::clone_value,
            context,
        )? {
            return Ok(copy.into());
        }
        if let Ok(date) = JsDate::from_object(source.clone()) {
            let copy = JsDate::new(context);
            copy.set_time(date.get_time(context)?, context)?;
            self.seen.insert(source.clone(), copy.clone().into());
            return Ok(copy.into());
        }
        if let Ok(regexp) = JsRegExp::from_object(source.clone()) {
            let pattern = JsString::from(regexp.source(context)?.as_str());
            let flags = JsString::from(regexp.flags(context)?.as_str());
            let copy = JsRegExp::new(pattern, flags, context)?;
            self.seen.insert(source.clone(), copy.clone().into());
            return Ok(copy.into());
        }
        let exception = source
            .downcast_ref::<crate::dom_events::DomExceptionData>()
            .map(|e| (e.message.clone(), e.name.clone()));
        if let Some((message, name)) = exception {
            let copy = crate::dom_events::dom_exception(context, &message, &name);
            if let Some(obj) = copy.as_object() {
                self.seen.insert(source.clone(), obj);
            }
            return Ok(copy);
        }
        if source.is::<boa_engine::builtins::error::Error>() {
            return self.clone_error_object(source, context);
        }
        // Primitive wrappers (native downcast: zero JS `Object.prototype.toString` calls).
        if source.downcast_ref::<JsSymbol>().is_some() {
            return Err(clone_error(context, value));
        }
        let wrapper_prim = if let Some(b) = source.downcast_ref::<bool>() {
            Some(JsValue::from(*b))
        } else if let Some(n) = source.downcast_ref::<f64>() {
            Some(JsValue::from(*n))
        } else if let Some(s) = source.downcast_ref::<JsString>() {
            Some(JsValue::from(s.clone()))
        } else {
            source
                .downcast_ref::<JsBigInt>()
                .map(|bi| JsValue::from(bi.clone()))
        };
        if let Some(primitive) = wrapper_prim {
            let copy = primitive.to_object(context)?;
            self.seen.insert(source.clone(), copy.clone());
            return Ok(copy.into());
        }
        if crate::clone::refused(source, context) {
            return Err(clone_error(context, value));
        }
        if source.has_own_property(js_string!("__bytes"), context)? {
            let copy = clone_blob_object(value, source, context)?;
            if let Some(obj) = copy.as_object() {
                self.seen.insert(source.clone(), obj);
            }
            return Ok(copy);
        }
        let copy = object(context);
        self.seen.insert(source.clone(), copy.clone());
        self.copy_own_native(source, &copy, context)?;
        Ok(copy.into())
    }

    fn copy_own_native(
        &mut self,
        source: &JsObject,
        copy: &JsObject,
        context: &mut Context,
    ) -> JsResult<()> {
        let own_keys = source.own_property_keys(context)?;
        for key in own_keys {
            if matches!(key, PropertyKey::Symbol(_)) {
                continue;
            }
            if let Some(desc) = source.get_own_property(key.clone(), context)?
                && desc.expect_enumerable()
            {
                let item = source.get(key.clone(), context)?;
                let cloned = if item.is_object() || item.is_symbol() {
                    self.clone_value(&item, context)?
                } else {
                    item
                };
                copy.create_data_property_or_throw(key, cloned, context)?;
            }
        }
        Ok(())
    }

    fn clone_error_object(
        &mut self,
        source: &JsObject,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let name = source.get(js_string!("name"), context)?;
        let name = if name.is_string() {
            text_of(&name, context)?
        } else {
            String::new()
        };
        let constructors = context.intrinsics().constructors();
        let class = match name.as_str() {
            "EvalError" => constructors.eval_error(),
            "RangeError" => constructors.range_error(),
            "ReferenceError" => constructors.reference_error(),
            "SyntaxError" => constructors.syntax_error(),
            "TypeError" => constructors.type_error(),
            "URIError" => constructors.uri_error(),
            _ => constructors.error(),
        }
        .constructor();
        let message = source.get(js_string!("message"), context)?;
        let args = if message.is_undefined() {
            Vec::new()
        } else {
            vec![js_text(&text_of(&message, context)?)]
        };
        let copy = class.construct(&args, None, context)?;
        self.seen.insert(source.clone(), copy.clone());
        let stack = source.get(js_string!("stack"), context)?;
        if stack.is_string() {
            copy.define_property_or_throw(
                js_string!("stack"),
                PropertyDescriptor::builder()
                    .value(stack)
                    .writable(true)
                    .enumerable(false)
                    .configurable(true),
                context,
            )?;
        }
        if source.has_own_property(js_string!("cause"), context)? {
            let cause_val = source.get(js_string!("cause"), context)?;
            let cause = self.clone_value(&cause_val, context)?;
            copy.define_property_or_throw(
                js_string!("cause"),
                PropertyDescriptor::builder()
                    .value(cause)
                    .writable(true)
                    .enumerable(false)
                    .configurable(true),
                context,
            )?;
        }
        Ok(copy.into())
    }
}

fn typed_array_ctor(kind: TypedArrayKind, context: &Context) -> JsObject {
    let constructors = context.intrinsics().constructors();
    match kind {
        TypedArrayKind::Int8 => constructors.typed_int8_array().constructor(),
        TypedArrayKind::Uint8 => constructors.typed_uint8_array().constructor(),
        TypedArrayKind::Uint8Clamped => constructors.typed_uint8clamped_array().constructor(),
        TypedArrayKind::Int16 => constructors.typed_int16_array().constructor(),
        TypedArrayKind::Uint16 => constructors.typed_uint16_array().constructor(),
        TypedArrayKind::Int32 => constructors.typed_int32_array().constructor(),
        TypedArrayKind::Uint32 => constructors.typed_uint32_array().constructor(),
        TypedArrayKind::Float32 => constructors.typed_float32_array().constructor(),
        TypedArrayKind::Float64 => constructors.typed_float64_array().constructor(),
        TypedArrayKind::BigInt64 => constructors.typed_bigint64_array().constructor(),
        TypedArrayKind::BigUint64 => constructors.typed_biguint64_array().constructor(),
    }
}
