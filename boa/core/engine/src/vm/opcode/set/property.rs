use crate::JsExpect;
use crate::JsValue;
use crate::value::JsVariant;
use crate::vm::opcode::{IndexOperand, RegisterOperand, nullish_base_error};
use crate::{
    Context, JsObject, JsResult,
    builtins::{
        function::set_function_name, typed_array::object::typed_array_element_set_shortcut,
    },
    object::{internal_methods::InternalMethodPropertyContext, shape::slot::SlotAttributes},
    property::{PropertyDescriptor, PropertyKey},
    vm::{
        inline_cache::{AddCache, InlineCache, has_ordinary_property_methods},
        opcode::Operation,
    },
};
use boa_macros::js_str;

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

/// Sets through the inline cache if it has a valid entry for the object, returning whether it did.
///
/// Only a setter in the prototype and an own data property are cached: a data property in the
/// prototype is never cacheable (the write creates an own property), so such an entry would be
/// a bug, and is treated as a miss.
fn cached_set(
    index: IndexOperand,
    object: &JsObject,
    receiver: &JsValue,
    value: &JsValue,
    context: &mut Context,
) -> JsResult<bool> {
    let ic = &context.vm.frame().code_block().ic[usize::from(index)];
    let object_borrowed = object.borrow();
    let Some((slot, setter)) = ic.get(object_borrowed.shape(), object_borrowed.properties(), true)
    else {
        return Ok(false);
    };

    if slot.attributes.is_accessor_descriptor() {
        // No setter function is for `[[Set]]` to decide: it fails, and a strict function throws.
        let Some(setter) = setter.as_object().filter(|_| slot.attributes.has_set()) else {
            return Ok(false);
        };
        drop(object_borrowed);
        setter.call(receiver, std::slice::from_ref(value), context)?;
        return Ok(true);
    }

    if slot.attributes.contains(SlotAttributes::PROTOTYPE) || object.is_prototype_or_watched() {
        return Ok(false);
    }
    drop(object_borrowed);
    let mut object_borrowed = object.borrow_mut();
    if !object_borrowed.properties().has_live_slot(slot.index) {
        return Ok(false);
    }
    object_borrowed
        .properties_mut()
        .set_slot_value(slot.index, value.clone());
    Ok(true)
}

fn set_by_name(
    value: RegisterOperand,
    value_object: &JsValue,
    receiver: &JsValue,
    index: IndexOperand,
    context: &mut Context,
) -> JsResult<()> {
    let value = context.vm.get_register(value.into()).clone();

    if value_object.is_null_or_undefined() {
        let name = context.vm.frame().code_block().ic[usize::from(index)]
            .name
            .clone();
        return Err(nullish_base_error(value_object, Some(&name.into()), true));
    }
    let object = value_object.to_object(context)?;

    if cached_set(index, &object, receiver, &value, context)? {
        return Ok(());
    }

    let ic_idx = usize::from(index);
    // `[[Set]]` inserts on the receiver, so the shortcuts only apply when the receiver is the
    // object being written through.
    let is_receiver = receiver
        .as_object()
        .is_some_and(|receiver| JsObject::equals(&object, &receiver));
    if is_receiver
        && context.vm.frame().code_block().ic[ic_idx]
            .adds
            .add(&object, &value, &mut context.heap)
    {
        return Ok(());
    }
    let name: PropertyKey = context.vm.frame().code_block().ic[ic_idx]
        .name
        .clone()
        .into();
    if is_receiver
        && let Some(from) = set_new_own_property(&object, &name, value.clone(), &mut context.heap)
    {
        if let Some(entry) = AddCache::prepare_record(&from, &name, &object, &mut context.heap) {
            context.vm.frame().code_block().ic[ic_idx]
                .adds
                .push_entry(entry);
        }
        return Ok(());
    }

    let context = &mut InternalMethodPropertyContext::new(context);
    let succeeded = object.__set__(name.clone(), value.clone(), receiver.clone(), context)?;
    if !succeeded && context.vm.frame().code_block.strict() {
        return Err(crate::object::operations::set_property_error(&object, &name, receiver).into());
    }

    // Cache the property. A set of `length` is never cached: on an array it has to run
    // ArraySetLength (convert, validate, truncate), not overwrite the slot, and an
    // ordinary object can share an array's shape, so the shape alone can't tell them apart.
    let slot = *context.slot();
    if succeeded
        && slot.is_cacheable()
        && !matches!(&name, PropertyKey::String(s) if *s == js_str!("length"))
    {
        InlineCache::record_in_frame(ic_idx, &object, slot, true, context);
    }

    Ok(())
}

