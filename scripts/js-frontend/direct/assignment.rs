use super::*;
use oxc_syntax::operator::{AssignmentOperator as Op, UpdateOperator};

impl ByteCompiler<'_> {
    pub(super) fn ox_assign(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::AssignmentExpression<'_>,
        dst: &Register,
    ) {
        let op = node.operator;
        let Some(target) = node.left.as_simple_assignment_target() else {
            if op != Op::Assign {
                cx.fail(node.span, "解构目标不支持复合赋值");
            }
            self.ox_expr(cx, &node.right, dst);
            self.ox_destructure_assign(cx, &node.left, dst);
            return;
        };
        self.ox_write(
            cx,
            target,
            (op != Op::Assign).then_some(dst),
            dst,
            op,
            |compiler, name| {
                if op == Op::Assign || op.is_logical() {
                    compiler.ox_named(cx, &node.right, name, dst);
                    return;
                }
                compiler.ox_operand(cx, &node.right, |compiler, rhs| {
                    let slot =
                        compiler.alloc_feedback_slot(boa_jit_abi::FeedbackSlotKind::BinaryOp);
                    let d = dst.variable();
                    let code = &mut compiler.bytecode;
                    match op {
                        Op::Addition => code.emit_add(d, d, rhs, slot),
                        Op::Subtraction => code.emit_sub(d, d, rhs, slot),
                        Op::Multiplication => code.emit_mul(d, d, rhs, slot),
                        Op::Division => code.emit_div(d, d, rhs, slot),
                        Op::Remainder => code.emit_mod(d, d, rhs, slot),
                        Op::Exponential => code.emit_pow(d, d, rhs, slot),
                        Op::ShiftLeft => code.emit_shift_left(d, d, rhs, slot),
                        Op::ShiftRight => code.emit_shift_right(d, d, rhs, slot),
                        Op::ShiftRightZeroFill => code.emit_unsigned_shift_right(d, d, rhs, slot),
                        Op::BitwiseOR => code.emit_bit_or(d, d, rhs, slot),
                        Op::BitwiseXOR => code.emit_bit_xor(d, d, rhs, slot),
                        Op::BitwiseAnd => code.emit_bit_and(d, d, rhs, slot),
                        _ => cx.fail(node.span, "未知复合赋值运算符"),
                    }
                });
            },
        );
    }

    pub(super) fn ox_update(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::UpdateExpression<'_>,
        dst: &Register,
    ) {
        let increment = node.operator == UpdateOperator::Increment;
        let update = |compiler: &mut Self, new: RegisterOperand, old: RegisterOperand| {
            if increment {
                compiler.bytecode.emit_inc(new, old);
            } else {
                compiler.bytecode.emit_dec(new, old);
            }
        };
        // Inc/Dec 同时写入数值化的旧值和新值，后缀表达式不能直接返回原字符串。
        if !node.prefix
            && let o::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &node.argument
        {
            let name = self.ox_name(id.name.as_str());
            let binding = self.lexical_scope.get_identifier_reference(name.clone());
            if binding.is_lexical()
                && self.lexical_scope.set_mutable_binding(name).is_ok()
                && let BindingKind::Local(Some(local)) = self.get_binding(&binding)
            {
                let local: RegisterOperand = local.into();
                self.bytecode.emit_move(dst.variable(), local);
                update(self, local, dst.variable());
                return;
            }
        }
        let temp = (!node.prefix).then(|| self.register_allocator.alloc());
        let value = temp.as_ref().unwrap_or(dst);
        self.ox_write(
            cx,
            &node.argument,
            Some(dst),
            value,
            Op::Assign,
            |compiler, _| {
                update(compiler, value.variable(), dst.variable());
            },
        );
        if let Some(temp) = temp {
            self.register_allocator.dealloc(temp);
        }
    }

    pub(super) fn ox_store(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::AssignmentTarget<'_>,
        value: &Register,
    ) {
        if let Some(simple) = target.as_simple_assignment_target() {
            self.ox_store_simple(cx, simple, value);
        } else {
            self.ox_destructure_assign(cx, target, value);
        }
    }

    pub(super) fn ox_store_simple(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::SimpleAssignmentTarget<'_>,
        value: &Register,
    ) {
        self.ox_write(cx, target, None, value, Op::Assign, |_, _| {});
    }

    pub(super) fn ox_store_with(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::SimpleAssignmentTarget<'_>,
        read: impl FnOnce(&mut Self, &Register),
    ) {
        let value = self.register_allocator.alloc();
        self.ox_write(cx, target, None, &value, Op::Assign, |compiler, _| {
            read(compiler, &value)
        });
        self.register_allocator.dealloc(value);
    }

    fn ox_assignment_jump(&mut self, op: Op, dst: &Register) -> Option<Label> {
        let index = self.next_opcode_location();
        match op {
            Op::LogicalAnd => self
                .bytecode
                .emit_logical_and(Self::DUMMY_ADDRESS, dst.variable()),
            Op::LogicalOr => self
                .bytecode
                .emit_logical_or(Self::DUMMY_ADDRESS, dst.variable()),
            Op::LogicalNullish => self
                .bytecode
                .emit_coalesce(Self::DUMMY_ADDRESS, dst.variable()),
            _ => return None,
        }
        Some(Label { index })
    }

    // 左值求值 → 可选读取与短路 → 求右值 → 写回。跨右值保留对象、接收者和键。
    fn ox_write(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::SimpleAssignmentTarget<'_>,
        old: Option<&Register>,
        value: &Register,
        op: Op,
        produce: impl FnOnce(&mut Self, Option<Sym>),
    ) {
        use o::SimpleAssignmentTarget as T;
        let skip;
        match target {
            T::AssignmentTargetIdentifier(id) => {
                let name = self.ox_name(id.name.as_str());
                let binding = self.lexical_scope.get_identifier_reference(name.clone());
                let lexical = binding.is_lexical();
                let index = self.get_binding(&binding);
                if let Some(dst) = old {
                    let read = if lexical || op.is_logical() {
                        BindingAccessOpcode::GetName
                    } else {
                        BindingAccessOpcode::GetNameAndLocator
                    };
                    self.emit_binding_access(read, &index, dst);
                }
                skip = self.ox_assignment_jump(op, value);
                // 短路路径不写回，不能在绑定栈上遗留未消费的定位符。
                if !lexical && (old.is_none() || op.is_logical()) {
                    self.emit_binding_access(BindingAccessOpcode::GetLocator, &index, value);
                }
                let inferred =
                    (old.is_none() || op.is_logical()).then(|| self.ox_sym(id.name.as_str()));
                produce(self, inferred);
                if matches!(index, BindingKind::Local(None)) {
                    // 赋值不能像声明一样分配未初始化的局部绑定。
                    self.emit_binding_access(BindingAccessOpcode::SetName, &index, value);
                } else if lexical {
                    self.emit_binding(BindingOpcode::SetName, name, value);
                } else {
                    self.emit_binding_access(BindingAccessOpcode::SetNameByLocator, &index, value);
                }
            }
            T::PrivateFieldExpression(field) => {
                let private = self.ox_private(cx, &field.field);
                let index = self.get_or_insert_private_name(private);
                let object = self.register_allocator.alloc();
                self.ox_expr(cx, &field.object, &object);
                if let Some(dst) = old {
                    self.bytecode.emit_get_private_field(
                        dst.variable(),
                        object.variable(),
                        index.into(),
                    );
                }
                skip = self.ox_assignment_jump(op, value);
                produce(self, None);
                self.bytecode.emit_set_private_field(
                    value.variable(),
                    object.variable(),
                    index.into(),
                );
                self.register_allocator.dealloc(object);
            }
            T::ComputedMemberExpression(_) | T::StaticMemberExpression(_) => {
                let (base, computed, name) = match target {
                    T::ComputedMemberExpression(m) => (&m.object, Some(&m.expression), None),
                    T::StaticMemberExpression(m) => {
                        (&m.object, None, Some(self.ox_sym(m.property.name.as_str())))
                    }
                    _ => cx.fail(target.span(), "无效成员目标"),
                };
                let object = self.register_allocator.alloc();
                let receiver = if matches!(base, o::Expression::Super(_)) {
                    let receiver = self.register_allocator.alloc();
                    self.super_(&receiver, &object);
                    Some(receiver)
                } else {
                    self.ox_expr(cx, base, &object);
                    None
                };
                if let Some(expr) = computed {
                    let key = self.register_allocator.alloc();
                    self.ox_expr(cx, expr, &key);
                    let this = receiver.as_ref().unwrap_or(&object);
                    if let Some(dst) = old {
                        self.emit_get_property_by_value_push(dst, &key, this, &object);
                    }
                    skip = self.ox_assignment_jump(op, value);
                    produce(self, None);
                    self.emit_set_property_by_value(value, &key, this, &object);
                    self.register_allocator.dealloc(key);
                } else if let Some(name) = name {
                    if let Some(dst) = old {
                        self.emit_get_property_by_name(dst, receiver.as_ref(), &object, name);
                    }
                    skip = self.ox_assignment_jump(op, value);
                    produce(self, None);
                    self.emit_set_property_by_name(value, receiver.as_ref(), &object, name);
                } else {
                    cx.fail(target.span(), "缺少成员键");
                }
                if let Some(receiver) = receiver {
                    self.register_allocator.dealloc(receiver);
                }
                self.register_allocator.dealloc(object);
            }
            _ => cx.fail(target.span(), "不支持 TypeScript 赋值目标"),
        }
        if let Some(label) = skip {
            self.patch_jump(label);
        }
    }
}
