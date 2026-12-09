use boa_jit_abi::FeedbackIcState;
use boa_macros::js_str;

use crate::JsExpect;
use crate::JsValue;
use crate::value::JsVariant;
use crate::vm::opcode::{IndexOperand, RegisterOperand, nullish_base_error};
use crate::{
    Context, JsObject, JsResult,
    builtins::{
        function::set_function_name, typed_array::object::typed_array_element_set_shortcut,
    },
    object::internal_methods::InternalMethodPropertyContext,
    property::{PropertyDescriptor, PropertyKey},
    vm::{
        cache_ir::{
            attach_add_named, attach_set_keyed, attach_set_named, has_ordinary_property_methods,
            run_ic_chain_set, try_megamorphic_set,
        },
        feedback::FeedbackVector,
        opcode::Operation,
    },
};

/// Sets `key` on `object` when no part of `[[Set]]` can be observed.
///
/// `OrdinarySet` on a receiver without an own property walks the prototype chain, where a setter or
/// a non-writable data property makes the assignment fail; anything exotic can also intercept it.
/// The answer is therefore only known up front when the object is ordinary and extensible, every
/// prototype is ordinary and lacks the key, and the receiver is the object itself. That is exactly
/// when `CreateDataProperty` inserts the value with the default attributes, so the walk is replaced
/// by one insert. The insert is remembered in `adds`, so that the next time the site finds the
/// same shape and prototypes it can skip the lookups.
fn set_new_own_property(
    object: &JsObject,
    key: &PropertyKey,
    value: JsValue,
    heap: &mut boa_heap::Heap,
) -> Option<crate::object::shape::Shape> {
    if object.is_prototype_or_watched() || !has_ordinary_property_methods(object.vtable()) {
        return None;
    }
    {
        let borrowed = object.borrow();
        if !borrowed.extensible() || borrowed.properties().get(key).is_some() {
            return None;
        }
    }

    let mut current = object.prototype();
    while let Some(prototype) = current {
        if !has_ordinary_property_methods(prototype.vtable()) {
            return None;
        }
        let borrowed = prototype.borrow();
        if borrowed.properties().get(key).is_some() {
            return None;
        }
        current = borrowed.shape().prototype();
    }

    let from = object.borrow().shape().to_shape();
    object.borrow_mut().properties_mut().insert_in(
        key,
        PropertyDescriptor::builder()
            .value(value)
            .writable(true)
            .enumerable(true)
            .configurable(true)
            .build(),
        heap,
    );
    Some(from)
}

fn set_by_name(
    value: RegisterOperand,
    value_object: &JsValue,
    receiver: &JsValue,
    index: IndexOperand,
    fb_slot: IndexOperand,
    context: &mut Context,
) -> JsResult<()> {
    let value = context.vm.get_register(value.into());
    let slot_idx = u32::from(fb_slot);
    let same_obj = value_object
        .as_object()
        .zip(receiver.as_object())
        .is_some_and(|(a, b)| JsObject::equals(&a, &b));

    if same_obj && let Some(fb) = context.vm.frame().feedback.get() {
        let state = FeedbackVector::ic_state(fb, slot_idx);
        if state == FeedbackIcState::Megamorphic {
            let name = context.vm.frame().code_block().ic[usize::from(index)].clone();
            if try_megamorphic_set(value_object, &name, &value, context) {
                return Ok(());
            }
        } else if state != FeedbackIcState::Uninitialized
            && run_ic_chain_set(fb, slot_idx, value_object, None, &value, context)?
        {
            return Ok(());
        }
    }

    if value_object.is_null_or_undefined() {
        let name = context.vm.frame().code_block().ic[usize::from(index)].clone();
        return Err(nullish_base_error(value_object, Some(&name.into()), true));
    }
    let object = value_object.to_object(context)?;

    let ic_idx = usize::from(index);
    let is_receiver = receiver
        .as_object()
        .is_some_and(|recv| JsObject::equals(&object, &recv));
    let name_str = context.vm.frame().code_block().ic[ic_idx].clone();
    let name: PropertyKey = name_str.clone().into();
    if is_receiver
        && let Some(from) = set_new_own_property(&object, &name, value.clone(), &mut context.heap)
    {
        if name_str != js_str!("length")
            && let Some(fb) = context.vm.frame().feedback.get()
        {
            let attached = attach_add_named(fb, slot_idx, &from, &name, &object, context);
            if !attached && let Some(live_fb) = context.vm.frame().feedback.get() {
                if FeedbackVector::ic_state(live_fb, slot_idx) != FeedbackIcState::Megamorphic {
                    FeedbackVector::set_ic_head(
                        live_fb,
                        slot_idx,
                        FeedbackIcState::Megamorphic,
                        None,
                    );
                }
            }
        }
        return Ok(());
    }

    let prop_ctx = &mut InternalMethodPropertyContext::new(context);
    let succeeded = object.__set__(name.clone(), value, receiver.clone(), prop_ctx)?;
    if !succeeded && prop_ctx.vm.frame().code_block.strict() {
        return Err(crate::object::operations::set_property_error(&object, &name, receiver).into());
    }

    let prop_slot = *prop_ctx.slot();
    if succeeded
        && same_obj
        && name_str != js_str!("length")
        && let Some(fb) = prop_ctx.vm.frame().feedback.get()
    {
        let attached = prop_slot.is_cacheable()
            && attach_set_named(fb, slot_idx, &name_str, &object, prop_slot, prop_ctx);
        if !attached && let Some(live_fb) = prop_ctx.vm.frame().feedback.get() {
            if FeedbackVector::ic_state(live_fb, slot_idx) != FeedbackIcState::Megamorphic {
                FeedbackVector::set_ic_head(live_fb, slot_idx, FeedbackIcState::Megamorphic, None);
            }
        }
    }

    Ok(())
}

