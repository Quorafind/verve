//! 首次完整解析后只保存源码范围。局部语法树的生命周期严格限于一次补编译。
use super::*;
use oxc_parser::fragment::Form;

#[derive(Default)]
pub(super) struct Frame {
    pub(super) bytes: Option<OS>,
    pub(super) index: Option<Rc<index::Index>>,
    pub(super) in_with: bool,
    method: Option<LinearSpan>,
    pub(super) layout: Option<replay::Layout>,
}

impl Frame {
    pub(super) fn absolute(&self, local: u32) -> u32 {
        self.bytes.map_or(local, |span| span.start + local)
    }

    pub(super) fn method_range(&self, span: OS) -> Option<LinearSpan> {
        self.method.filter(|_| span.start == 0)
    }

    pub(super) fn defer(&self, cx: &Cx<'_, '_>, node: AstKind<'_>) -> bool {
        cx.semantic.is_none_or(|s| !direct_call(s, node.node_id()))
    }
}

/// 首轮建索引与补编译采用相同判定，只改变发射时机，不改写调用或属性分派。
#[inline]
pub(super) fn direct_call(semantic: &Semantic<'_>, node: NodeId) -> bool {
    let nodes = semantic.nodes();
    let mut value = node;
    loop {
        let parent = nodes.parent_id(value);
        match nodes.kind(parent) {
            AstKind::ParenthesizedExpression(_) => {}
            // (0, fn)() 仅调用末项。逐层向上匹配，避免从调用点重新剥括号。
            AstKind::SequenceExpression(seq)
                if seq
                    .expressions
                    .last()
                    .is_some_and(|e| e.span() == nodes.kind(value).span()) => {}
            AstKind::CallExpression(call) => {
                let span = nodes.kind(value).span();
                return call.callee.span() == span || forwards_argument(semantic, call, span);
            }
            AstKind::NewExpression(new) => {
                return new.callee.span() == nodes.kind(value).span()
                    && matches!(nodes.kind(node), AstKind::Function(f) if !f.r#async && !f.generator);
            }
            AstKind::StaticMemberExpression(member)
                if !member.optional
                    && matches!(member.property.name.as_str(), "call" | "apply") =>
            {
                let mut callee = parent;
                while let AstKind::ParenthesizedExpression(_) = nodes.parent_kind(callee) {
                    callee = nodes.parent_id(callee);
                }
                return matches!(nodes.parent_kind(callee), AstKind::CallExpression(call)
                    if !call.optional && call.callee.span() == nodes.kind(callee).span());
            }
            _ => return false,
        }
        value = parent;
    }
}

// 只看同步包装器入口处直接转调的简单形参，例如 (function(exports, require) {
// var x = require("x"); ... })(exports, loader)。不扫描引用表，跳过子函数不影响判定。
fn forwards_argument(semantic: &Semantic<'_>, call: &o::CallExpression<'_>, arg: OS) -> bool {
    use o::{Expression as E, Statement as S};
    fn first<'p, 'a>(body: &'p o::FunctionBody<'a>) -> Option<&'p E<'a>> {
        match body.statements.first()? {
            S::ExpressionStatement(stmt) => Some(&stmt.expression),
            S::ReturnStatement(stmt) => stmt.argument.as_ref(),
            S::VariableDeclaration(decl) => decl.declarations.first()?.init.as_ref(),
            _ => None,
        }
    }
    // 限定小包装器，避免有大量函数实参时反复扫描同一组形参和括号。
    if call.arguments.len() > 4 {
        return false;
    }
    let (params, expr) = match call.callee.without_parentheses() {
        E::FunctionExpression(f) if !f.generator && !f.r#async => {
            (&f.params, f.body.as_deref().and_then(first))
        }
        E::ArrowFunctionExpression(f) if !f.r#async => (
            &f.params,
            f.get_expression()
                .or_else(|| f.get_function_body().and_then(first)),
        ),
        _ => return false,
    };
    let Some(E::CallExpression(inner)) = expr.map(E::without_parentheses) else {
        return false;
    };
    let E::Identifier(id) = inner.callee.without_parentheses() else {
        return false;
    };
    if params.items.len() > 4 || params.rest.is_some() || inner.optional {
        return false;
    }
    let scopes = semantic.scoping();
    let Some(target) = scopes.get_reference(id.reference_id()).symbol_id() else {
        return false;
    };
    // 同名函数声明会在执行首条语句前覆盖形参。
    if scopes.symbol_flags(target).is_function() {
        return false;
    }
    let mut found = false;
    for (i, param) in params.items.iter().enumerate() {
        let o::BindingPattern::BindingIdentifier(binding) = &param.pattern else {
            return false;
        };
        if param.initializer.is_some()
            || matches!(call.arguments.get(i), Some(o::Argument::SpreadElement(_)))
        {
            return false;
        }
        if binding.symbol_id.get() == Some(target) {
            if found || !call.arguments.get(i).is_some_and(|a| a.span() == arg) {
                return false;
            }
            found = true;
        }
    }
    found
}

