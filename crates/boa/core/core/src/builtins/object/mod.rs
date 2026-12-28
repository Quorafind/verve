//! Core `OrdinaryObject` `JsData` marker, `for..in` iterator, and `FromPropertyDescriptor`.
//!
//! ECMAScript `Object` constructor, static methods, and `Object.prototype.*` live in `boa_builtins::object`.

use boa_heap::Trace;

use crate::{
    Context, JsData, JsExpect, JsResult, JsValue, js_string, object::JsObject,
    property::PropertyDescriptor,
};

#[doc(hidden)]
pub mod for_in_iterator;

/// An ordinary JavaScript `Object` (`JsData` marker).
#[derive(Debug, Default, Clone, Copy, Trace, JsData)]
#[boa_heap(empty)]
pub struct OrdinaryObject;

impl OrdinaryObject {
    /// The abstract operation `FromPropertyDescriptor`.
    ///
    /// [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-frompropertydescriptor
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_property_descriptor(
        desc: Option<PropertyDescriptor>,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let Some(desc) = desc else {
            return Ok(JsValue::undefined());
        };

        if let (Some(value), Some(writable), Some(enumerable), Some(configurable)) = (
            desc.value(),
            desc.writable(),
            desc.enumerable(),
            desc.configurable(),
        ) {
            // 槽顺序与当前 realm 的 data_descriptor 模板一致。
            let obj = context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .data_descriptor()
                .create_in(
                    OrdinaryObject,
                    vec![
                        value.clone(),
                        writable.into(),
                        enumerable.into(),
                        configurable.into(),
                    ],
                    &mut context.heap,
                );
            return Ok(obj.into());
        }

        let proto = context.intrinsics().constructors().object().prototype();
        let obj = JsObject::with_object_proto_in(proto, &mut context.heap);

        if let Some(value) = desc.value() {
            obj.create_data_property_or_throw(js_string!("value"), value.clone(), context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }
        if let Some(writable) = desc.writable() {
            obj.create_data_property_or_throw(js_string!("writable"), writable, context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }
        if let Some(get) = desc.get() {
            obj.create_data_property_or_throw(js_string!("get"), get.clone(), context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }
        if let Some(set) = desc.set() {
            obj.create_data_property_or_throw(js_string!("set"), set.clone(), context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }
        if let Some(enumerable) = desc.enumerable() {
            obj.create_data_property_or_throw(js_string!("enumerable"), enumerable, context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }
        if let Some(configurable) = desc.configurable() {
            obj.create_data_property_or_throw(js_string!("configurable"), configurable, context)
                .js_expect("CreateDataPropertyOrThrow cannot fail here")?;
        }

        Ok(obj.into())
    }
}
