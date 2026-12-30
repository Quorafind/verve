use super::*;
use boa_parser::lexer::regex::RegExpFlags;

impl ByteCompiler<'_> {
    pub(super) fn ox_expr(&mut self, cx: &Cx<'_, '_>, expr: &o::Expression<'_>, dst: &Register) {
        self.ox_named(cx, expr, None, dst);
    }

    pub(super) fn ox_named(
        &mut self,
        cx: &Cx<'_, '_>,
        expr: &o::Expression<'_>,
        name: Option<Sym>,
        dst: &Register,
    ) {
        use o::Expression as E;
        match expr.without_parentheses() {
            E::Identifier(v) => {
                let mut compiler = SourcePositionGuard::new(self, cx.pos(v.span.start));
                compiler.ox_read(v.name.as_str(), dst);
            }
            E::ThisExpression(_) => self.bytecode.emit_this(dst.variable()),
            E::NewTarget(_) => self.bytecode.emit_new_target(dst.variable()),
            E::ImportMeta(_) => self.bytecode.emit_import_meta(dst.variable()),
            E::BooleanLiteral(v) if v.value => self.bytecode.emit_store_true(dst.variable()),
            E::BooleanLiteral(_) => self.bytecode.emit_store_false(dst.variable()),
            E::NullLiteral(_) => self.bytecode.emit_store_null(dst.variable()),
            E::NumericLiteral(v) => self.emit_store_rational(v.value, dst),
            E::StringLiteral(v) => {
                let text = self.ox_string(v.value.as_str(), v.lone_surrogates);
                self.emit_store_literal(Literal::String(text), dst);
            }
            E::BigIntLiteral(v) => {
                // Oxc 的 value 已按十进制规范化，不能再次按源码进制转换。
                let value = JsBigInt::from_string_radix(v.value.as_str(), 10)
                    .unwrap_or_else(|| cx.fail(v.span, "无效的 BigInt 字面量"));
                self.emit_store_literal(Literal::BigInt(value), dst);
            }
            E::RegExpLiteral(v) => self.ox_regexp(cx, v, dst),
            E::ArrayExpression(v) => self.ox_array(cx, v, dst),
            E::ObjectExpression(v) => self.ox_object(cx, v, dst),
            E::TemplateLiteral(v) => self.ox_template(cx, v, dst),
            E::TaggedTemplateExpression(v) => self.ox_tagged(cx, v, dst),
            E::FunctionExpression(v) => {
                let index = self.ox_function(cx, v, name.filter(|_| v.id.is_none()), false);
                self.emit_get_function(dst, index);
            }
            E::ArrowFunctionExpression(v) => {
                let index = self.ox_arrow(cx, v, name);
                self.emit_get_function(dst, index);
            }
            E::ClassExpression(v) => self.ox_class(cx, v, name.filter(|_| v.id.is_none()), dst),
            E::BinaryExpression(v) => self.ox_binary(cx, v, dst),
            E::LogicalExpression(v) => self.ox_logical(cx, v, dst),
            E::UnaryExpression(v) => self.ox_unary(cx, v, dst),
            E::PrivateInExpression(v) => self.ox_private_in(cx, v, dst),
            E::AssignmentExpression(v) => self.ox_assign(cx, v, dst),
            E::UpdateExpression(v) => self.ox_update(cx, v, dst),
            E::ConditionalExpression(v) => {
                let alternate = self.ox_stmt_condition(cx, &v.test, None);
                self.ox_expr(cx, &v.consequent, dst);
                let end = self.jump();
                self.patch_jump(alternate);
                self.ox_expr(cx, &v.alternate, dst);
                self.patch_jump(end);
            }
            E::SequenceExpression(v) => {
                // 逗号表达式只保留最后一项的值，且不传递外层推断名。
                let last = self.ox_sequence_tail(cx, v);
                self.ox_expr(cx, last, dst);
            }
            E::CallExpression(v) => self.ox_call(cx, v, CallResultDest::Register(dst)),
            E::NewExpression(v) => self.ox_new(cx, v, CallResultDest::Register(dst)),
            E::ImportExpression(v) => self.ox_import(cx, v, dst),
            E::ChainExpression(v) => self.ox_chain(cx, v, dst),
            member @ (E::ComputedMemberExpression(_)
            | E::StaticMemberExpression(_)
            | E::PrivateFieldExpression(_)) => {
                self.ox_member(cx, member.to_member_expression(), dst);
            }
            E::AwaitExpression(v) => {
                self.ox_expr(cx, &v.argument, dst);
                self.bytecode.emit_await(dst.variable());
                let kind = self.register_allocator.alloc();
                self.pop_into_register(&kind);
                self.pop_into_register(dst);
                self.generator_next(dst, &kind);
                self.register_allocator.dealloc(kind);
            }
            E::YieldExpression(v) => {
                if let Some(argument) = &v.argument {
                    self.ox_expr(cx, argument, dst);
                } else {
                    self.bytecode.emit_store_undefined(dst.variable());
                }
                if v.delegate {
                    self.ox_delegate_yield(dst);
                } else {
                    self.r#yield(dst);
                }
            }
            E::Super(_) => cx.fail(expr.span(), "super 不能单独求值"),
            E::ParenthesizedExpression(v) => self.ox_named(cx, &v.expression, name, dst),
            E::JSXElement(_) | E::JSXFragment(_) => cx.fail(expr.span(), "不支持 JSX 表达式"),
            E::TSAsExpression(_)
            | E::TSSatisfiesExpression(_)
            | E::TSTypeAssertion(_)
            | E::TSNonNullExpression(_)
            | E::TSInstantiationExpression(_) => cx.fail(expr.span(), "不支持 TypeScript 表达式"),
            E::V8IntrinsicExpression(_) => cx.fail(expr.span(), "不支持 V8 内部函数"),
        }
    }

    fn ox_regexp(&mut self, cx: &Cx<'_, '_>, v: &o::RegExpLiteral<'_>, dst: &Register) {
        let pattern = v.regex.pattern.text.as_str();
        let flags = v.regex.flags.to_inline_string();
        let flags = flags
            .as_str()
            .parse::<RegExpFlags>()
            .unwrap_or_else(|err| cx.fail(v.span, &err));
        let pattern = self.ox_sym(pattern);
        let flags = self.ox_sym(flags.write_to_buf(&mut [0; 8]));
        let pattern = self.get_or_insert_name(pattern);
        let flags = self.get_or_insert_name(flags);
        self.bytecode
            .emit_store_regexp(dst.variable(), pattern.into(), flags.into());
    }

    fn ox_sequence_tail<'s, 'a>(
        &mut self,
        cx: &Cx<'_, '_>,
        seq: &'s o::SequenceExpression<'a>,
    ) -> &'s o::Expression<'a> {
        let Some((last, prefix)) = seq.expressions.split_last() else {
            cx.fail(seq.span, "逗号表达式不能为空");
        };
        for part in prefix {
            self.ox_effect(cx, part);
        }
        last
    }

    pub(super) fn ox_effect(&mut self, cx: &Cx<'_, '_>, expr: &o::Expression<'_>) {
        use o::Expression as E;
        use oxc_syntax::operator::UnaryOperator as Unary;
        match expr.without_parentheses() {
            // 只丢弃纯值。标识符仍要处理 TDZ、未解析引用和动态对象环境。
            E::BooleanLiteral(_)
            | E::NullLiteral(_)
            | E::NumericLiteral(_)
            | E::BigIntLiteral(_)
            | E::StringLiteral(_) => {}
            E::Identifier(_) => self.ox_operand(cx, expr, |_, _| ()),
            E::UnaryExpression(v) if matches!(v.operator, Unary::Void | Unary::LogicalNot) => {
                self.ox_effect(cx, &v.argument);
            }
            E::LogicalExpression(v) => {
                // 短路指令只读左值，跳转后无需再保存它。右侧调用可以直接丢弃结果。
                let end = self.ox_operand(cx, &v.left, |compiler, lhs| {
                    compiler.ox_logical_jump(v.operator, lhs)
                });
                self.ox_effect(cx, &v.right);
                self.patch_jump(end);
            }
            E::ConditionalExpression(v) => {
                let alternate = self.ox_stmt_condition(cx, &v.test, None);
                self.ox_effect(cx, &v.consequent);
                let end = self.jump();
                self.patch_jump(alternate);
                self.ox_effect(cx, &v.alternate);
                self.patch_jump(end);
            }
            E::CallExpression(v) => self.ox_call(cx, v, CallResultDest::Discard),
            E::NewExpression(v) => self.ox_new(cx, v, CallResultDest::Discard),
            E::SequenceExpression(v) => {
                let last = self.ox_sequence_tail(cx, v);
                self.ox_effect(cx, last);
            }
            other => {
                let tmp = self.register_allocator.alloc();
                self.ox_expr(cx, other, &tmp);
                self.register_allocator.dealloc(tmp);
            }
        }
    }

    pub(super) fn ox_stack(&mut self, cx: &Cx<'_, '_>, expr: &o::Expression<'_>) {
        use o::Expression as E;
        match expr.without_parentheses() {
            E::CallExpression(v) => self.ox_call(cx, v, CallResultDest::Stack),
            E::NewExpression(v) => self.ox_new(cx, v, CallResultDest::Stack),
            E::SequenceExpression(v) => {
                let last = self.ox_sequence_tail(cx, v);
                self.ox_stack(cx, last);
            }
            other => self.ox_operand(cx, other, |compiler, op| {
                compiler.bytecode.emit_push_from_register(op);
            }),
        }
    }

    pub(super) fn ox_operand<R>(
        &mut self,
        cx: &Cx<'_, '_>,
        expr: &o::Expression<'_>,
        inner: impl FnOnce(&mut Self, RegisterOperand) -> R,
    ) -> R {
        let expr = expr.without_parentheses();
        let tmp = if let o::Expression::Identifier(v) = expr {
            let name = self.ox_name(v.name.as_str());
            let binding = self.lexical_scope.get_identifier_reference(name);
            if let Some(reg) = self.ox_const_register(&binding) {
                return inner(self, reg.into());
            }
            let index = self.get_binding(&binding);
            if !self.in_with
                && let BindingKind::Local(Some(reg)) = index
            {
                return inner(self, reg.into());
            }
            // 已完成绑定解析，直接发射读取，避免回到 ox_expr 再查一遍。
            let tmp = self.register_allocator.alloc();
            SourcePositionGuard::new(self, cx.pos(v.span.start)).emit_binding_access(
                BindingAccessOpcode::GetName,
                &index,
                &tmp,
            );
            tmp
        } else {
            let tmp = self.register_allocator.alloc();
            self.ox_expr(cx, expr, &tmp);
            tmp
        };
        let result = inner(self, tmp.variable());
        self.register_allocator.dealloc(tmp);
        result
    }

    fn ox_delegate_yield(&mut self, dst: &Register) {
        // yield* 共用 VM 的委托协议，包括 return、throw 和异步恢复路径。
        if self.is_async() {
            self.bytecode.emit_get_async_iterator(dst.variable());
        } else {
            self.bytecode.emit_get_iterator(dst.variable());
        }
        let kind = self.register_allocator.alloc();
        let returning = self.register_allocator.alloc();
        self.bytecode.emit_store_undefined(dst.variable());
        self.emit_resume_kind(GeneratorResumeKind::Normal, &kind);
        let start = self.next_opcode_location();
        let (no_return, no_throw) = self.generator_delegate_next(dst, &kind, &returning);
        if self.is_async() {
            self.bytecode.emit_await(dst.variable());
            self.pop_into_register(&kind);
            self.pop_into_register(dst);
        } else {
            self.emit_resume_kind(GeneratorResumeKind::Normal, &kind);
        }
        let (resume_return, exit) = self.generator_delegate_resume(dst, &kind, &returning);
        if self.is_async() {
            self.bytecode.emit_iterator_value(dst.variable());
            self.async_generator_yield(dst, &kind);
        } else {
            self.bytecode.emit_iterator_result(dst.variable());
            self.bytecode.emit_generator_yield(dst.variable());
            self.pop_into_register(&kind);
            self.pop_into_register(dst);
        }
        self.bytecode.emit_jump_loop(start);
        self.register_allocator.dealloc(kind);
        self.register_allocator.dealloc(returning);
        self.patch_jump(no_return);
        self.patch_jump(resume_return);
        if self.is_async() {
            self.bytecode.emit_await(dst.variable());
            self.bytecode.emit_pop();
        } else {
            self.push_from_register(dst);
        }
        self.close_active_iterators();
        self.r#return(true);
        self.patch_jump(no_throw);
        self.iterator_close(self.is_async());
        self.emit_type_error("iterator does not have a throw method");
        self.patch_jump(exit);
    }
}
