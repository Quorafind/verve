use boa_jit_abi::FeedbackIcState;
use boa_string::StaticJsStrings;

use crate::{
    Context, JsObject, JsResult, JsString, JsValue,
    builtins::typed_array::object::{
        typed_array_element_get_shortcut, typed_array_length_guard, typed_array_length_read,
    },
    object::internal_methods::InternalMethodPropertyContext,
    property::PropertyKey,
    vm::{
        cache_ir::{
            IcKind, attach_get_keyed, attach_get_length, attach_get_named,
            interp::try_load_own_register, run_ic_chain_get, try_megamorphic_get,
        },
        feedback::FeedbackVector,
        opcode::{IndexOperand, Operation, RegisterOperand, nullish_base_error},
    },
};

#[inline(always)]
fn same_receiver(object: &JsValue, receiver: &JsValue) -> bool {
    // 普通命名读取和 length 传入同一引用，只有独立接收者才需要比较对象身份。
    std::ptr::eq(object, receiver)
        || object
            .with_object(|a| receiver.with_object(|b| JsObject::equals(a, b)))
            .flatten()
            .unwrap_or(false)
}

fn get_by_name<const LENGTH: bool>(
    (dst, object, receiver, index, fb_slot): (
        RegisterOperand,
        &JsValue,
        &JsValue,
        IndexOperand,
        IndexOperand,
    ),
    context: &mut Context,
) -> JsResult<()> {
    let slot_idx = u32::from(fb_slot);
    let can_cache = same_receiver(object, receiver);

    if can_cache && let Some(fb) = context.vm.frame().feedback.get() {
        let state = FeedbackVector::ic_state(fb, slot_idx);
        if state == FeedbackIcState::Megamorphic {
            let name = context.vm.frame().code_block().ic[usize::from(index)].clone();
            if let Some(v) = try_megamorphic_get(object, &name, context) {
                context.vm.set_register(dst.into(), v);
                return Ok(());
            }
        } else if state != FeedbackIcState::Uninitialized
            && let Some(v) = run_ic_chain_get(fb, slot_idx, object, None, context)?
        {
            context.vm.set_register(dst.into(), v);
            return Ok(());
        }
    }

    if LENGTH {
        if let Some(obj) = object.as_object()
            && obj.is_array()
        {
            if can_cache && let Some(fb) = context.vm.frame().feedback.get() {
                attach_get_length(fb, slot_idx, object, context);
            }
            context
                .vm
                .set_register(dst.into(), JsValue::new(obj.array_length()));
            return Ok(());
        } else if let Some(string) = object.as_string() {
            if can_cache && let Some(fb) = context.vm.frame().feedback.get() {
                attach_get_length(fb, slot_idx, object, context);
            }
            context
                .vm
                .set_register(dst.into(), (string.len() as u32).into());
            return Ok(());
        } else if let Some(obj) = object.as_object()
            && typed_array_length_guard(&obj, context)
            && let Some(value) = typed_array_length_read(&obj)
        {
            if can_cache && let Some(fb) = context.vm.frame().feedback.get() {
                attach_get_length(fb, slot_idx, object, context);
            }
            context.vm.set_register(dst.into(), value);
            return Ok(());
        }
    }

    if object.is_null_or_undefined() {
        let name = context.vm.frame().code_block().ic[usize::from(index)].clone();
        return Err(nullish_base_error(object, Some(&name.into()), false));
    }

    let is_real_object = object.is_object();
    let base_obj = object.base_class(context)?;
    let name = context.vm.frame().code_block().ic[usize::from(index)].clone();
    let key: PropertyKey = name.clone().into();

    let prop_ctx = &mut InternalMethodPropertyContext::new(context);
    let result = base_obj.__get__(&key, receiver.clone(), prop_ctx)?;

    let prop_slot = *prop_ctx.slot();
    if can_cache && let Some(fb) = prop_ctx.vm.frame().feedback.get() {
        if is_real_object && prop_slot.is_cacheable() {
            let attached = attach_get_named(
                fb,
                slot_idx,
                IcKind::GetNamed,
                &name,
                &base_obj,
                prop_slot,
                prop_ctx,
            );
            // Re-fetch `fb` after `attach_get_named` (which may allocate and trigger moving GC).
            // If this site already had Mono/Poly stubs and just missed on an uncacheable receiver
            // (e.g. dictionary object, own accessor, unique prototype holder), degrade it to
            // `Megamorphic` so T2 stops recompiling the same GuardShape and deopting in a loop.
            if !attached && let Some(live_fb) = prop_ctx.vm.frame().feedback.get() {
                let st = FeedbackVector::ic_state(live_fb, slot_idx);
                if st != FeedbackIcState::Uninitialized && st != FeedbackIcState::Megamorphic {
                    FeedbackVector::set_ic_head(
                        live_fb,
                        slot_idx,
                        FeedbackIcState::Megamorphic,
                        None,
                    );
                }
            }
        } else if !object.is_string() {
            // Proxy, missing property (`undefined`), exotic receiver, or non-string primitive:
            // mark `Megamorphic` so T2 emits a safepoint generic lookup instead of looping on
            // `ShapeMismatch` or `NeedsFeedback`.
            if FeedbackVector::ic_state(fb, slot_idx) != FeedbackIcState::Megamorphic {
                FeedbackVector::set_ic_head(fb, slot_idx, FeedbackIcState::Megamorphic, None);
            }
        }
    }

    prop_ctx.vm.set_register(dst.into(), result);
    Ok(())
}

