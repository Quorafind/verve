use crate::{
    Context,
    object::cell::cell_function_set_feedback_cell,
    vm::{
        code_block::create_function_object_fast,
        feedback::FeedbackVector,
        opcode::{IndexOperand, Operation, RegisterOperand},
    },
};

/// `GetFunction` implements the Opcode Operation for `Opcode::GetFunction`
///
/// Operation:
///  - Get function from the pre-compiled inner functions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GetFunction;

impl GetFunction {
    #[inline(always)]
    pub(crate) fn operation(
        (dst, index, slot): (RegisterOperand, IndexOperand, IndexOperand),
        context: &mut Context,
    ) {
        let code = context
            .vm
            .frame()
            .code_block()
            .constant_function(index.into());
        let function = create_function_object_fast(code, context);
        if let Some(fb) = context.vm.frame().feedback.get() {
            let fc =
                FeedbackVector::get_or_create_closure_cell(fb, u32::from(slot), &mut context.heap);
            cell_function_set_feedback_cell(function.cell_ptr(), fc);
        }
        context.vm.set_register(dst.into(), function.into());
    }
}

impl Operation for GetFunction {
    const NAME: &'static str = "GetFunction";
    const INSTRUCTION: &'static str = "INST - GetFunction";
    const COST: u8 = 3;
}
