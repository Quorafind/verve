use crate::{
    Context, JsResult, JsValue,
    vm::{
        feedback::{classify_binary_raw, record_binary_bits_with_out, record_compare_feedback},
        opcode::{IndexOperand, Operation, RegisterOperand},
    },
};

macro_rules! implement_binary_arith_ops {
    ($name:ident, $op:ident, $doc_string:literal, $fast_fn:ident) => {
        #[doc = concat!("`", stringify!($name), "` implements the `OpCode` Operation for `Opcode::", stringify!($name), "`\n")]
        #[doc = "\n"]
        #[doc = "Operation:\n"]
        #[doc = concat!(" - ", $doc_string)]
        #[derive(Debug, Clone, Copy)]
        pub(crate) struct $name;

        impl $name {
            #[inline]
            pub(crate) fn operation(
                (dst, lhs, rhs, slot): (
                    RegisterOperand,
                    RegisterOperand,
                    RegisterOperand,
                    IndexOperand,
                ),
                context: &mut Context,
            ) -> JsResult<()> {
                let lhs_bit = classify_binary_raw(context.vm.get_register_slot(lhs.into()).raw());
                let rhs_bit = classify_binary_raw(context.vm.get_register_slot(rhs.into()).raw());
                let lhs = context.vm.get_register(lhs.into());
                let rhs = context.vm.get_register(rhs.into());

                // Fast path: try numeric operation without full coercion.
                if let Some(value) = JsValue::$fast_fn(&lhs, &rhs) {
                    let out = JsValue::from(value);
                    context.vm.set_register(dst.into(), out);
                    if let Some(fb) = context.vm.frame().feedback.get() {
                        let out_raw = context.vm.get_register_slot(dst.into()).raw();
                        record_binary_bits_with_out(fb, u32::from(slot), lhs_bit, rhs_bit, out_raw);
                    }
                    return Ok(());
                }

                // Slow path: full method with type coercion.
                let value = JsValue::from(lhs.$op(&rhs, context)?);
                context.vm.set_register(dst.into(), value);
                if let Some(fb) = context.vm.frame().feedback.get() {
                    let out_raw = context.vm.get_register_slot(dst.into()).raw();
                    record_binary_bits_with_out(fb, u32::from(slot), lhs_bit, rhs_bit, out_raw);
                }
                Ok(())
            }
        }

        impl Operation for $name {
            const NAME: &'static str = stringify!($name);
            const INSTRUCTION: &'static str = stringify!("INST - " + $name);
            const COST: u8 = 2;
        }
    };
}

macro_rules! implement_compare_ops {
    ($name:ident, $op:ident, $doc_string:literal, $fast_fn:ident) => {
        #[doc = concat!("`", stringify!($name), "` implements the `OpCode` Operation for `Opcode::", stringify!($name), "`\n")]
        #[doc = "\n"]
        #[doc = "Operation:\n"]
        #[doc = concat!(" - ", $doc_string)]
        #[derive(Debug, Clone, Copy)]
        pub(crate) struct $name;

        impl $name {
            #[inline]
            pub(crate) fn operation(
                (dst, lhs, rhs, slot): (
                    RegisterOperand,
                    RegisterOperand,
                    RegisterOperand,
                    IndexOperand,
                ),
                context: &mut Context,
            ) -> JsResult<()> {
                let lhs_raw = context.vm.get_register_slot(lhs.into()).raw();
                let rhs_raw = context.vm.get_register_slot(rhs.into()).raw();
                if let Some(fb) = context.vm.frame().feedback.get() {
                    record_compare_feedback(fb, u32::from(slot), lhs_raw, rhs_raw);
                }
                let lhs = context.vm.get_register(lhs.into());
                let rhs = context.vm.get_register(rhs.into());

                if let Some(value) = JsValue::$fast_fn(&lhs, &rhs) {
                    context.vm.set_register(dst.into(), value.into());
                    return Ok(());
                }

                let value = lhs.$op(&rhs, context)?;
                context.vm.set_register(dst.into(), value.into());
                Ok(())
            }
        }

        impl Operation for $name {
            const NAME: &'static str = stringify!($name);
            const INSTRUCTION: &'static str = stringify!("INST - " + $name);
            const COST: u8 = 2;
        }
    };
}

macro_rules! implement_plain_bin_ops {
    ($name:ident, $op:ident, $doc_string:literal) => {
        #[doc = concat!("`", stringify!($name), "` implements the `OpCode` Operation for `Opcode::", stringify!($name), "`\n")]
        #[doc = "\n"]
        #[doc = "Operation:\n"]
        #[doc = concat!(" - ", $doc_string)]
        #[derive(Debug, Clone, Copy)]
        pub(crate) struct $name;

        impl $name {
            #[inline]
            pub(crate) fn operation(
                (dst, lhs, rhs): (RegisterOperand, RegisterOperand, RegisterOperand),
                context: &mut Context,
            ) -> JsResult<()> {
                let lhs = context.vm.get_register(lhs.into());
                let rhs = context.vm.get_register(rhs.into());
                let value = lhs.$op(&rhs, context)?;
                context.vm.set_register(dst.into(), value.into());
                Ok(())
            }
        }

        impl Operation for $name {
            const NAME: &'static str = stringify!($name);
            const INSTRUCTION: &'static str = stringify!("INST - " + $name);
            const COST: u8 = 2;
        }
    };
}

implement_binary_arith_ops!(Add, add, "Binary `+` operator.", add_fast);
implement_binary_arith_ops!(Sub, sub, "Binary `-` operator.", sub_fast);
implement_binary_arith_ops!(Mul, mul, "Binary `*` operator.", mul_fast);
implement_binary_arith_ops!(Div, div, "Binary `/` operator.", div_fast);
implement_binary_arith_ops!(Pow, pow, "Binary `**` operator.", pow_fast);
implement_binary_arith_ops!(Mod, rem, "Binary `%` operator.", rem_fast);
implement_binary_arith_ops!(BitAnd, bitand, "Binary `&` operator.", bitand_fast);
implement_binary_arith_ops!(BitOr, bitor, "Binary `|` operator.", bitor_fast);
implement_binary_arith_ops!(BitXor, bitxor, "Binary `^` operator.", bitxor_fast);
implement_binary_arith_ops!(ShiftLeft, shl, "Binary `<<` operator.", shl_fast);
implement_binary_arith_ops!(ShiftRight, shr, "Binary `>>` operator.", shr_fast);
implement_binary_arith_ops!(
    UnsignedShiftRight,
    ushr,
    "Binary `>>>` operator.",
    ushr_fast
);
implement_compare_ops!(Eq, equals, "Binary `==` operator.", equals_fast);
implement_compare_ops!(NotEq, not_equals, "Binary `!=` operator.", not_equals_fast);
implement_compare_ops!(GreaterThan, gt, "Binary `>` operator.", gt_fast);
implement_compare_ops!(GreaterThanOrEq, ge, "Binary `>=` operator.", ge_fast);
implement_compare_ops!(LessThan, lt, "Binary `<` operator.", lt_fast);
implement_compare_ops!(LessThanOrEq, le, "Binary `<=` operator.", le_fast);
implement_plain_bin_ops!(InstanceOf, instance_of, "Binary `instanceof` operator.");
