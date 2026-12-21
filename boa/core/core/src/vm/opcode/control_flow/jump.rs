use crate::{
    Context, JsResult,
    vm::{
        feedback::{FeedbackVector, record_compare_feedback},
        opcode::{Address, IndexOperand, Operation, RegisterOperand},
    },
};
use thin_vec::ThinVec;

/// `Jump` implements the Opcode Operation for `Opcode::Jump`
///
/// Operation:
///  - Unconditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct Jump;

impl Jump {
    #[inline(always)]
    pub fn operation(address: Address, context: &mut Context) {
        context.vm.frame_mut().pc = u32::from(address);
    }
}

impl Operation for Jump {
    const NAME: &'static str = "Jump";
    const INSTRUCTION: &'static str = "INST - Jump";
    const COST: u8 = 1;
}

/// `JumpLoop` implements the Opcode Operation for `Opcode::JumpLoop`.
///
/// Operation:
///  - Loop back-edge jump combining loop-iteration-limit enforcement, tiering budget deduction,
///    and periodic GC/interrupt safepoint polling.
#[derive(Debug, Clone, Copy)]
pub struct JumpLoop;

impl JumpLoop {
    #[inline(always)]
    pub fn operation(address: Address, context: &mut Context) -> JsResult<()> {
        let target = u32::from(address);
        let max = context.vm.runtime_limits.loop_iteration_limit();
        let frame = context.vm.frame_mut();
        let prev = frame.loop_iteration_count;
        if prev > max {
            return Err(crate::error::RuntimeLimitError::LoopIteration.into());
        }
        frame.loop_iteration_count = prev.wrapping_add(1);
        let back_dist = frame.pc.saturating_sub(target).clamp(1, 256) as i32;
        frame.pc = target;

        if let Some(fb) = frame.feedback.get() {
            if FeedbackVector::deduct_budget(fb, back_dist) {
                FeedbackVector::increment_ticks(fb);
                FeedbackVector::reset_budget(fb, crate::vm::interp::INITIAL_TIERING_BUDGET);
                context.tiering_safepoint()?;
            }
        } else {
            // Materialize a per-function/script FeedbackVector once a single activation runs a
            // real loop (>= 32 back-edges), using the frame-local counter so inner hot callees
            // resetting `vm.tiering_budget` can never starve outer OSR tier-up.
            const LOOP_FEEDBACK_MATERIALIZE_ITERS: u64 = 32;
            let remaining = context.vm.tiering_budget.get() - back_dist;
            if prev >= LOOP_FEEDBACK_MATERIALIZE_ITERS || remaining <= 0 {
                crate::builtins::function::materialize_frame_feedback_on_loop_hot(context);
                context.tiering_safepoint()?;
            } else {
                context.vm.tiering_budget.set(remaining);
            }
        }
        Ok(())
    }
}

impl Operation for JumpLoop {
    const NAME: &'static str = "JumpLoop";
    const INSTRUCTION: &'static str = "INST - JumpLoop";
    const COST: u8 = 2;
}

// `JumpIfTrue` implements the Opcode Operation for `Opcode::JumpIfTrue`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfTrue;

impl JumpIfTrue {
    #[inline(always)]
    pub fn operation((address, value): (Address, RegisterOperand), context: &mut Context) {
        let value = context.vm.get_register_slot(value.into());
        if value.to_boolean() {
            context.vm.frame_mut().pc = u32::from(address);
        }
    }
}

impl Operation for JumpIfTrue {
    const NAME: &'static str = "JumpIfTrue";
    const INSTRUCTION: &'static str = "INST - JumpIfTrue";
    const COST: u8 = 1;
}

/// `JumpIfFalse` implements the Opcode Operation for `Opcode::JumpIfFalse`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfFalse;

impl JumpIfFalse {
    #[inline(always)]
    pub fn operation((address, value): (Address, RegisterOperand), context: &mut Context) {
        let value = context.vm.get_register_slot(value.into());
        if !value.to_boolean() {
            context.vm.frame_mut().pc = u32::from(address);
        }
    }
}

impl Operation for JumpIfFalse {
    const NAME: &'static str = "JumpIfFalse";
    const INSTRUCTION: &'static str = "INST - JumpIfFalse";
    const COST: u8 = 1;
}

