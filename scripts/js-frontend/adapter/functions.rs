use super::super::preparser::{PreParseOutcome, try_preparse_function_body};
use super::*;
use b::function::{self as f, FormalParameterList, FunctionBody};

impl Lower<'_> {
    pub(super) fn function_expr(&mut self, node: &o::Function<'_>) -> L<b::Expression> {
        let name = node
            .id
            .as_ref()
            .map(|id| self.id(id.name.as_str(), id.span));
        let (params, body) = self.lower_function(node, !node.pife)?;
        let range = self.range(node.span);
        let span = self.span(node.span);
        let bound = name.is_some();
        Ok(match (node.r#async, node.generator) {
            (false, false) => {
                f::FunctionExpression::new(name, params, body, Some(range), bound, span).into()
            }
            (false, true) => {
                f::GeneratorExpression::new(name, params, body, range, bound, span).into()
            }
            (true, false) => {
                f::AsyncFunctionExpression::new(name, params, body, range, bound, span).into()
            }
            (true, true) => {
                f::AsyncGeneratorExpression::new(name, params, body, range, bound, span).into()
            }
        })
    }

    pub(super) fn function_decl(
        &mut self,
        node: &o::Function<'_>,
        default: bool,
    ) -> L<b::Declaration> {
        let name = match &node.id {
            Some(id) => self.id(id.name.as_str(), id.span),
            None if default => Id::new(Sym::DEFAULT, self.span(node.params.span)),
            None => return Err(self.error(node.span, "缺少函数声明名称")),
        };
        let (params, body) = self.lower_function(node, true)?;
        let range = self.range(node.span);
        Ok(match (node.r#async, node.generator) {
            (false, false) => f::FunctionDeclaration::new(name, params, body, range).into(),
            (false, true) => f::GeneratorDeclaration::new(name, params, body, range).into(),
            (true, false) => f::AsyncFunctionDeclaration::new(name, params, body, range).into(),
            (true, true) => f::AsyncGeneratorDeclaration::new(name, params, body, range).into(),
        })
    }

    pub(super) fn function_parts(
        &mut self,
        node: &o::Function<'_>,
    ) -> L<(FormalParameterList, FunctionBody)> {
        // 对象与类方法沿用原解析器的完整转换路径，保留 super 和私有名上下文。
        self.lower_function(node, false)
    }

    fn lower_function(
        &mut self,
        node: &o::Function<'_>,
        candidate: bool,
    ) -> L<(FormalParameterList, FunctionBody)> {
        if node.declare
            || node.type_parameters.is_some()
            || node.this_param.is_some()
            || node.return_type.is_some()
        {
            return Err(self.error(node.span, "不支持 TypeScript 函数"));
        }
        let body = node
            .body
            .as_ref()
            .ok_or_else(|| self.error(node.span, "缺少函数体"))?;
        let params = self.params(&node.params)?;
        let body =
            self.lower_block_body(body, &params, candidate && !node.generator && !node.r#async)?;
        Ok((params, body))
    }

    pub(super) fn arrow(&mut self, node: &o::ArrowFunctionExpression<'_>) -> L<b::Expression> {
        if node.type_parameters.is_some() || node.return_type.is_some() {
            return Err(self.error(node.span, "不支持 TypeScript 箭头函数"));
        }
        let params = self.params(&node.params)?;
        let body = if let Some(block) = node.body.as_function_body() {
            self.lower_block_body(block, &params, !node.r#async && !node.pife)?
        } else if let Some(expr) = node.get_expression() {
            let ret = b::statement::Return::new(Some(self.expr(expr)?));
            let list = b::StatementList::new(
                [b::Statement::Return(ret).into()],
                self.linear(expr.span().end),
                false,
            );
            FunctionBody::new(list, self.span(expr.span()))
        } else {
            return Err(self.error(node.span, "缺少箭头函数体"));
        };
        let range = self.range(node.span);
        let span = self.span(node.span);
        Ok(if node.r#async {
            f::AsyncArrowFunction::new(None, params, body, range, span).into()
        } else {
            f::ArrowFunction::new(None, params, body, range, span).into()
        })
    }

    fn lower_block_body(
        &mut self,
        body: &o::FunctionBody<'_>,
        params: &FormalParameterList,
        candidate: bool,
    ) -> L<FunctionBody> {
        let span = body.span;
        let own_strict = body.has_use_strict_directive();
        if self.lazy && candidate && !params.has_expressions() {
            // Oxc 的 span 包含两侧花括号。预解析器从左括号之后起步，
            // 命中便直接保留捕获摘要，不再转换或重复统计嵌套函数。
            let start = span.start + 1;
            let names = b::operations::bound_names(params);
            match try_preparse_function_body(
                self.source,
                start as usize,
                self.pos(start),
                self.linear(start),
                self.strict,
                &names,
                self.interner,
            ) {
                PreParseOutcome::Parsed { lazy, end_byte, .. } => {
                    if end_byte != span.end as usize || lazy.strict != own_strict {
                        return Err(self.error(span, "预解析器与 Oxc 的函数边界或严格模式不一致"));
                    }
                    let (count, bytes) = crate::FRONT_LAZY.get();
                    crate::FRONT_LAZY.set((count + 1, bytes + (lazy.byte_end - lazy.byte_start)));
                    return Ok(FunctionBody::new_lazy(lazy, self.span(span)));
                }
                PreParseOutcome::SyntaxError(err) => return Err(self.error(span, &err.to_string())),
                PreParseOutcome::Bailout => {}
            }
        }
        // 继承严格模式影响子节点，但 StatementList 只记录本函数自身的指令。
        let outer = self.strict;
        self.strict |= own_strict;
        let list = self.list(&body.directives, &body.statements, span.end, own_strict);
        self.strict = outer;
        Ok(FunctionBody::new(list?, self.span(span)))
    }
}
