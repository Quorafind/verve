use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Iteration {
    In,
    Of,
    AsyncOf,
}

impl ByteCompiler<'_> {
    pub(super) fn ox_loop(
        &mut self,
        cx: &Cx<'_, '_>,
        stmt: &o::Statement<'_>,
        use_expr: bool,
        label: Option<Sym>,
    ) {
        use o::Statement as S;
        let (body, test, update, first_body) = match stmt {
            S::WhileStatement(n) => (&n.body, Some(&n.test), None, false),
            S::DoWhileStatement(n) => (&n.body, Some(&n.test), None, true),
            S::ForStatement(n) => (&n.body, n.test.as_ref(), n.update.as_ref(), false),
            S::ForInStatement(n) => {
                return self.ox_iterate(
                    cx,
                    &n.left,
                    &n.right,
                    &n.body,
                    n.scope_id.get(),
                    Iteration::In,
                    use_expr,
                    label,
                );
            }
            S::ForOfStatement(n) => {
                return self.ox_iterate(
                    cx,
                    &n.left,
                    &n.right,
                    &n.body,
                    n.scope_id.get(),
                    if n.r#await {
                        Iteration::AsyncOf
                    } else {
                        Iteration::Of
                    },
                    use_expr,
                    label,
                );
            }
            _ => cx.fail(stmt.span(), "预期循环语句"),
        };

        let mut outer = None;
        let mut copy = None;
        if let S::ForStatement(n) = stmt {
            let scope = self.ox_block_scope(cx, n.scope_id.get());
            let index = self.constants.len() as u32;
            outer = self.push_declarative_scope(scope.as_ref());
            if let Some(init) = &n.init {
                if let o::ForStatementInit::VariableDeclaration(decl) = init {
                    if decl.kind == o::VariableDeclarationKind::Let
                        && let Some(scope) = &scope
                        && !scope.all_bindings_local()
                        && let Some(id) = n.scope_id.get()
                    {
                        let mut bindings = Vec::new();
                        for symbol in cx.scoping().iter_bindings_in(id) {
                            let name = self.ox_name(cx.scoping().symbol_name(symbol));
                            let binding = scope
                                .get_binding_reference(&name)
                                .unwrap_or_else(|| cx.fail(decl.span, "循环绑定缺失"));
                            bindings.push(self.insert_binding(binding));
                        }
                        copy = Some((index, bindings));
                    }
                    self.ox_variables(cx, decl);
                } else {
                    self.ox_effect(cx, init.to_expression());
                }
            }
        }

        // 闭包可能分别捕获初始化器、循环体和更新表达式中的 let。
        let fresh = |compiler: &mut Self| {
            if let Some((index, bindings)) = &copy {
                let mut saved = Vec::with_capacity(bindings.len());
                for binding in bindings {
                    let value = compiler.register_allocator.alloc();
                    compiler.emit_binding_access(BindingAccessOpcode::GetName, binding, &value);
                    saved.push(value);
                }
                compiler.bytecode.emit_pop_environment();
                compiler.bytecode.emit_push_scope((*index).into());
                for (binding, value) in bindings.iter().zip(saved) {
                    compiler.emit_binding_access(
                        BindingAccessOpcode::PutLexicalValue,
                        binding,
                        &value,
                    );
                    compiler.register_allocator.dealloc(value);
                }
            }
        };
        fresh(self);
        let hoisted = test.and_then(|expr| self.ox_hoist_loop_condition(cx, expr));
        let initial = (first_body || update.is_some() || copy.is_some()).then(|| self.jump());
        let start = self.next_opcode_location();
        self.push_loop_control_info(label, start, use_expr);
        fresh(self);
        if let Some(expr) = update {
            self.ox_effect(cx, expr);
        }
        if !first_body && let Some(jump) = initial {
            self.patch_jump(jump);
        }
        let exit = test.map(|expr| self.ox_stmt_condition(cx, expr, hoisted.as_ref()));
        if first_body && let Some(jump) = initial {
            self.patch_jump(jump);
        }
        self.ox_stmt(cx, body, use_expr, true);
        self.bytecode.emit_jump_loop(start);
        if let Some(exit) = exit {
            self.patch_jump(exit);
        }
        self.pop_loop_control_info();
        if let Some(h) = hoisted {
            self.register_allocator.dealloc(h.register);
        }
        self.pop_declarative_scope(outer);
    }

    fn ox_hoist_loop_condition(
        &mut self,
        cx: &Cx<'_, '_>,
        expr: &o::Expression<'_>,
    ) -> Option<HoistedOperand> {
        let o::Expression::BinaryExpression(b) = expr else {
            return None;
        };
        if !b.operator.is_compare() {
            return None;
        }
        for (operand, is_rhs) in [(&b.right, true), (&b.left, false)] {
            // 正则每次求值都有新对象，标识符可能在首次测试前仍处于暂时性死区。
            if operand.is_literal() && !matches!(operand, o::Expression::RegExpLiteral(_)) {
                let register = self.register_allocator.alloc();
                self.ox_expr(cx, operand, &register);
                return Some(HoistedOperand { register, is_rhs });
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn ox_iterate(
        &mut self,
        cx: &Cx<'_, '_>,
        left: &o::ForStatementLeft<'_>,
        right: &o::Expression<'_>,
        body: &o::Statement<'_>,
        id: Option<ScopeId>,
        kind: Iteration,
        use_expr: bool,
        label: Option<Sym>,
    ) {
        use o::VariableDeclarationKind as K;
        let decl = if let o::ForStatementLeft::VariableDeclaration(decl) = left {
            let [item] = decl.declarations.as_slice() else {
                cx.fail(decl.span, "迭代头需要单个声明")
            };
            if item.init.is_some() {
                if kind != Iteration::In || decl.kind != K::Var {
                    cx.fail(item.span, "非法迭代初始化器");
                }
                self.ox_variables(cx, decl);
            }
            let op = match decl.kind {
                K::Var => BindingOpcode::InitVar,
                K::Let | K::Const => BindingOpcode::InitLexical,
                _ => cx.fail(decl.span, "不支持迭代资源声明"),
            };
            Some((&item.id, op))
        } else {
            None
        };
        let scope = self.ox_block_scope(cx, id);
        // 右侧表达式在尚未初始化的词法环境中求值，每轮另建环境。
        let outer = self.push_declarative_scope(scope.as_ref());
        let value = self.register_allocator.alloc();
        self.ox_expr(cx, right, &value);
        self.pop_declarative_scope(outer);
        let early = (kind == Iteration::In).then(|| self.jump_if_null_or_undefined(&value));
        match kind {
            Iteration::In => self.bytecode.emit_create_for_in_iterator(value.variable()),
            Iteration::Of => self.bytecode.emit_get_iterator(value.variable()),
            Iteration::AsyncOf => self.bytecode.emit_get_async_iterator(value.variable()),
        }
        self.register_allocator.dealloc(value);
        let start = self.next_opcode_location();
        let asynchronous = kind == Iteration::AsyncOf;
        if asynchronous {
            self.push_loop_control_info_for_await_of_loop(label, start, use_expr);
        } else {
            self.push_loop_control_info_for_of_in_loop(label, start, use_expr);
        }
        self.bytecode.emit_iterator_next();
        if asynchronous {
            let result = self.register_allocator.alloc();
            self.bytecode.emit_iterator_result(result.variable());
            self.bytecode.emit_await(result.variable());
            let resume = self.register_allocator.alloc();
            self.pop_into_register(&resume);
            self.pop_into_register(&result);
            self.bytecode
                .emit_iterator_finish_async_next(resume.variable(), result.variable());
            self.generator_next(&result, &resume);
            self.register_allocator.dealloc(result);
            self.register_allocator.dealloc(resume);
        }
        let done = self.register_allocator.alloc();
        self.bytecode.emit_iterator_done(done.variable());
        let exit = self.jump_if_true(&done);
        self.register_allocator.dealloc(done);
        let outer = self.push_declarative_scope(scope.as_ref());
        use o::BindingPattern as P;
        let handler = if let Some((P::BindingIdentifier(ident), BindingOpcode::InitLexical)) = decl
            && let name = self.ox_name(ident.name.as_str())
            && let binding = self.lexical_scope.get_identifier_reference(name)
            && binding.local()
        {
            let register = self.register_allocator.alloc_persistent();
            self.local_binding_registers
                .insert(binding, register.index());
            self.bytecode.emit_iterator_value(register.variable());
            (kind != Iteration::In).then(|| self.push_handler())
        } else if kind == Iteration::Of
            && let Some((pattern @ P::ArrayPattern(array), BindingOpcode::InitLexical)) = decl
            && array.rest.is_none()
            && let [Some(P::BindingIdentifier(a)), Some(P::BindingIdentifier(b))] =
                array.elements.as_slice()
        {
            let key = self.register_allocator.alloc();
            let value = self.register_allocator.alloc();
            let fast = self.register_allocator.alloc();
            self.bytecode
                .emit_iterator_entry(key.variable(), value.variable(), fast.variable());
            let handler = self.push_handler();
            self.if_else(
                &fast,
                |compiler| {
                    compiler.ox_bind(BindingOpcode::InitLexical, a.name.as_str(), &key);
                    compiler.ox_bind(BindingOpcode::InitLexical, b.name.as_str(), &value);
                },
                |compiler| compiler.ox_binding(cx, pattern, BindingOpcode::InitLexical, &key),
            );
            self.register_allocator.dealloc(fast);
            self.register_allocator.dealloc(value);
            self.register_allocator.dealloc(key);
            Some(handler)
        } else {
            let value = self.register_allocator.alloc();
            self.bytecode.emit_iterator_value(value.variable());
            let handler = (kind != Iteration::In).then(|| self.push_handler());
            if let Some((pattern, op)) = decl {
                self.ox_binding(cx, pattern, op, &value);
            } else {
                self.ox_store(cx, left.to_assignment_target(), &value);
            }
            self.register_allocator.dealloc(value);
            handler
        };
        self.ox_stmt(cx, body, use_expr, true);
        if let Some(handler) = handler {
            // IteratorClose 的异常不得覆盖绑定或循环体的原始异常。
            let skip = self.jump();
            self.patch_handler(handler);
            let error = self.register_allocator.alloc();
            self.bytecode.emit_exception(error.variable());
            let close = self.push_handler();
            self.iterator_close(asynchronous);
            self.patch_handler(close);
            self.bytecode.emit_throw(error.variable());
            self.register_allocator.dealloc(error);
            self.patch_jump(skip);
        }
        self.pop_declarative_scope(outer);
        self.bytecode.emit_jump_loop(start);
        self.patch_jump(exit);
        self.pop_loop_control_info();
        self.iterator_close(asynchronous);
        if let Some(early) = early {
            self.patch_jump(early);
        }
    }

    pub(super) fn ox_switch(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::SwitchStatement<'_>,
        use_expr: bool,
    ) {
        let value = self.register_allocator.alloc();
        self.ox_expr(cx, &node.discriminant, &value);
        let scope = self.ox_block_scope(cx, node.scope_id.get());
        let outer = self.push_declarative_scope(scope.as_ref());
        for case in &node.cases {
            self.ox_hoist(cx, &case.consequent, true);
        }
        let start = self.next_opcode_location();
        self.push_switch_control_info(None, start, use_expr);
        let test = self.register_allocator.alloc();
        let mut labels = Vec::with_capacity(node.cases.len());
        for case in &node.cases {
            labels.push(case.test.as_ref().map(|expr| {
                self.ox_expr(cx, expr, &test);
                self.case(&value, &test)
            }));
        }
        self.register_allocator.dealloc(test);
        self.register_allocator.dealloc(value);
        let fallback = self.jump();
        let mut has_default = false;
        for (case, label) in node.cases.iter().zip(labels) {
            self.patch_jump(label.unwrap_or_else(|| {
                has_default = true;
                fallback
            }));
            self.ox_list(cx, &case.consequent, use_expr, false);
        }
        if !has_default {
            self.patch_jump(fallback);
        }
        self.pop_switch_control_info();
        self.pop_declarative_scope(outer);
    }
}