#[derive(Clone)]
pub(super) struct Body {
    coords: Rc<positions::Coordinates>,
    index: Option<Rc<index::Index>>,
    source_type: SourceType,
    identifier: u32,
    bytes: OS,
    display_start: u32,
    form: Form,
    in_with: bool,
}

impl Body {
    pub(super) fn capture(cx: &Cx<'_, '_>, kind: AstKind<'_>, display: OS, method: bool) -> Self {
        let frame = &cx.unit.frame;
        let span = kind.span();
        let form = match kind {
            AstKind::Function(f) if method => Form::Method {
                async_: f.r#async,
                generator: f.generator,
            },
            AstKind::Function(f) if f.is_declaration() && f.id.is_none() => Form::AnonymousDefault,
            AstKind::Function(f) if f.is_declaration() => Form::Declaration,
            AstKind::ArrowFunctionExpression(_) => Form::Arrow,
            _ => Form::Expression,
        };
        Self {
            coords: Rc::clone(&cx.unit.coords),
            index: frame.index.clone(),
            source_type: cx.program.source_type,
            identifier: cx.identifier,
            bytes: OS::new(frame.absolute(span.start), frame.absolute(span.end)),
            display_start: frame.absolute(display.start),
            form,
            in_with: cx.in_with(kind),
        }
    }