fn get_by_value<const PUSH_KEY: bool>(
    (dst, key, receiver, object, fb_slot): (
        RegisterOperand,
        RegisterOperand,
        RegisterOperand,
        RegisterOperand,
        IndexOperand,
    ),
    context: &mut Context,
) -> JsResult<()> {
    let key_value = context.vm.get_register(key.into());
    let base = context.vm.get_register(object.into());
    let receiver_val = context.vm.get_register(receiver.into());
    let slot_idx = u32::from(fb_slot);
    let can_cache = u32::from(object) == u32::from(receiver) || same_receiver(&base, &receiver_val);

    if can_cache
        && let Some(_idx_i32) = key_value.as_i32().filter(|&i| i >= 0)
        && let Some(fb) = context.vm.frame().feedback.get()
        && FeedbackVector::ic_state(fb, slot_idx) != FeedbackIcState::Uninitialized
        && let Some(val) = run_ic_chain_get(fb, slot_idx, &base, Some(&key_value), context)?
    {
        // `key` is already a non-negative Int32 index; keep it as Int32 for `PUSH_KEY` so the
        // following `SetPropertyByValue` hits the keyed integer IC instead of stringifying.
        context.vm.set_register(dst.into(), val);
        return Ok(());
    }

    if base.is_null_or_undefined() {
        return Err(nullish_base_error(&base, Some(&key_value), false));
    }
    let object_ref = base.base_class(context)?;
    let key_prop = key_value.to_property_key(context)?;

    match &key_prop {
        PropertyKey::Index(index) => {
            if object_ref.is_array() {
                let element = object_ref
                    .borrow()
                    .properties()
                    .get_dense_property(index.get());
                if let Some(element) = element {
                    if can_cache
                        && key_value.as_i32().is_some_and(|i| i >= 0)
                        && let Some(fb) = context.vm.frame().feedback.get()
                    {
                        attach_get_keyed(fb, slot_idx, &base, true, false, context);
                    }
                    if PUSH_KEY {
                        context
                            .vm
                            .set_register(key.into(), JsValue::new(index.get()));
                    }
                    context.vm.set_register(dst.into(), element);
                    return Ok(());
                }
            } else if let Some(value) = typed_array_element_get_shortcut(&object_ref, index.get()) {
                if can_cache
                    && key_value.as_i32().is_some_and(|i| i >= 0)
                    && let Some(fb) = context.vm.frame().feedback.get()
                {
                    attach_get_keyed(fb, slot_idx, &base, false, true, context);
                }
                if PUSH_KEY {
                    context
                        .vm
                        .set_register(key.into(), JsValue::new(index.get()));
                }
                context.vm.set_register(dst.into(), value);
                return Ok(());
            } else if let Some(string) = base.as_string() {
                let code_unit = string.code_unit_at(index.get() as usize);
                let value = code_unit
                    .map_or_else(JsValue::undefined, |ch| JsString::from_code_unit(ch).into());
                if code_unit.is_some()
                    && can_cache
                    && key_value.as_i32().is_some_and(|i| i >= 0)
                    && let Some(fb) = context.vm.frame().feedback.get()
                {
                    attach_get_keyed(fb, slot_idx, &base, false, false, context);
                }
                if PUSH_KEY {
                    context.vm.set_register(key.into(), key_prop.into());
                }
                context.vm.set_register(dst.into(), value);
                return Ok(());
            }
        }
        PropertyKey::String(string) if *string == StaticJsStrings::LENGTH => {
            if let Some(string) = base.as_string() {
                let value = string.len().into();
                if PUSH_KEY {
                    context.vm.set_register(key.into(), key_prop.into());
                }
                context.vm.set_register(dst.into(), value);
                return Ok(());
            }
        }
        _ => {}
    }

    let result = object_ref.__get__(
        &key_prop,
        receiver_val,
        &mut InternalMethodPropertyContext::new(context),
    )?;

    if can_cache
        && (!object_ref.is_array() || !key_value.as_i32().is_some_and(|i| i >= 0))
        && !base.is_string()
        && let Some(fb) = context.vm.frame().feedback.get()
        && FeedbackVector::ic_state(fb, slot_idx) == FeedbackIcState::Uninitialized
    {
        FeedbackVector::set_ic_head(fb, slot_idx, FeedbackIcState::Megamorphic, None);
    }

    if PUSH_KEY {
        context.vm.set_register(key.into(), key_prop.into());
    }
    context.vm.set_register(dst.into(), result);
    Ok(())
}

