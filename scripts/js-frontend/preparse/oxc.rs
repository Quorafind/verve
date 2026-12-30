//! 仅在隔离的 Oxc 副本启用。摘要节点只供捕获分析，不能作为函数实现执行。
use crate::{Kind, ParserConfig, ParserImpl};
use boa_ast::{LinearPosition, Position};
use boa_interner::{Interner, Sym};
use boa_parser::{PreParseOutcome, try_preparse_function_body};
use oxc_allocator::{ArenaBox, ArenaVec, GetAllocator};
use oxc_ast::ast::{BindingPattern, Expression, FormalParameters, FunctionBody, Statement};
use oxc_span::Span;

pub(crate) struct Scan {
    pub(crate) hits: Vec<Span>,
    root: Option<u32>,
    names: Vec<Sym>,
    interner: Interner,
}

impl Scan {
    pub(crate) fn new(root: Option<u32>) -> Self {
        Self {
            hits: Vec::new(),
            root,
            names: Vec::new(),
            interner: Interner::new(),
        }
    }
}

impl<'a, C: ParserConfig> ParserImpl<'a, C> {
    pub(crate) fn verve_body(
        &mut self,
        function: u32,
        params: &FormalParameters<'a>,
    ) -> Option<ArenaBox<'a, FunctionBody<'a>>> {
        let start = self.cur_start();
        let inner = self.cur_token().end() as usize;
        let state = self.verve.as_deref_mut()?;
        if self.token.kind() != Kind::LCurly
            || state.root == Some(start)
            || params.rest.is_some()
            || self.source_text[..function as usize]
                .trim_end()
                .ends_with('(')
        {
            return None;
        }
        state.names.clear();
        for param in &params.items {
            let BindingPattern::BindingIdentifier(id) = &param.pattern else {
                return None;
            };
            if param.initializer.is_some() {
                return None;
            }
            state
                .names
                .push(state.interner.get_or_intern(id.name.as_str()));
        }

        // 严格模式尝试失败、歧义和早期错误均由原 Oxc 路径复核。
        // 只采用 UTF-8 边界，行列和 UTF-16 坐标由直编器按完整源码恢复。
        let PreParseOutcome::Parsed { lazy, end_byte, .. } = try_preparse_function_body(
            self.source_text,
            inner,
            Position::new(1, 1),
            LinearPosition::new(0),
            true,
            &state.names,
            &mut state.interner,
        ) else {
            return None;
        };
        if lazy.strict
            || lazy.contains_direct_eval
            || lazy.contains_super
            || lazy.contains_new_target
            || lazy
                .top_level_lex_names
                .iter()
                .any(|name| state.names.contains(name))
            || end_byte <= inner
            || self.source_text.as_bytes().get(end_byte - 1) != Some(&b'}')
        {
            return None;
        }
        // Boa 的脚本扫描器允许用 await 作普通绑定。模块必须让 Oxc 检查，即使
        // 该名字只在局部声明中出现，已被扫描器从自由变量集合中去掉。
        if self.source_type.is_module() && self.source_text[inner..end_byte].contains("await") {
            return None;
        }
        let span = Span::new(start, u32::try_from(end_byte).ok()?);
        let state = self.verve.as_deref()?;
        let mut statements = ArenaVec::with_capacity_in(
            lazy.referenced_idents.len() + usize::from(lazy.contains_this),
            self,
        );
        // 每个自由变量一个引用。Oxc 负责向外解析绑定及参数遮蔽。
        for &symbol in &lazy.referenced_idents {
            let text = state.interner.resolve_expect(symbol).utf8()?;
            let name = self.ident(self.allocator().alloc_str(text));
            let expr = Expression::new_identifier(span, name, self);
            statements.push(Statement::new_expression_statement(span, expr, self));
        }
        if lazy.contains_this {
            let expr = Expression::new_this_expression(span, self);
            statements.push(Statement::new_expression_statement(span, expr, self));
        }
        self.verve.as_deref_mut()?.hits.push(span);
        self.lexer
            .verve_seek_close(self.source_text.len() - (end_byte - 1));
        self.bump_any();
        self.expect(Kind::RCurly);
        Some(FunctionBody::boxed(
            span,
            ArenaVec::new_in(self),
            statements,
            self,
        ))
    }
}
