use super::*;
use b::expression::operator::{
    Assign, Binary, BinaryInPrivate, Unary, Update,
    assign::{AssignOp, AssignTarget},
    binary::{ArithmeticOp, BinaryOp, BitwiseOp, LogicalOp, RelationalOp},
    unary::UnaryOp,
    update::{UpdateOp, UpdateTarget},
};
use oxc_syntax::operator::{
    AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator, UpdateOperator,
};

impl Lower<'_> {
    pub(super) fn binary(&mut self, node: &o::BinaryExpression<'_>) -> L<b::Expression> {
        use BinaryOperator as Op;
        let op: BinaryOp = match node.operator {
            Op::Equality => RelationalOp::Equal.into(),
            Op::Inequality => RelationalOp::NotEqual.into(),
            Op::StrictEquality => RelationalOp::StrictEqual.into(),
            Op::StrictInequality => RelationalOp::StrictNotEqual.into(),
            Op::LessThan => RelationalOp::LessThan.into(),
            Op::LessEqualThan => RelationalOp::LessThanOrEqual.into(),
            Op::GreaterThan => RelationalOp::GreaterThan.into(),
            Op::GreaterEqualThan => RelationalOp::GreaterThanOrEqual.into(),
            Op::In => RelationalOp::In.into(),
            Op::Instanceof => RelationalOp::InstanceOf.into(),
            Op::Addition => ArithmeticOp::Add.into(),
            Op::Subtraction => ArithmeticOp::Sub.into(),
            Op::Multiplication => ArithmeticOp::Mul.into(),
            Op::Division => ArithmeticOp::Div.into(),
            Op::Remainder => ArithmeticOp::Mod.into(),
            Op::Exponential => ArithmeticOp::Exp.into(),
            Op::ShiftLeft => BitwiseOp::Shl.into(),
            Op::ShiftRight => BitwiseOp::Shr.into(),
            Op::ShiftRightZeroFill => BitwiseOp::UShr.into(),
            Op::BitwiseOR => BitwiseOp::Or.into(),
            Op::BitwiseXOR => BitwiseOp::Xor.into(),
            Op::BitwiseAnd => BitwiseOp::And.into(),
        };
        Ok(Binary::new(op, self.expr(&node.left)?, self.expr(&node.right)?).into())
    }

    pub(super) fn logical(&mut self, node: &o::LogicalExpression<'_>) -> L<b::Expression> {
        let op = match node.operator {
            LogicalOperator::And => LogicalOp::And,
            LogicalOperator::Or => LogicalOp::Or,
            LogicalOperator::Coalesce => LogicalOp::Coalesce,
        };
        Ok(Binary::new(op.into(), self.expr(&node.left)?, self.expr(&node.right)?).into())
    }

    pub(super) fn unary(&mut self, node: &o::UnaryExpression<'_>) -> L<b::Expression> {
        let op = match node.operator {
            UnaryOperator::UnaryPlus => UnaryOp::Plus,
            UnaryOperator::UnaryNegation => UnaryOp::Minus,
            UnaryOperator::LogicalNot => UnaryOp::Not,
            UnaryOperator::BitwiseNot => UnaryOp::Tilde,
            UnaryOperator::Typeof => UnaryOp::TypeOf,
            UnaryOperator::Void => UnaryOp::Void,
            UnaryOperator::Delete => UnaryOp::Delete,
        };
        Ok(Unary::new(op, self.expr(&node.argument)?, self.span(node.span)).into())
    }

    pub(super) fn update(&mut self, node: &o::UpdateExpression<'_>) -> L<b::Expression> {
        let op = match (node.operator, node.prefix) {
            (UpdateOperator::Increment, true) => UpdateOp::IncrementPre,
            (UpdateOperator::Increment, false) => UpdateOp::IncrementPost,
            (UpdateOperator::Decrement, true) => UpdateOp::DecrementPre,
            (UpdateOperator::Decrement, false) => UpdateOp::DecrementPost,
        };
        let target = match self.simple_target(&node.argument)? {
            AssignTarget::Identifier(id) => UpdateTarget::Identifier(id),
            AssignTarget::Access(access) => UpdateTarget::PropertyAccess(access),
            AssignTarget::Pattern(_) => {
                return Err(self.error(node.span, "自增或自减的目标不能是解构模式"));
            }
        };
        Ok(Update::new(op, target, self.span(node.span)).into())
    }

    pub(super) fn assignment(&mut self, node: &o::AssignmentExpression<'_>) -> L<b::Expression> {
        use AssignmentOperator as Op;
        let op = match node.operator {
            Op::Assign => AssignOp::Assign,
            Op::Addition => AssignOp::Add,
            Op::Subtraction => AssignOp::Sub,
            Op::Multiplication => AssignOp::Mul,
            Op::Division => AssignOp::Div,
            Op::Remainder => AssignOp::Mod,
            Op::Exponential => AssignOp::Exp,
            Op::ShiftLeft => AssignOp::Shl,
            Op::ShiftRight => AssignOp::Shr,
            Op::ShiftRightZeroFill => AssignOp::Ushr,
            Op::BitwiseOR => AssignOp::Or,
            Op::BitwiseXOR => AssignOp::Xor,
            Op::BitwiseAnd => AssignOp::And,
            Op::LogicalOr => AssignOp::BoolOr,
            Op::LogicalAnd => AssignOp::BoolAnd,
            Op::LogicalNullish => AssignOp::Coalesce,
        };
        let target = self.target(&node.left)?;
        let mut value = self.expr(&node.right)?;
        // Oxc 的赋值目标去掉了括号。与 Boa 一致，普通赋值仅对裸标识符推断函数名。
        let infer_name = match op {
            AssignOp::Assign => node.left.span().start == node.span.start,
            AssignOp::BoolAnd | AssignOp::BoolOr | AssignOp::Coalesce => true,
            _ => false,
        };
        if infer_name && let AssignTarget::Identifier(id) = &target {
            value.set_anonymous_function_definition_name(id);
        }
        Ok(Assign::new(op, target, value).into())
    }

    pub(super) fn private_in(&mut self, node: &o::PrivateInExpression<'_>) -> L<b::Expression> {
        let name = b::function::PrivateName::new(
            self.sym(node.left.name.as_str()),
            self.span(node.left.span),
        );
        Ok(BinaryInPrivate::new(name, self.expr(&node.right)?).into())
    }
}