/// `JumpIfNotUndefined` implements the Opcode Operation for `Opcode::JumpIfNotUndefined`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotUndefined;

impl JumpIfNotUndefined {
    #[inline(always)]
    pub fn operation((address, value): (Address, RegisterOperand), context: &mut Context) {
        let value = context.vm.get_register_slot(value.into());
        if !value.is_undefined() {
            context.vm.frame_mut().pc = u32::from(address);
        }
    }
}

impl Operation for JumpIfNotUndefined {
    const NAME: &'static str = "JumpIfNotUndefined";
    const INSTRUCTION: &'static str = "INST - JumpIfNotUndefined";
    const COST: u8 = 1;
}

/// `JumpIfNullOrUndefined` implements the Opcode Operation for `Opcode::JumpIfNullOrUndefined`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNullOrUndefined;

impl JumpIfNullOrUndefined {
    #[inline(always)]
    pub fn operation((address, value): (Address, RegisterOperand), context: &mut Context) {
        let value = context.vm.get_register_slot(value.into());
        if value.is_null_or_undefined() {
            context.vm.frame_mut().pc = u32::from(address);
        }
    }
}

impl Operation for JumpIfNullOrUndefined {
    const NAME: &'static str = "JumpIfNullOrUndefined";
    const INSTRUCTION: &'static str = "INST - JumpIfNullOrUndefined";
    const COST: u8 = 1;
}

/// `JumpIfNotLessThan` implements the Opcode Operation for `Opcode::JumpIfNotLessThan`
///
/// Operation:
///  - Fused `<` comparison + conditional jump. Jumps if `!(lhs < rhs)`.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotLessThan;

