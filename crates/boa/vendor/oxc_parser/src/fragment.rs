//! Verve 按需编译入口。仅解析已在原上下文验证过的函数区间。
//! 不拼接源码，所有节点的位置均相对于当前 UTF-8 切片。
use crate::{Kind, ParserConfig, ParserImpl, js::FunctionKind};
use oxc_allocator::ArenaVec;
use oxc_ast::ast::{Directive, Expression, Program, Statement, StringLiteral};
use oxc_span::Span;

/// 由首轮解析保存的函数形式。方法的切片始于形参左括号。
#[derive(Clone, Copy)]
pub enum Form {
    Declaration,
    AnonymousDefault,
    Expression,
    Arrow,
    Method { async_: bool, generator: bool },
}

impl<'a, C: ParserConfig> ParserImpl<'a, C> {
    pub(crate) fn verve_fragment(&mut self, form: Form, strict: bool) -> Program<'a> {
        let Ok(end) = u32::try_from(self.source_text.len()) else {
            return self.unexpected();
        };
        let span = Span::new(0, end);
        // 源文件的 Script/Module 目标仍决定 import.meta 等规则。片段本身不处于
        // 模块顶层，箭头继承的 new.target 已在外侧验证，async/yield 由函数头恢复。
        self.ctx = self
            .ctx
            .and_await(false)
            .and_yield(false)
            .and_new_target(true);
        self.bump_any();
        if self.cur_start() != 0 || self.at(Kind::Eof) {
            return self.unexpected();
        }
        let statement = match form {
            Form::Declaration | Form::AnonymousDefault => {
                let kind = if matches!(form, Form::AnonymousDefault) {
                    FunctionKind::DefaultExport
                } else {
                    FunctionKind::Declaration
                };
                let is_async = self.eat(Kind::Async);
                if !self.at(Kind::Function) {
                    return self.unexpected();
                }
                let function = self.parse_function_impl(0, is_async, kind);
                // 匿名默认导出在原模块已经完成链接。这里不能替它创建同名绑定。
                if function.id.is_none() != matches!(form, Form::AnonymousDefault) {
                    return self.unexpected();
                }
                Statement::FunctionDeclaration(function)
            }
            Form::Expression | Form::Arrow => {
                let expression = self.parse_assignment_expression_or_higher();
                // 早期预解析的块箭头也可能按 Expression 传入。
                if !matches!(expression, Expression::ArrowFunctionExpression(_))
                    && !(matches!(form, Form::Expression)
                        && matches!(expression, Expression::FunctionExpression(_)))
                {
                    return self.unexpected();
                }
                Statement::new_expression_statement(span, expression, self)
            }
            Form::Method { async_, generator } => {
                // 键及修饰符不在片段中。JS 模式的生成器只检查星号是否存在。
                if !self.at(Kind::LParen) {
                    return self.unexpected();
                }
                let method =
                    self.parse_method(async_, generator.then_some(0), FunctionKind::ObjectMethod);
                Statement::new_expression_statement(
                    span,
                    Expression::FunctionExpression(method),
                    self,
                )
            }
        };
        if !self.at(Kind::Eof) || self.prev_token_end != span.end {
            return self.unexpected();
        }

        // 语义构建器从 Program.directives 恢复严格脚本环境。指令不占原文位置，
        // 也不应加到函数体里，否则会误报非简单形参非法。
        let mut directives = ArenaVec::new_in(self);
        if strict && !self.source_type.is_module() {
            let at = Span::empty(0);
            let literal = StringLiteral::new(at, "use strict", None, self);
            directives.push(Directive::new(at, literal, "use strict", self));
        }
        Program::new(
            span,
            self.source_type,
            self.source_text,
            [],
            None,
            directives,
            [statement],
            self,
        )
    }
}