/// `SetPropertyByName` implements the Opcode Operation for `Opcode::SetPropertyByName`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByName;

impl SetPropertyByName {
    #[inline(always)]
    pub(crate) fn operation(
        (value, object, index, slot): (
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let object = context.vm.get_register(object.into());
        set_by_name(value, &object, &object, index, slot, context)
    }
}

impl Operation for SetPropertyByNameWithThis {
    const NAME: &'static str = "SetPropertyByNameWithThis";
    const INSTRUCTION: &'static str = "INST - SetPropertyByNameWithThis";
    const COST: u8 = 4;
}

/// `SetPropertyByNameWithThis` implements the Opcode Operation for `Opcode::SetPropertyByNameWithThis`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByNameWithThis;

impl SetPropertyByNameWithThis {
    #[inline(always)]
    pub(crate) fn operation(
        (value, receiver, object, index, slot): (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let value_object = context.vm.get_register(object.into());
        let receiver = context.vm.get_register(receiver.into());
        set_by_name(value, &value_object, &receiver, index, slot, context)
    }
}

impl Operation for SetPropertyByName {
    const NAME: &'static str = "SetPropertyByName";
    const INSTRUCTION: &'static str = "INST - SetPropertyByName";
    const COST: u8 = 4;
}

/// `SetPropertyByValue` implements the Opcode Operation for `Opcode::SetPropertyByValue`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByValue;

impl SetPropertyByValue {
    #[inline(always)]
    pub(crate) fn operation(
        (value, key, receiver, object, fb_slot): (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let value = context.vm.get_register(value.into());
        let key_val = context.vm.get_register(key.into());
        let receiver = context.vm.get_register(receiver.into());
        let object_val = context.vm.get_register(object.into());
        let slot_idx = u32::from(fb_slot);
        let same_obj = object_val
            .as_object()
            .zip(receiver.as_object())
            .is_some_and(|(a, b)| JsObject::equals(&a, &b));

        if same_obj
            && key_val.as_i32().is_some_and(|i| i >= 0)
            && let Some(fb) = context.vm.frame().feedback.get()
            && FeedbackVector::ic_state(fb, slot_idx) != FeedbackIcState::Uninitialized
            && run_ic_chain_set(fb, slot_idx, &object_val, Some(&key_val), &value, context)?
        {
            return Ok(());
        }

        if object_val.is_null_or_undefined() {
            return Err(nullish_base_error(&object_val, Some(&key_val), true));
        }
        let object = object_val.to_object(context)?;
        let key_prop = key_val.to_property_key(context)?;

        'fast_path: {
            if let PropertyKey::Index(index) = &key_prop
                && receiver
                    .as_object()
                    .is_some_and(|recv| JsObject::equals(&object, &recv))
            {
                if object.is_array() && !object.is_prototype_or_watched() {
                    let array_proto = context
                        .protectors()
                        .is_intact(crate::object::protectors::ProtectorKind::NoElements)
                        .then(|| {
                            context
                                .intrinsics()
                                .constructors()
                                .array()
                                .prototype()
                                .cell_ptr()
                        });
                    let stored = {
                        let mut object_borrowed = object.borrow_mut();
                        if !object_borrowed.extensible() {
                            break 'fast_path;
                        }
                        let default_proto_clean = array_proto.is_some()
                            && object_borrowed.shape().prototype_ptr() == array_proto;
                        object_borrowed.properties_mut().set_dense_array_element_in(
                            index.get(),
                            &value,
                            default_proto_clean,
                            &mut context.heap,
                        )
                    };
                    if stored {
                        if same_obj
                            && key_val.as_i32().is_some_and(|i| i >= 0)
                            && let Some(fb) = context.vm.frame().feedback.get()
                        {
                            attach_set_keyed(fb, slot_idx, &object, true, false, context);
                        }
                        return Ok(());
                    }
                }

                if let Some(result) =
                    typed_array_element_set_shortcut(&object, index.get(), &value, context)
                {
                    if result.is_ok()
                        && same_obj
                        && key_val.as_i32().is_some_and(|i| i >= 0)
                        && let Some(fb) = context.vm.frame().feedback.get()
                    {
                        attach_set_keyed(fb, slot_idx, &object, false, true, context);
                    }
                    return result;
                }
            }
        }

        let succeeded = object.__set__(
            key_prop.clone(),
            value,
            receiver.clone(),
            &mut context.into(),
        )?;
        if !succeeded && context.vm.frame().code_block.strict() {
            return Err(crate::object::operations::set_property_error(
                &object, &key_prop, &receiver,
            )
            .into());
        }

        if same_obj
            && (!object.is_array() || !key_val.as_i32().is_some_and(|i| i >= 0))
            && let Some(fb) = context.vm.frame().feedback.get()
            && FeedbackVector::ic_state(fb, slot_idx) == FeedbackIcState::Uninitialized
        {
            FeedbackVector::set_ic_head(fb, slot_idx, FeedbackIcState::Megamorphic, None);
        }

        Ok(())
    }
}

impl Operation for SetPropertyByValue {
    const NAME: &'static str = "SetPropertyByValue";
    const INSTRUCTION: &'static str = "INST - SetPropertyByValue";
    const COST: u8 = 4;
}

/// `SetPropertyGetterByName` implements the Opcode Operation for `Opcode::SetPropertyGetterByName`
///
/// Operation:
///  - Sets a getter property by name of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyGetterByName;

impl SetPropertyGetterByName {
    #[inline(always)]
    pub(crate) fn operation(
        (object, value, index): (RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let object = context.vm.get_register(object.into());
        let value = context.vm.get_register(value.into());
        let name = context
            .vm
            .frame()
            .code_block()
            .constant_string(index.into())
            .into();

        let object = object.to_object(context)?;
        let set = object
            .__get_own_property__(&name, &mut InternalMethodPropertyContext::new(context))?
            .as_ref()
            .and_then(PropertyDescriptor::set)
            .cloned();
        object.__define_own_property__(
            &name,
            PropertyDescriptor::builder()
                .maybe_get(Some(value.clone()))
                .maybe_set(set)
                .enumerable(true)
                .configurable(true)
                .build(),
            &mut InternalMethodPropertyContext::new(context),
        )?;
        Ok(())
    }
}

impl Operation for SetPropertyGetterByName {
    const NAME: &'static str = "SetPropertyGetterByName";
    const INSTRUCTION: &'static str = "INST - SetPropertyGetterByName";
    const COST: u8 = 4;
}

/// `SetPropertyGetterByValue` implements the Opcode Operation for `Opcode::SetPropertyGetterByValue`
///
/// Operation:
///  - Sets a getter property by value of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyGetterByValue;

impl SetPropertyGetterByValue {
    #[inline(always)]
    pub(crate) fn operation(
        (value, key, object): (RegisterOperand, RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let value = context.vm.get_register(value.into());
        let key = context.vm.get_register(key.into());
        let object = context.vm.get_register(object.into());
        let object = object.to_object(context)?;
        let name = key.to_property_key(context)?;

        let set = object
            .__get_own_property__(&name, &mut InternalMethodPropertyContext::new(context))?
            .as_ref()
            .and_then(PropertyDescriptor::set)
            .cloned();
        object.__define_own_property__(
            &name,
            PropertyDescriptor::builder()
                .maybe_get(Some(value.clone()))
                .maybe_set(set)
                .enumerable(true)
                .configurable(true)
                .build(),
            &mut InternalMethodPropertyContext::new(context),
        )?;
        Ok(())
    }
}

impl Operation for SetPropertyGetterByValue {
    const NAME: &'static str = "SetPropertyGetterByValue";
    const INSTRUCTION: &'static str = "INST - SetPropertyGetterByValue";
    const COST: u8 = 4;
}

/// `SetPropertySetterByName` implements the Opcode Operation for `Opcode::SetPropertySetterByName`
///
/// Operation:
///  - Sets a setter property by name of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertySetterByName;

impl SetPropertySetterByName {
    #[inline(always)]
    pub(crate) fn operation(
        (object, value, index): (RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let object = context.vm.get_register(object.into());
        let value = context.vm.get_register(value.into());
        let name = context
            .vm
            .frame()
            .code_block()
            .constant_string(index.into())
            .into();

        let object = object.to_object(context)?;

        let get = object
            .__get_own_property__(&name, &mut InternalMethodPropertyContext::new(context))?
            .as_ref()
            .and_then(PropertyDescriptor::get)
            .cloned();
        object.__define_own_property__(
            &name,
            PropertyDescriptor::builder()
                .maybe_set(Some(value.clone()))
                .maybe_get(get)
                .enumerable(true)
                .configurable(true)
                .build(),
            &mut InternalMethodPropertyContext::new(context),
        )?;
        Ok(())
    }
}

impl Operation for SetPropertySetterByName {
    const NAME: &'static str = "SetPropertySetterByName";
    const INSTRUCTION: &'static str = "INST - SetPropertySetterByName";
    const COST: u8 = 4;
}

/// `SetPropertySetterByValue` implements the Opcode Operation for `Opcode::SetPropertySetterByValue`
///
/// Operation:
///  - Sets a setter property by value of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertySetterByValue;

impl SetPropertySetterByValue {
    #[inline(always)]
    pub(crate) fn operation(
        (value, key, object): (RegisterOperand, RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let value = context.vm.get_register(value.into());
        let key = context.vm.get_register(key.into());
        let object = context.vm.get_register(object.into());

        let object = object.to_object(context)?;
        let name = key.to_property_key(context)?;

        let get = object
            .__get_own_property__(&name, &mut InternalMethodPropertyContext::new(context))?
            .as_ref()
            .and_then(PropertyDescriptor::get)
            .cloned();
        object.__define_own_property__(
            &name,
            PropertyDescriptor::builder()
                .maybe_set(Some(value.clone()))
                .maybe_get(get)
                .enumerable(true)
                .configurable(true)
                .build(),
            &mut InternalMethodPropertyContext::new(context),
        )?;
        Ok(())
    }
}

impl Operation for SetPropertySetterByValue {
    const NAME: &'static str = "SetPropertySetterByValue";
    const INSTRUCTION: &'static str = "INST - SetPropertySetterByValue";
    const COST: u8 = 4;
}

/// `SetFunctionName` implements the Opcode Operation for `Opcode::SetFunctionName`
///
/// Operation:
///  - Sets the name of a function object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetFunctionName;

impl SetFunctionName {
    #[inline(always)]
    pub(crate) fn operation(
        (function, name, prefix): (RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let function = context.vm.get_register(function.into());
        let name = context.vm.get_register(name.into());
        let name = match name.variant() {
            JsVariant::String(name) => PropertyKey::from(name.clone()),
            JsVariant::Symbol(name) => PropertyKey::from(name.clone()),
            _ => unreachable!(),
        };

        let prefix = match u32::from(prefix) {
            1 => Some(js_str!("get")),
            2 => Some(js_str!("set")),
            _ => None,
        };

        set_function_name(
            &function
                .as_object()
                .js_expect("function is not an object")?,
            &name,
            prefix,
            context,
        )?;
        Ok(())
    }
}

impl Operation for SetFunctionName {
    const NAME: &'static str = "SetFunctionName";
    const INSTRUCTION: &'static str = "INST - SetFunctionName";
    const COST: u8 = 4;
}