    pub(super) fn materialize<T>(
        self,
        source: &SourceText,
        strict: bool,
        lazy_nested: bool,
        compile: impl FnOnce(&Cx<'_, '_>, AstKind<'_>) -> T,
    ) -> Result<T, &'static str> {
        // 原文可能因调试器或 Function.toString 的调用已经转成 UTF-16。此时只转换当前范围。
        let shared = source.shared_utf8();
        let converted;
        let text = if let Some(shared) = &shared {
            shared
                .get(self.bytes.start as usize..self.bytes.end as usize)
                .ok_or("延迟函数的原文范围无效")?
        } else {
            let span = LinearSpan::new(
                self.coords.linear(self.bytes.start),
                self.coords.linear(self.bytes.end),
            );
            let input = SpannedSourceText::new(source.clone(), Some(span));
            converted = String::from_utf16(input.to_code_points().ok_or("缺少延迟函数原文")?)
                .map_err(|_| "延迟函数编码无效")?;
            &converted
        };
        if text.len() != (self.bytes.end - self.bytes.start) as usize {
            return Err("补解析的原文长度改变");
        }
        let arena = oxc_allocator::Allocator::default();
        let cursor = self
            .index
            .as_ref()
            .filter(|_| lazy_nested)
            .and_then(|i| i.cursor(self.bytes));
        let (parsed, hits) = oxc_parser::Parser::new(&arena, text, self.source_type)
            .parse_fragment(self.form, strict, cursor);
        if parsed.panicked || !parsed.diagnostics.is_empty() {
            return Err("Oxc 无法还原原始函数");
        }
        let program = arena.alloc(parsed.program);
        let node = match program.body.first() {
            Some(o::Statement::FunctionDeclaration(f)) => AstKind::Function(f),
            Some(o::Statement::ExpressionStatement(stmt)) => match &stmt.expression {
                o::Expression::FunctionExpression(f) => AstKind::Function(f),
                o::Expression::ArrowFunctionExpression(f) => AstKind::ArrowFunctionExpression(f),
                _ => return Err("补解析未能定位函数表达式"),
            },
            _ => return Err("补解析未能定位函数"),
        };
        if node.span() != OS::new(0, text.len() as u32) {
            return Err("补解析的函数范围不一致");
        }
        // 只有同源且范围完全一致的函数可复用。立即编译所有子函数时仍需完整语义。
        let layout = self
            .index
            .as_ref()
            .filter(|_| lazy_nested && !self.in_with)
            .and_then(|i| i.replay.find(self.bytes));
        let semantic = if layout.is_some() {
            None
        } else {
            // 依实际读取的字节估算容量，长字符串和注释不能引发无上限的预分配。
            let skipped: u32 = hits.iter().map(|s| s.end - s.start).sum();
            let n = (self.bytes.end - self.bytes.start)
                .saturating_sub(skipped)
                .min(65536);
            let stats = oxc_semantic::Stats::new(12 + n / 3, 3 + n / 64, 3 + n / 32, 4 + n / 14);
            let checked = SemanticBuilder::new_compiler()
                .with_build_nodes(true)
                .with_check_syntax_error(false)
                .with_stats(stats)
                .build(program);
            if !checked.diagnostics.is_empty() {
                return Err("Oxc 无法恢复函数作用域");
            }
            Some(checked.semantic)
        };
        let facts = if let Some(semantic) = semantic.as_ref()
            && !self.index.as_ref().is_some_and(|i| i.can_reuse_facts())
        {
            scopes::ScopeFacts::new(semantic, false).map_err(|_| "无法还原函数绑定")?
        } else {
            scopes::ScopeFacts::default()
        };
        let frame = Frame {
            layout,
            index: self.index,
            bytes: Some(self.bytes),
            in_with: self.in_with,
            method: matches!(self.form, Form::Method { .. }).then(|| {
                LinearSpan::new(
                    self.coords.linear(self.display_start),
                    self.coords.linear(self.bytes.end),
                )
            }),
        };
        let unit = Unit {
            coords: self.coords,
            frame,
            facts,
        };
        let cx = Cx {
            unit: &unit,
            source: text,
            program,
            semantic: semantic.as_ref(),
            identifier: self.identifier,
        };
        Ok(compile(&cx, node))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_immediate_targets_are_compiled_with_the_caller() {
        for (source, expected) in [
            ("(0, ()=>1, ()=>2)()", &[false, true][..]),
            ("(function(){}).apply(null, [])", &[true]),
            ("(function(){}).call(null)", &[true]),
            ("new (function(){this.x=1})()", &[true]),
            ("new (()=>1)()", &[false]),
            ("(f=>f())(()=>42)", &[true, true]),
            ("(f=>()=>f())(()=>42)", &[true, false, false]),
            ("(f=>f?.())(()=>42)", &[true, false]),
            (
                "(function(f){ f(); function f(){} })(()=>1)",
                &[true, false, false],
            ),
            ("let f=(function(){}).call", &[false]),
            ("let x=(function(){}).bind(null)", &[false]),
            ("sink(()=>1, function(){})", &[false, false]),
        ] {
            with_program(source, SourceType::script(), 0, true, |cx| {
                let semantic = cx.full();
                let scopes = semantic.scoping();
                let actual: Vec<_> = scopes
                    .scope_descendants_from_root()
                    .filter(|&id| scopes.scope_flags(id).is_function())
                    .map(|id| direct_call(semantic, scopes.get_node_id(id)))
                    .collect();
                assert_eq!(actual.as_slice(), expected, "{source}");
                Ok(())
            })
            .unwrap();
        }
    }
}
