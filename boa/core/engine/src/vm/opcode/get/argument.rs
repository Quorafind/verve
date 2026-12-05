use crate::{
    Context,
    vm::opcode::{IndexOperand, Operation, RegisterOperand},
};

/// `GetArgument` implements the Opcode Operation for `Opcode::GetArgument`
///
/// Operation:
///  - Get i-th argument of the current frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GetArgument;

impl GetArgument {
    #[inline(always)]
    pub(crate) fn operation((index, dst): (IndexOperand, RegisterOperand), context: &mut Context) {
        let value = context
            .vm
            .stack
            .get_argument_raw(context.vm.frame(), index.into());
        context.vm.set_register_raw(dst.into(), value);
    }
}

impl Operation for GetArgument {
    const NAME: &'static str = "GetArgument";
    const INSTRUCTION: &'static str = "INST - GetArgument";
    const COST: u8 = 2;
}
