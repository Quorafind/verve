use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Invocation {
    Call,
    Construct,
    DirectEval,
    Super,
}

impl ByteCompiler<'_> {
    pub(super) fn ox_call(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::CallExpression<'_>,
        dst: CallResultDest<'_>,
    ) {
        if node.optional {
            cx.fail(node.span, "可选调用必须由可选链处理");
        }
        let callee = node.callee.without_parentheses();
        let kind = match callee {
            o::Expression::Super(_) => Invocation::Super,
            o::Expression::Identifier(id) if id.name.as_str() == "eval" => Invocation::DirectEval,
            _ => Invocation::Call,
        };
        self.ox_invoke(cx, callee, &node.arguments, kind, dst);
    }

    pub(super) fn ox_new(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::NewExpression<'_>,
        dst: CallResultDest<'_>,
    ) {
        self.ox_invoke(
            cx,
            node.callee.without_parentheses(),
            &node.arguments,
            Invocation::Construct,
            dst,
        );
    }

    fn ox_invoke(
        &mut self,
        cx: &Cx<'_, '_>,
        expr: &o::Expression<'_>,
        args: &[o::Argument<'_>],
        kind: Invocation,
        dst: CallResultDest<'_>,
    ) {
        let func = self.register_allocator.alloc();
        let receiver = match expr {
            _ if kind == Invocation::Construct => {
                self.ox_expr(cx, expr, &func);
                None
            }
            o::Expression::Super(_) => {
                self.bytecode.emit_get_function_object(func.variable());
                self.bytecode.emit_get_prototype(func.variable());
                None
            }
            o::Expression::ChainExpression(chain) => {
                let this = self.register_allocator.alloc();
                self.ox_chain_this(cx, chain, &this, &func);
                Some(this)
            }
            o::Expression::Identifier(id) if self.in_with => {
                let name = self.ox_name(id.name.as_str());
                let binding = self.lexical_scope.get_identifier_reference(name);
                let access = self.get_binding(&binding);
                let this = match access {
                    BindingKind::Global(index) | BindingKind::Stack(index) => {
                        let this = self.register_allocator.alloc();
                        self.bytecode
                            .emit_this_for_object_environment_name(this.variable(), index.into());
                        Some(this)
                    }
                    BindingKind::Local(_) => None,
                };
                // 复用静态定位结果，运行时仍分别求接收者和函数值。
                SourcePositionGuard::new(self, cx.pos(id.span.start)).emit_binding_access(
                    BindingAccessOpcode::GetName,
                    &access,
                    &func,
                );
                this
            }
            _ => {
                if let Some(member) = expr.as_member_expression() {
                    let this = self.register_allocator.alloc();
                    self.ox_member_this(cx, member, &this, &func);
                    Some(this)
                } else {
                    self.ox_expr(cx, expr, &func);
                    None
                }
            }
        };
        let undefined = CallFrame::undefined_register();
        let this = receiver.as_ref().unwrap_or(&undefined);
        self.push_source_position(cx.pos(expr.span().start));
        self.ox_emit_invocation(cx, this, &func, args, kind, dst);
        self.pop_source_position();
        if let Some(this) = receiver {
            self.register_allocator.dealloc(this);
        }
        self.register_allocator.dealloc(func);
    }

    pub(super) fn ox_call_ready(
        &mut self,
        cx: &Cx<'_, '_>,
        this: &Register,
        callee: &Register,
        args: &[o::Argument<'_>],
        dst: &Register,
    ) {
        self.ox_emit_invocation(
            cx,
            this,
            callee,
            args,
            Invocation::Call,
            CallResultDest::Register(dst),
        );
    }

    fn ox_emit_invocation(
        &mut self,
        cx: &Cx<'_, '_>,
        this: &Register,
        callee: &Register,
        args: &[o::Argument<'_>],
        kind: Invocation,
        dst: CallResultDest<'_>,
    ) {
        let spread = args
            .iter()
            .any(|a| matches!(a, o::Argument::SpreadElement(_)));
        let count = args.len() as u32;
        if !spread && matches!(kind, Invocation::Call | Invocation::Construct) {
            // 先保留连续寄存器，嵌套调用也不会覆盖已求值的参数。
            let out = match dst {
                CallResultDest::Register(reg) => reg.variable(),
                CallResultDest::Discard => CallFrame::DISCARD_RET.into(),
                // CallReg 和 ConstructReg 在返回前已移走被调用者。借用其专用临时槽接收结果。
                CallResultDest::Stack => callee.variable(),
            };
            let range = self.register_allocator.alloc_range(args.len());
            for (i, arg) in args.iter().enumerate() {
                self.ox_expr(cx, arg.to_expression(), &range.reg(i as u32));
            }
            let slot = self.alloc_feedback_slot(boa_jit_abi::FeedbackSlotKind::Call);
            if kind == Invocation::Construct {
                self.bytecode.emit_construct_reg(
                    out,
                    callee.variable(),
                    range.start_operand(),
                    count.into(),
                    slot,
                );
            } else {
                self.bytecode.emit_call_reg(
                    out,
                    this.variable(),
                    callee.variable(),
                    range.start_operand(),
                    count.into(),
                    slot,
                );
            }
            self.register_allocator.dealloc_range(range);
            if matches!(dst, CallResultDest::Stack) {
                self.push_from_register(callee);
            }
            return;
        }

        self.push_from_register(this);
        self.push_from_register(callee);
        if spread {
            let array = self.register_allocator.alloc();
            self.bytecode.emit_store_new_array(array.variable());
            for arg in args {
                if let o::Argument::SpreadElement(spread) = arg {
                    let value = self.register_allocator.alloc();
                    self.ox_expr(cx, &spread.argument, &value);
                    self.bytecode.emit_get_iterator(value.variable());
                    self.bytecode.emit_push_iterator_to_array(array.variable());
                    self.register_allocator.dealloc(value);
                } else {
                    self.ox_operand(cx, arg.to_expression(), |compiler, op| {
                        compiler
                            .bytecode
                            .emit_push_value_to_array(op, array.variable());
                    });
                }
            }
            self.push_from_register(&array);
            self.register_allocator.dealloc(array);
        } else {
            for arg in args {
                self.ox_stack(cx, arg.to_expression());
            }
        }
        match kind {
            Invocation::Call => self.bytecode.emit_call_spread(),
            Invocation::Construct => self.bytecode.emit_new_spread(),
            Invocation::Super => {
                if spread {
                    self.bytecode.emit_super_call_spread();
                } else {
                    self.bytecode.emit_super_call(count.into());
                }
                // 即使调用结果被丢弃，也必须绑定派生类实例。
                let instance = match dst {
                    CallResultDest::Register(reg) => reg,
                    _ => callee,
                };
                self.pop_into_register(instance);
                self.bytecode.emit_bind_this_value(instance.variable());
                if matches!(dst, CallResultDest::Stack) {
                    self.push_from_register(instance);
                }
                return;
            }
            Invocation::DirectEval => {
                self.emitted_direct_eval = true;
                let scope = self.constants.len() as u32;
                self.constants
                    .push(Constant::Scope(self.lexical_scope.clone()));
                if spread {
                    self.bytecode.emit_call_eval_spread(scope.into());
                } else {
                    self.bytecode.emit_call_eval(count.into(), scope.into());
                }
            }
        }
        match dst {
            CallResultDest::Stack => (),
            CallResultDest::Register(reg) => self.pop_into_register(reg),
            CallResultDest::Discard => self.bytecode.emit_pop(),
        }
    }

    pub(super) fn ox_import(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::ImportExpression<'_>,
        dst: &Register,
    ) {
        self.ox_expr(cx, &node.source, dst);
        let options = self.register_allocator.alloc();
        if let Some(expr) = &node.options {
            self.ox_expr(cx, expr, &options);
        } else {
            self.bytecode.emit_store_undefined(options.variable());
        }
        let phase: u32 = match node.phase {
            None => 0,
            Some(o::ImportPhase::Defer) => 1,
            Some(o::ImportPhase::Source) => 2,
        };
        self.bytecode
            .emit_import_call(dst.variable(), options.variable(), phase.into());
        self.register_allocator.dealloc(options);
    }
}
