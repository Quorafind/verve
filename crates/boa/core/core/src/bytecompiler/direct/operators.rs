use super::*;
use boa_jit_abi::FeedbackSlotKind;
use oxc_syntax::operator::{BinaryOperator, LogicalOperator, UnaryOperator};

impl Cx<'_, '_> {
    fn save_binary_left(&self, id: &o::IdentifierReference<'_>, rhs: OS) -> bool {
        // 摘要不含引用 ID，右侧可能有副作用时保守保存左值。
        let Some(semantic) = self.semantic else {
            return true;
        };
        let scopes = semantic.scoping();
        let Some(symbol) = scopes.get_reference(id.reference_id()).symbol_id() else {
            return false;
        };
        scopes.get_resolved_references(symbol).any(|reference| {
            reference.is_write()
                && (rhs.start..rhs.end)
                    .contains(&semantic.nodes().get_node(reference.node_id()).span().start)
        })
    }
}

impl ByteCompiler<'_> {
    pub(super) fn ox_binary(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::BinaryExpression<'_>,
        dst: &Register,
    ) {
        // ox_operand 可直接借用局部变量寄存器。若右侧改写同一绑定，必须先取左值，
        // 例如 x + (x = 2) 不能在第二次赋值后才读第一个 x。
        if let o::Expression::Identifier(id) = node.left.without_parentheses()
            && !node.right.is_literal()
            && !matches!(node.right, o::Expression::Identifier(_))
            && cx.save_binary_left(id, node.right.span())
        {
            let saved = self.register_allocator.alloc();
            self.ox_expr(cx, &node.left, &saved);
            self.ox_operand(cx, &node.right, |compiler, rhs| {
                compiler.ox_binary_emit(node.operator, dst.variable(), saved.variable(), rhs);
            });
            self.register_allocator.dealloc(saved);
        } else {
            self.ox_operand(cx, &node.left, |compiler, lhs| {
                compiler.ox_operand(cx, &node.right, |compiler, rhs| {
                    compiler.ox_binary_emit(node.operator, dst.variable(), lhs, rhs);
                });
            });
        }
    }

    fn ox_binary_emit(
        &mut self,
        op: BinaryOperator,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
    ) {
        use BinaryOperator as Op;
        // in 和 instanceof 没有反馈槽，其余操作沿用现有 VM 的比较或二元反馈。
        macro_rules! emit {
            ($kind:ident, $instruction:ident) => {{
                let slot = self.alloc_feedback_slot(FeedbackSlotKind::$kind);
                self.bytecode.$instruction(dst, lhs, rhs, slot);
            }};
        }
        match op {
            Op::In => self.bytecode.emit_in(dst, lhs, rhs),
            Op::Instanceof => self.bytecode.emit_instance_of(dst, lhs, rhs),
            Op::Equality => emit!(Compare, emit_eq),
            Op::Inequality => emit!(Compare, emit_not_eq),
            Op::StrictEquality => emit!(Compare, emit_strict_eq),
            Op::StrictInequality => emit!(Compare, emit_strict_not_eq),
            Op::LessThan => emit!(Compare, emit_less_than),
            Op::LessEqualThan => emit!(Compare, emit_less_than_or_eq),
            Op::GreaterThan => emit!(Compare, emit_greater_than),
            Op::GreaterEqualThan => emit!(Compare, emit_greater_than_or_eq),
            Op::Addition => emit!(BinaryOp, emit_add),
            Op::Subtraction => emit!(BinaryOp, emit_sub),
            Op::Multiplication => emit!(BinaryOp, emit_mul),
            Op::Division => emit!(BinaryOp, emit_div),
            Op::Remainder => emit!(BinaryOp, emit_mod),
            Op::Exponential => emit!(BinaryOp, emit_pow),
            Op::ShiftLeft => emit!(BinaryOp, emit_shift_left),
            Op::ShiftRight => emit!(BinaryOp, emit_shift_right),
            Op::ShiftRightZeroFill => emit!(BinaryOp, emit_unsigned_shift_right),
            Op::BitwiseAnd => emit!(BinaryOp, emit_bit_and),
            Op::BitwiseOR => emit!(BinaryOp, emit_bit_or),
            Op::BitwiseXOR => emit!(BinaryOp, emit_bit_xor),
        }
    }

    pub(super) fn ox_logical(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::LogicalExpression<'_>,
        dst: &Register,
    ) {
        self.ox_expr(cx, &node.left, dst);
        let end = self.ox_logical_jump(node.operator, dst.variable());
        self.ox_expr(cx, &node.right, dst);
        self.patch_jump(end);
    }

    pub(super) fn ox_logical_jump(&mut self, op: LogicalOperator, lhs: RegisterOperand) -> Label {
        let index = self.next_opcode_location();
        match op {
            LogicalOperator::And => self.bytecode.emit_logical_and(Self::DUMMY_ADDRESS, lhs),
            LogicalOperator::Or => self.bytecode.emit_logical_or(Self::DUMMY_ADDRESS, lhs),
            LogicalOperator::Coalesce => self.bytecode.emit_coalesce(Self::DUMMY_ADDRESS, lhs),
        }
        Label { index }
    }

    pub(super) fn ox_unary(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::UnaryExpression<'_>,
        dst: &Register,
    ) {
        use UnaryOperator as Op;
        match node.operator {
            Op::Delete => {
                self.position_guard(cx.span(node.span))
                    .ox_delete(cx, &node.argument, dst);
            }
            Op::Typeof => {
                // 只有直接标识符可容忍未绑定名称，不能吞掉属性读取或暂时性死区的异常。
                match node.argument.without_parentheses() {
                    o::Expression::Identifier(id) => {
                        let name = self.ox_name(id.name.as_str());
                        let binding = self.lexical_scope.get_identifier_reference(name);
                        let index = self.get_binding(&binding);
                        self.emit_binding_access(
                            BindingAccessOpcode::GetNameOrUndefined,
                            &index,
                            dst,
                        );
                    }
                    expr => self.ox_expr(cx, expr, dst),
                }
                self.bytecode.emit_type_of(dst.variable());
            }
            Op::Void => {
                self.ox_effect(cx, &node.argument);
                self.bytecode.emit_store_undefined(dst.variable());
            }
            Op::UnaryPlus => {
                self.ox_expr(cx, &node.argument, dst);
                self.bytecode.emit_pos(dst.variable());
            }
            Op::UnaryNegation => {
                self.ox_expr(cx, &node.argument, dst);
                self.bytecode.emit_neg(dst.variable());
            }
            Op::LogicalNot => {
                self.ox_expr(cx, &node.argument, dst);
                self.bytecode.emit_logical_not(dst.variable());
            }
            Op::BitwiseNot => {
                self.ox_expr(cx, &node.argument, dst);
                self.bytecode.emit_bit_not(dst.variable());
            }
        }
    }

    pub(super) fn ox_private_in(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::PrivateInExpression<'_>,
        dst: &Register,
    ) {
        let name = self.ox_private(cx, &node.left);
        let index = self.get_or_insert_private_name(name);
        self.ox_expr(cx, &node.right, dst);
        self.bytecode
            .emit_in_private(dst.variable(), index.into(), dst.variable());
    }
}