/// `SetPropertyByName` implements the Opcode Operation for `Opcode::SetPropertyByName`
///
/// Operation:
///  - Sets a property by name of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByName;

impl SetPropertyByName {
    #[inline(always)]
    pub(crate) fn operation(
        (value, object, index): (RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let object = context.vm.get_register(object.into()).clone();
        set_by_name(value, &object, &object, index, context)
    }
}

impl Operation for SetPropertyByNameWithThis {
    const NAME: &'static str = "SetPropertyByNameWithThis";
    const INSTRUCTION: &'static str = "INST - SetPropertyByNameWithThis";
    const COST: u8 = 4;
}

/// `SetPropertyByNameWithThis` implements the Opcode Operation for `Opcode::SetPropertyByNameWithThis`
///
/// Operation:
///  - Sets a property by name of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByNameWithThis;

impl SetPropertyByNameWithThis {
    #[inline(always)]
    pub(crate) fn operation(
        (value, receiver, object, index): (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let value_object = context.vm.get_register(object.into()).clone();
        let receiver = context.vm.get_register(receiver.into()).clone();
        set_by_name(value, &value_object, &receiver, index, context)
    }
}

impl Operation for SetPropertyByName {
    const NAME: &'static str = "SetPropertyByName";
    const INSTRUCTION: &'static str = "INST - SetPropertyByName";
    const COST: u8 = 4;
}

/// `SetPropertyByValue` implements the Opcode Operation for `Opcode::SetPropertyByValue`
///
/// Operation:
///  - Sets a property by value of an object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SetPropertyByValue;

impl SetPropertyByValue {
    #[inline(always)]
    pub(crate) fn operation(
        (value, key, receiver, object): (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let value = context.vm.get_register(value.into()).clone();
        let key = context.vm.get_register(key.into()).clone();
        let receiver = context.vm.get_register(receiver.into()).clone();
        let object = context.vm.get_register(object.into()).clone();
        if object.is_null_or_undefined() {
            return Err(nullish_base_error(&object, Some(&key), true));
        }
        let object = object.to_object(context)?;

        let key = key.to_property_key(context)?;

        // Fast Path: both shortcuts store on `object`, which is where `[[Set]]` stores only when
        // the receiver is that object; `super[key] = value` has the prototype as `object`.
        'fast_path: {
            if let PropertyKey::Index(index) = &key
                && receiver
                    .as_object()
                    .is_some_and(|receiver| JsObject::equals(&object, &receiver))
            {
                if object.is_array() && !object.is_prototype_or_watched() {
                    let mut object_borrowed = object.borrow_mut();

                    // Cannot modify if not extensible.
                    if !object_borrowed.extensible() {
                        break 'fast_path;
                    }

                    if object_borrowed.properties_mut().set_dense_existing_in(
                        index.get(),
                        &value,
                        &mut context.heap,
                    ) {
                        return Ok(());
                    }
                }

                // The typed array shortcut also refuses a conversion that could run user code.
                if let Some(result) =
                    typed_array_element_set_shortcut(&object, index.get(), &value, context)
                {
                    #[cfg(feature = "jit")]
                    context.vm.frame().code_block.jit.note_typed_element();
                    return result;
                }
            }
        }

        // Slow path:
        let succeeded = object.__set__(
            key.clone(),
            value.clone(),
            receiver.clone(),
            &mut context.into(),
        )?;
        if !succeeded && context.vm.frame().code_block.strict() {
            return Err(
                crate::object::operations::set_property_error(&object, &key, &receiver).into(),
            );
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
        let object = context.vm.get_register(object.into()).clone();
        let value = context.vm.get_register(value.into()).clone();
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
        let value = context.vm.get_register(value.into()).clone();
        let key = context.vm.get_register(key.into()).clone();
        let object = context.vm.get_register(object.into()).clone();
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
        let object = context.vm.get_register(object.into()).clone();
        let value = context.vm.get_register(value.into()).clone();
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
        let value = context.vm.get_register(value.into()).clone();
        let key = context.vm.get_register(key.into()).clone();
        let object = context.vm.get_register(object.into()).clone();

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
        let function = context.vm.get_register(function.into()).clone();
        let name = context.vm.get_register(name.into()).clone();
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