#[inline(always)]
fn get_direct_by_name<const LENGTH: bool>(
    (dst, object, index, slot): (RegisterOperand, RegisterOperand, IndexOperand, IndexOperand),
    context: &mut Context,
) -> JsResult<()> {
    // 先取得独立的槽值再写回，同一寄存器既作来源又作目标时也成立。
    if let Some(value) = try_load_own_register(context, object.into(), slot.into()) {
        context.vm.set_register_raw(dst.into(), value);
        return Ok(());
    }
    let object = context.vm.get_register(object.into());
    get_by_name::<LENGTH>((dst, &object, &object, index, slot), context)
}

#[derive(Debug, Clone, Copy)]
pub struct GetLengthProperty;

impl GetLengthProperty {
    #[inline(always)]
    pub fn operation(
        (dst, object, index, slot): (RegisterOperand, RegisterOperand, IndexOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        get_direct_by_name::<true>((dst, object, index, slot), context)
    }
}

impl Operation for GetLengthProperty {
    const NAME: &'static str = "GetLengthProperty";
    const INSTRUCTION: &'static str = "INST - GetLengthProperty";
    const COST: u8 = 4;
}

/// `GetPropertyByName` implements the Opcode Operation for `Opcode::GetPropertyByName`.
#[derive(Debug, Clone, Copy)]
pub struct GetPropertyByName;

impl GetPropertyByName {
    #[inline(always)]
    pub fn operation(
        (dst, object, index, slot): (RegisterOperand, RegisterOperand, IndexOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        get_direct_by_name::<false>((dst, object, index, slot), context)
    }
}

impl Operation for GetPropertyByName {
    const NAME: &'static str = "GetPropertyByName";
    const INSTRUCTION: &'static str = "INST - GetPropertyByName";
    const COST: u8 = 4;
}

/// `GetPropertyByNameWithThis` implements the Opcode Operation for `Opcode::GetPropertyByNameWithThis`.
#[derive(Debug, Clone, Copy)]
pub struct GetPropertyByNameWithThis;

impl GetPropertyByNameWithThis {
    #[inline(always)]
    pub fn operation(
        (dst, receiver, value, index, slot): (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let receiver = context.vm.get_register(receiver.into());
        let object = context.vm.get_register(value.into());
        get_by_name::<false>((dst, &object, &receiver, index, slot), context)
    }
}

impl Operation for GetPropertyByNameWithThis {
    const NAME: &'static str = "GetPropertyByNameWithThis";
    const INSTRUCTION: &'static str = "INST - GetPropertyByNameWithThis";
    const COST: u8 = 4;
}

/// `GetPropertyByValue` implements the Opcode Operation for `Opcode::GetPropertyByValue`.
#[derive(Debug, Clone, Copy)]
pub struct GetPropertyByValue;

impl GetPropertyByValue {
    #[inline(always)]
    pub fn operation(
        args: (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        get_by_value::<false>(args, context)
    }
}

impl Operation for GetPropertyByValue {
    const NAME: &'static str = "GetPropertyByValue";
    const INSTRUCTION: &'static str = "INST - GetPropertyByValue";
    const COST: u8 = 4;
}

/// `GetPropertyByValuePush` implements the Opcode Operation for `Opcode::GetPropertyByValuePush`.
#[derive(Debug, Clone, Copy)]
pub struct GetPropertyByValuePush;

impl GetPropertyByValuePush {
    #[inline(always)]
    pub fn operation(
        args: (
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            RegisterOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        get_by_value::<true>(args, context)
    }
}

impl Operation for GetPropertyByValuePush {
    const NAME: &'static str = "GetPropertyByValuePush";
    const INSTRUCTION: &'static str = "INST - GetPropertyByValuePush";
    const COST: u8 = 4;
}
