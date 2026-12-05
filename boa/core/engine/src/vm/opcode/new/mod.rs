use super::IndexOperand;
use crate::{Context, JsExpect, JsResult, error::JsNativeError, vm::opcode::Operation};

/// `New` implements the Opcode Operation for `Opcode::New`
///
/// Operation:
///  - Call construct on a function.
#[derive(Debug, Clone, Copy)]
pub(crate) struct New;

impl New {
    #[inline(always)]
    pub(super) fn operation(argument_count: IndexOperand, context: &mut Context) -> JsResult<()> {
        let func = context
            .vm
            .stack
            .calling_convention_get_function(argument_count.into());

        let cons = func
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("not a constructor"))?
            .clone();

        context.vm.stack.push(cons.clone()); // Push new.target

        cons.__construct__(argument_count.into()).resolve(context)?;
        Ok(())
    }
}

impl Operation for New {
    const NAME: &'static str = "New";
    const INSTRUCTION: &'static str = "INST - New";
    const COST: u8 = 3;
}

/// `ConstructReg` implements the value-stack-free register-range construct call for `Opcode::ConstructReg`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConstructReg;

impl ConstructReg {
    #[inline(always)]
    pub(super) fn operation(
        (dst, func, args_start, argument_count, slot): (
            super::RegisterOperand,
            super::RegisterOperand,
            super::RegisterOperand,
            IndexOperand,
            IndexOperand,
        ),
        context: &mut Context,
    ) -> JsResult<()> {
        let Some(cons) = context.vm.get_register_slot(func.into()).as_object() else {
            if let Some(fb) = context.vm.frame().feedback.get() {
                crate::vm::feedback::FeedbackVector::record_call_target(fb, u32::from(slot), None);
            }
            return Err(JsNativeError::typ()
                .with_message("not a constructor")
                .into());
        };
        if let Some(fb) = context.vm.frame().feedback.get() {
            crate::vm::feedback::FeedbackVector::record_call_target(
                fb,
                u32::from(slot),
                Some(cons.cell_ptr()),
            );
        }
        let argc = usize::from(argument_count);
        let rp = context.vm.frame().rp as usize;
        let saved_top = context.vm.stack.len();
        let saved_frames = context.vm.frames.len();
        context
            .vm
            .stack
            .push_construct_slots_from_regs(rp, func.into(), args_start.into(), argc);
        let complete = match cons.__construct__(argc).resolve(context) {
            Ok(complete) => complete,
            Err(err) => {
                if context.vm.frames.len() == saved_frames {
                    context.vm.stack.truncate(saved_top);
                }
                return Err(err);
            }
        };
        let dst_idx = u32::from(dst);
        if complete {
            let result = context.vm.stack.pop_raw();
            if dst_idx != crate::vm::CallFrame::DISCARD_RET {
                context.vm.set_register_raw(dst_idx as usize, result);
            }
        } else {
            context.vm.frame_mut().ret_dst = dst_idx;
        }
        Ok(())
    }
}

impl Operation for ConstructReg {
    const NAME: &'static str = "ConstructReg";
    const INSTRUCTION: &'static str = "INST - ConstructReg";
    const COST: u8 = 3;
}

/// `NewSpread` implements the Opcode Operation for `Opcode::NewSpread`
///
/// Operation:
///  - Call construct on a function where the arguments contain spreads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewSpread;

impl NewSpread {
    #[inline(always)]
    pub(super) fn operation((): (), context: &mut Context) -> JsResult<()> {
        // Get the arguments that are stored as an array object on the stack.
        let arguments_array = context.vm.stack.pop();
        let arguments_array_object = arguments_array
            .as_object()
            .js_expect("arguments array in call spread function must be an object")?;
        let arguments = arguments_array_object
            .borrow()
            .properties()
            .to_dense_indexed_properties()
            .js_expect("arguments array in call spread function must be dense")?;

        let func = context.vm.stack.pop();

        let cons = func
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("not a constructor"))?
            .clone();

        let argument_count = arguments.len();
        context.vm.stack.push(func);
        context
            .vm
            .stack
            .calling_convention_push_arguments(&arguments);
        context.vm.stack.push(cons.clone()); // Push new.target

        cons.__construct__(argument_count).resolve(context)?;
        Ok(())
    }
}

impl Operation for NewSpread {
    const NAME: &'static str = "NewSpread";
    const INSTRUCTION: &'static str = "INST - NewSpread";
    const COST: u8 = 3;
}
