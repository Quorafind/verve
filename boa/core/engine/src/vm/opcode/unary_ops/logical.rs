use crate::{
    Context,
    vm::opcode::{Operation, RegisterOperand},
};

/// `LogicalNot` implements the Opcode Operation for `Opcode::LogicalNot`
///
/// Operation:
///  - Unary logical `!` operator.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LogicalNot;

impl LogicalNot {
    #[inline(always)]
    pub(crate) fn operation(value: RegisterOperand, context: &mut Context) {
        let v = !context.vm.get_register_slot(value.into()).to_boolean();
        context
            .vm
            .set_register_raw(value.into(), crate::heap::TracedValue::from_bool(v));
    }
}

impl Operation for LogicalNot {
    const NAME: &'static str = "LogicalNot";
    const INSTRUCTION: &'static str = "INST - LogicalNot";
    const COST: u8 = 1;
}
