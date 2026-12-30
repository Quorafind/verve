use super::*;
use crate::bytecompiler::jump_control::{
    JumpRecord, JumpRecordAction as Action, JumpRecordKind as Jump,
};
use o::Statement as St;
use oxc_syntax::operator::BinaryOperator as Bin;

fn produces_value(stmt: &St<'_>) -> bool {
    match stmt {
        St::VariableDeclaration(_)
        | St::FunctionDeclaration(_)
        | St::ClassDeclaration(_)
        | St::EmptyStatement(_)
        | St::DebuggerStatement(_) => false,
        St::BlockStatement(block) => block.body.iter().any(produces_value),
        St::LabeledStatement(label) => produces_value(&label.body),
        _ => true,
    }
}

impl ByteCompiler<'_> {
    pub(super) fn ox_list(
        &mut self,
        cx: &Cx<'_, '_>,
        body: &[St<'_>],
        use_expr: bool,
        block: bool,
    ) {
        if block {
            self.ox_hoist(cx, body, true);
        }
        // 空语句及声明保留之前的完成值。无条件跳出后面的表达式不能覆盖它。
        let mut result = None;
        if use_expr || self.jump_control_info_has_use_expr() {
            for (index, stmt) in body.iter().enumerate() {
                if matches!(stmt, St::BreakStatement(_) | St::ContinueStatement(_)) {
                    break;
                }
                if produces_value(stmt) {
                    result = Some(index);
                }
            }
        }
        for (i, stmt) in body.iter().enumerate() {
            self.ox_stmt_inner(cx, stmt, result == Some(i), block, false);
        }
    }

    pub(super) fn ox_block(
        &mut self,
        cx: &Cx<'_, '_>,
        block: &o::BlockStatement<'_>,
        use_expr: bool,
    ) {
        let scope = self.ox_block_scope(cx, block.scope_id.get());
        let outer = self.push_declarative_scope(scope.as_ref());
        self.ox_list(cx, &block.body, use_expr, true);
        self.pop_declarative_scope(outer);
    }

    pub(super) fn ox_hoist(&mut self, cx: &Cx<'_, '_>, body: &[St<'_>], block: bool) {
        if block {
            for stmt in body {
                if let St::FunctionDeclaration(f) = stmt {
                    self.ox_init_decl(cx, f);
                }
            }
            return;
        }
        // 函数体内同名声明以最后一条为准，按保留下来的源码顺序实例化。
        let mut functions = body.iter().rev().filter_map(|stmt| match stmt {
            St::FunctionDeclaration(f) => Some(f),
            _ => None,
        });
        let Some(last) = functions.next() else {
            return;
        };
        let Some(previous) = functions.next() else {
            // 只有一条声明时不需要去重和暂存。
            self.ox_init_decl(cx, last);
            return;
        };
        let mut names = rustc_hash::FxHashSet::default();
        let mut declarations = Vec::new();
        for f in [last, previous].into_iter().chain(functions) {
            let id =
                f.id.as_ref()
                    .unwrap_or_else(|| cx.fail(f.span, "函数声明缺少名称"));
            if names.insert(id.name.as_str()) {
                declarations.push(f);
            }
        }
        self.constants.reserve(declarations.len());
        for f in declarations.into_iter().rev() {
            self.ox_init_decl(cx, f);
        }
    }

    fn ox_init_decl(&mut self, cx: &Cx<'_, '_>, f: &o::Function<'_>) {
        let id =
            f.id.as_ref()
                .unwrap_or_else(|| cx.fail(f.span, "函数声明缺少名称"));
        let index = self.ox_function(cx, f, None, false);
        let dst = self.register_allocator.alloc();
        self.emit_get_function(&dst, index);
        self.ox_bind(BindingOpcode::InitVar, id.name.as_str(), &dst);
        self.register_allocator.dealloc(dst);
    }

    #[cfg(feature = "annex-b")]
    fn ox_publish_block_function(&mut self, f: &o::Function<'_>) {
        if self.strict() || f.r#async || f.generator || self.annex_b_function_names.is_empty() {
            return;
        }
        let Some(id) = &f.id else { return };
        let sym = self.ox_sym(id.name.as_str());
        if !self.annex_b_function_names.contains(&sym) {
            return;
        }
        // Annex B 的外层 var 仅在执行到声明处时取得块内已提升的函数。
        let value = self.register_allocator.alloc();
        self.ox_read(id.name.as_str(), &value);
        let name = self.ox_name(id.name.as_str());
        match self.variable_scope.set_mutable_binding_var(name.clone()) {
            Ok(binding) => {
                let index = self.get_binding(&binding);
                self.emit_binding_access(BindingAccessOpcode::SetName, &index, &value);
            }
            Err(BindingLocatorError::MutateImmutable) => {
                let index = self.get_or_insert_string(name);
                self.bytecode.emit_throw_mutate_immutable(index.into());
            }
            Err(BindingLocatorError::Silent) => {}
        }
        self.register_allocator.dealloc(value);
    }

    pub(super) fn ox_stmt(&mut self, cx: &Cx<'_, '_>, stmt: &St<'_>, use_expr: bool, block: bool) {
        self.ox_stmt_inner(cx, stmt, use_expr, block, true);
    }

    fn ox_stmt_inner(
        &mut self,
        cx: &Cx<'_, '_>,
        stmt: &St<'_>,
        use_expr: bool,
        block: bool,
        root: bool,
    ) {
        match stmt {
            St::BlockStatement(n) => self.ox_block(cx, n, use_expr),
            St::VariableDeclaration(n) => self.ox_variables(cx, n),
            St::FunctionDeclaration(f) => {
                // 普通声明已提升；无花括号的 if 分支则只在命中时实例化。
                if root && block {
                    self.ox_init_decl(cx, f);
                }
                #[cfg(feature = "annex-b")]
                if block {
                    self.ox_publish_block_function(f);
                }
            }
            St::ClassDeclaration(c) => {
                let id =
                    c.id.as_ref()
                        .unwrap_or_else(|| cx.fail(c.span, "类声明缺少名称"));
                let dst = self.register_allocator.alloc();
                self.ox_class(cx, c, None, &dst);
                self.ox_bind(BindingOpcode::InitLexical, id.name.as_str(), &dst);
                self.register_allocator.dealloc(dst);
            }
            St::IfStatement(n) => {
                let otherwise = self.ox_stmt_condition(cx, &n.test, None);
                self.ox_stmt(cx, &n.consequent, use_expr, true);
                if n.alternate.is_none() && !use_expr {
                    self.patch_jump(otherwise);
                    return;
                }
                let done = self.jump();
                self.patch_jump(otherwise);
                if let Some(alt) = &n.alternate {
                    self.ox_stmt(cx, alt, use_expr, true);
                } else if use_expr {
                    self.bytecode
                        .emit_set_accumulator(CallFrame::undefined_register().variable());
                }
                self.patch_jump(done);
            }
            St::LabeledStatement(n) => {
                let label = self.ox_sym(n.label.name.as_str());
                let start = self.next_opcode_location();
                self.push_labelled_control_info(label, start, use_expr);
                match &n.body {
                    body if body.is_iteration_statement() => {
                        self.ox_loop(cx, body, use_expr, Some(label))
                    }
                    St::FunctionDeclaration(f) => self.ox_init_decl(cx, f),
                    body => self.ox_stmt(cx, body, use_expr, false),
                }
                self.pop_labelled_control_info();
            }
            St::BreakStatement(n) => {
                self.ox_transfer(cx, n.span, n.label.as_ref(), Jump::Break, root, use_expr)
            }
            St::ContinueStatement(n) => {
                self.ox_transfer(cx, n.span, n.label.as_ref(), Jump::Continue, root, use_expr)
            }
            St::SwitchStatement(n) => self.ox_switch(cx, n, use_expr),
            St::TryStatement(n) => self.ox_try(cx, n, use_expr),
            St::WithStatement(n) => self.ox_with(cx, n, use_expr),
            St::ThrowStatement(n) => {
                self.push_source_position(cx.pos(n.argument.span().start));
                let error = self.register_allocator.alloc();
                self.ox_expr(cx, &n.argument, &error);
                self.bytecode.emit_throw(error.variable());
                self.register_allocator.dealloc(error);
                self.pop_source_position();
            }
            St::ReturnStatement(n) => self.ox_return_stmt(cx, n.argument.as_ref()),
            St::ExpressionStatement(n) if use_expr => {
                self.ox_operand(cx, &n.expression, |compiler, op| {
                    compiler.bytecode.emit_set_accumulator(op)
                });
            }
            St::ExpressionStatement(n) => self.ox_effect(cx, &n.expression),
            St::EmptyStatement(_) | St::DebuggerStatement(_) => {}
            other if other.is_iteration_statement() => self.ox_loop(cx, other, use_expr, None),
            _ => cx.fail(stmt.span(), "不支持的语句或声明位置"),
        }
    }

    fn ox_return_stmt(&mut self, cx: &Cx<'_, '_>, argument: Option<&o::Expression<'_>>) {
        match argument {
            Some(expr) if self.is_async_generator() => {
                let value = self.register_allocator.alloc();
                self.ox_expr(cx, expr, &value);
                self.bytecode.emit_await(value.variable());
                let kind = self.register_allocator.alloc();
                self.pop_into_register(&kind);
                self.pop_into_register(&value);
                self.generator_next(&value, &kind);
                self.register_allocator.dealloc(kind);
                self.push_from_register(&value);
                self.register_allocator.dealloc(value);
            }
            Some(expr) => self.ox_stack(cx, expr),
            None => self.push_from_register(&CallFrame::undefined_register()),
        }
        self.r#return(true);
    }

    fn ox_transfer(
        &mut self,
        cx: &Cx<'_, '_>,
        span: OS,
        label: Option<&o::LabelIdentifier<'_>>,
        kind: Jump,
        root: bool,
        use_expr: bool,
    ) {
        if root && (use_expr || self.jump_control_info_has_use_expr()) {
            self.bytecode
                .emit_set_accumulator(CallFrame::undefined_register().variable());
        }
        let label = label.map(|id| self.ox_sym(id.name.as_str()));
        // a: b: for (...) 中 continue a 也必须跳到循环更新位置，
        // 不能跳回 a: 重新执行初始化，更不能提前关闭外层迭代器。
        let target = if let Some(name) = label {
            let named = self
                .jump_info
                .iter()
                .rposition(|info| info.label() == Some(name))
                .unwrap_or_else(|| cx.fail(span, "找不到跳转标签"));
            if kind == Jump::Continue {
                self.jump_info
                    .iter()
                    .enumerate()
                    .skip(named)
                    .find(|(_, info)| info.is_loop())
                    .map(|(i, _)| i)
                    .unwrap_or_else(|| cx.fail(span, "continue 标签未指向循环"))
            } else {
                named
            }
        } else {
            self.jump_info
                .iter()
                .rposition(|info| info.is_loop() || (kind == Jump::Break && info.is_switch()))
                .unwrap_or_else(|| cx.fail(span, "找不到 break/continue 跳转目标"))
        };
        let mut actions = Vec::new();
        for (i, info) in self.jump_info.iter().enumerate().rev() {
            let index = i as u32;
            actions.push(Action::PopEnvironments {
                count: self.jump_info_open_environment_count(i),
            });
            if !info.in_finally()
                && let Some((finally_throw_flag, finally_throw_index)) = info.finally_throw
            {
                actions.push(Action::HandleFinally {
                    index: info.jumps.len() as u32,
                    finally_throw_flag,
                    finally_throw_index,
                });
                actions.push(Action::Transfer { index });
            }
            if i == target {
                actions.push(Action::Transfer { index });
                // JumpRecord 从尾部取动作，保证先退出最内层环境并执行 finally。
                actions.reverse();
                JumpRecord::new(kind, actions).perform_actions(Self::DUMMY_ADDRESS, self);
                return;
            }
            if info.iterator_loop() {
                actions.push(Action::CloseIterator {
                    r#async: info.for_await_of_loop(),
                });
            }
        }
        cx.fail(span, "找不到 break/continue 跳转目标")
    }

    pub(super) fn ox_stmt_condition(
        &mut self,
        cx: &Cx<'_, '_>,
        expr: &o::Expression<'_>,
        hoisted: Option<&HoistedOperand>,
    ) -> Label {
        if let o::Expression::BinaryExpression(binary) = expr.without_parentheses() {
            type Emit =
                fn(&mut BytecodeEmitter, Address, RegisterOperand, RegisterOperand, IndexOperand);
            let emit: Option<Emit> = match binary.operator {
                Bin::LessThan => Some(BytecodeEmitter::emit_jump_if_not_less_than),
                Bin::LessEqualThan => Some(BytecodeEmitter::emit_jump_if_not_less_than_or_equal),
                Bin::GreaterThan => Some(BytecodeEmitter::emit_jump_if_not_greater_than),
                Bin::GreaterEqualThan => {
                    Some(BytecodeEmitter::emit_jump_if_not_greater_than_or_equal)
                }
                _ => None,
            };
            if let Some(emit) = emit {
                let mut index = Address::new(0);
                let mut branch = |c: &mut Self, lhs, rhs| {
                    let slot = c.alloc_feedback_slot(boa_jit_abi::FeedbackSlotKind::Compare);
                    index = c.next_opcode_location();
                    emit(&mut c.bytecode, Self::DUMMY_ADDRESS, lhs, rhs, slot);
                };
                match hoisted {
                    Some(h) if h.is_rhs => self.ox_operand(cx, &binary.left, |c, lhs| {
                        branch(c, lhs, h.register.variable())
                    }),
                    Some(h) => self.ox_operand(cx, &binary.right, |c, rhs| {
                        branch(c, h.register.variable(), rhs)
                    }),
                    // 右侧如 x = 2 可能覆写左边 x 的寄存器，须先取左值。
                    None if matches!(
                        binary.left.without_parentheses(),
                        o::Expression::Identifier(_)
                    ) && !binary.right.is_literal()
                        && !matches!(
                            binary.right.without_parentheses(),
                            o::Expression::Identifier(_)
                        ) =>
                    {
                        let left = self.register_allocator.alloc();
                        self.ox_expr(cx, &binary.left, &left);
                        self.ox_operand(cx, &binary.right, |c, rhs| {
                            branch(c, left.variable(), rhs)
                        });
                        self.register_allocator.dealloc(left);
                    }
                    None => self.ox_operand(cx, &binary.left, |c, lhs| {
                        c.ox_operand(cx, &binary.right, |c, rhs| branch(c, lhs, rhs));
                    }),
                }
                return Label { index };
            }
        }
        // 跳转本身会做 ToBoolean。直接使用已有寄存器，! 只需反转跳转方向。
        let mut value = expr.without_parentheses();
        let mut negate = false;
        while let o::Expression::UnaryExpression(unary) = value
            && unary.operator == oxc_syntax::operator::UnaryOperator::LogicalNot
        {
            negate = !negate;
            value = unary.argument.without_parentheses();
        }
        self.ox_operand(cx, value, |compiler, op| {
            let index = compiler.next_opcode_location();
            if negate {
                compiler.bytecode.emit_jump_if_true(Self::DUMMY_ADDRESS, op);
            } else {
                compiler
                    .bytecode
                    .emit_jump_if_false(Self::DUMMY_ADDRESS, op);
            }
            Label { index }
        })
    }
}