impl JumpIfNotLessThan {
    #[inline(always)]
    pub fn operation(
        (address, lhs, rhs, slot): (Address, RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        if let Some(fb) = context.vm.frame().feedback.get() {
            let lhs_raw = context.vm.get_register_slot(lhs.into()).raw();
            let rhs_raw = context.vm.get_register_slot(rhs.into()).raw();
            record_compare_feedback(fb, u32::from(slot), lhs_raw, rhs_raw);
        }
        let lhs = context.vm.get_register(lhs.into());
        let rhs = context.vm.get_register(rhs.into());
        if let Some(result) = lhs.lt_fast(&rhs) {
            if !result {
                context.vm.frame_mut().pc = u32::from(address);
            }
            return Ok(());
        }
        if !lhs.lt(&rhs, context)? {
            context.vm.frame_mut().pc = u32::from(address);
        }
        Ok(())
    }
}

impl Operation for JumpIfNotLessThan {
    const NAME: &'static str = "JumpIfNotLessThan";
    const INSTRUCTION: &'static str = "INST - JumpIfNotLessThan";
    const COST: u8 = 2;
}

/// `JumpIfNotLessThanOrEqual` implements the Opcode Operation for `Opcode::JumpIfNotLessThanOrEqual`
///
/// Operation:
///  - Fused `<=` comparison + conditional jump. Jumps if `!(lhs <= rhs)`.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotLessThanOrEqual;

impl JumpIfNotLessThanOrEqual {
    #[inline(always)]
    pub fn operation(
        (address, lhs, rhs, slot): (Address, RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        if let Some(fb) = context.vm.frame().feedback.get() {
            let lhs_raw = context.vm.get_register_slot(lhs.into()).raw();
            let rhs_raw = context.vm.get_register_slot(rhs.into()).raw();
            record_compare_feedback(fb, u32::from(slot), lhs_raw, rhs_raw);
        }
        let lhs = context.vm.get_register(lhs.into());
        let rhs = context.vm.get_register(rhs.into());
        if let Some(result) = lhs.le_fast(&rhs) {
            if !result {
                context.vm.frame_mut().pc = u32::from(address);
            }
            return Ok(());
        }
        if !lhs.le(&rhs, context)? {
            context.vm.frame_mut().pc = u32::from(address);
        }
        Ok(())
    }
}

impl Operation for JumpIfNotLessThanOrEqual {
    const NAME: &'static str = "JumpIfNotLessThanOrEqual";
    const INSTRUCTION: &'static str = "INST - JumpIfNotLessThanOrEqual";
    const COST: u8 = 2;
}

/// `JumpIfNotGreaterThan` implements the Opcode Operation for `Opcode::JumpIfNotGreaterThan`
///
/// Operation:
///  - Fused `>` comparison + conditional jump. Jumps if `!(lhs > rhs)`.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotGreaterThan;

impl JumpIfNotGreaterThan {
    #[inline(always)]
    pub fn operation(
        (address, lhs, rhs, slot): (Address, RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        if let Some(fb) = context.vm.frame().feedback.get() {
            let lhs_raw = context.vm.get_register_slot(lhs.into()).raw();
            let rhs_raw = context.vm.get_register_slot(rhs.into()).raw();
            record_compare_feedback(fb, u32::from(slot), lhs_raw, rhs_raw);
        }
        let lhs = context.vm.get_register(lhs.into());
        let rhs = context.vm.get_register(rhs.into());
        if let Some(result) = lhs.gt_fast(&rhs) {
            if !result {
                context.vm.frame_mut().pc = u32::from(address);
            }
            return Ok(());
        }
        if !lhs.gt(&rhs, context)? {
            context.vm.frame_mut().pc = u32::from(address);
        }
        Ok(())
    }
}

impl Operation for JumpIfNotGreaterThan {
    const NAME: &'static str = "JumpIfNotGreaterThan";
    const INSTRUCTION: &'static str = "INST - JumpIfNotGreaterThan";
    const COST: u8 = 2;
}

/// `JumpIfNotGreaterThanOrEqual` implements the Opcode Operation for `Opcode::JumpIfNotGreaterThanOrEqual`
///
/// Operation:
///  - Fused `>=` comparison + conditional jump. Jumps if `!(lhs >= rhs)`.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotGreaterThanOrEqual;

impl JumpIfNotGreaterThanOrEqual {
    #[inline(always)]
    pub fn operation(
        (address, lhs, rhs, slot): (Address, RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        if let Some(fb) = context.vm.frame().feedback.get() {
            let lhs_raw = context.vm.get_register_slot(lhs.into()).raw();
            let rhs_raw = context.vm.get_register_slot(rhs.into()).raw();
            record_compare_feedback(fb, u32::from(slot), lhs_raw, rhs_raw);
        }
        let lhs = context.vm.get_register(lhs.into());
        let rhs = context.vm.get_register(rhs.into());
        if let Some(result) = lhs.ge_fast(&rhs) {
            if !result {
                context.vm.frame_mut().pc = u32::from(address);
            }
            return Ok(());
        }
        if !lhs.ge(&rhs, context)? {
            context.vm.frame_mut().pc = u32::from(address);
        }
        Ok(())
    }
}

impl Operation for JumpIfNotGreaterThanOrEqual {
    const NAME: &'static str = "JumpIfNotGreaterThanOrEqual";
    const INSTRUCTION: &'static str = "INST - JumpIfNotGreaterThanOrEqual";
    const COST: u8 = 2;
}

/// `JumpIfNotEqual` implements the Opcode Operation for `Opcode::JumpIfNotEqual`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpIfNotEqual;

impl JumpIfNotEqual {
    #[inline(always)]
    pub fn operation(
        (address, lhs, rhs): (Address, RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) {
        let lhs = context.vm.get_register_slot(lhs.into());
        let rhs = context.vm.get_register_slot(rhs.into());
        if lhs != rhs {
            context.vm.frame_mut().pc = u32::from(address);
        }
    }
}

impl Operation for JumpIfNotEqual {
    const NAME: &'static str = "JumpIfNotEqual";
    const INSTRUCTION: &'static str = "INST - JumpIfNotEqual";
    const COST: u8 = 1;
}

/// `JumpTable` implements the Opcode Operation for `Opcode::JumpTable`
///
/// Operation:
///  - Conditional jump to address.
#[derive(Debug, Clone, Copy)]
pub struct JumpTable;

impl JumpTable {
    #[inline(always)]
    pub fn operation((index, addresses): (u32, ThinVec<Address>), context: &mut Context) {
        let value = context.vm.get_register_slot(index as usize);
        let Some(offset) = value.as_i32().map(|i| i as usize) else {
            return;
        };

        let Some(pc) = addresses.get(offset).copied() else {
            return;
        };

        context.vm.frame_mut().pc = u32::from(pc);
    }
}

impl Operation for JumpTable {
    const NAME: &'static str = "JumpTable";
    const INSTRUCTION: &'static str = "INST - JumpTable";
    const COST: u8 = 5;
}
