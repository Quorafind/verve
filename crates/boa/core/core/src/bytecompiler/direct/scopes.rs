use super::*;
use oxc_syntax::symbol::{SymbolFlags as Flags, SymbolId};
use rustc_hash::FxHashSet;

#[derive(Default, Debug)]
pub(super) struct ScopeFacts {
    pub(super) has_tla: bool,
    pub(super) arguments: FxHashSet<ScopeId>,
    pub(super) environments: FxHashSet<ScopeId>,
    #[cfg(feature = "annex-b")]
    annex: FxHashMap<ScopeId, Vec<SymbolId>>,
    #[cfg(feature = "annex-b")]
    moved: FxHashMap<ScopeId, Vec<SymbolId>>,
}

impl ScopeFacts {
    pub(super) fn has_annex_in(&self, _id: ScopeId) -> bool {
        #[cfg(feature = "annex-b")]
        {
            self.annex.contains_key(&_id)
        }
        #[cfg(not(feature = "annex-b"))]
        {
            false
        }
    }

    pub(super) fn has_annex(&self) -> bool {
        #[cfg(feature = "annex-b")]
        {
            !self.annex.is_empty()
        }
        #[cfg(not(feature = "annex-b"))]
        {
            false
        }
    }

    // 顶层收集隐式绑定。Annex B 的块级函数使用当前语法树中的标识符，补解析时需要重建。
    pub(super) fn new(semantic: &Semantic<'_>, check_syntax: bool) -> JsResult<Self> {
        let mut result = Self::default();
        let scopes = semantic.scoping();
        for node in semantic.nodes().iter() {
            let kind = node.kind();
            let arguments = match kind {
                AstKind::IdentifierReference(r) if r.name == "arguments" => true,
                AstKind::Super(_) => false,
                AstKind::NewTarget(_) => false,
                AstKind::ThisExpression(_) => false,
                // 收集隐式环境时顺便判定顶层 await，避免模块发射前再次扫描全部节点。
                AstKind::AwaitExpression(_) | AstKind::ForOfStatement(_)
                    if check_syntax && !result.has_tla =>
                {
                    if !matches!(kind, AstKind::ForOfStatement(stmt) if !stmt.r#await) {
                        result.has_tla = !scopes
                            .scope_ancestors(node.scope_id())
                            .any(|s| scopes.scope_flags(s).is_function());
                    }
                    continue;
                }
                #[cfg(feature = "annex-b")]
                AstKind::Function(f) if f.is_declaration() && !f.generator && !f.r#async => {
                    let parent = node.scope_id();
                    let flags = scopes.scope_flags(parent);
                    if !flags.is_var()
                        && !flags.is_strict_mode()
                        && let Some(symbol) = f.id.as_ref().and_then(|i| i.symbol_id.get())
                        && let Some(owner) = scopes
                            .scope_ancestors(parent)
                            .find(|&s| scopes.scope_flags(s).is_var())
                    {
                        result.annex.entry(owner).or_default().push(symbol);
                        if scopes.symbol_scope_id(symbol) == owner {
                            result.moved.entry(parent).or_default().push(symbol);
                        }
                    }
                    continue;
                }
                _ => {
                    if check_syntax {
                        validate::check_node(kind)?;
                    }
                    continue;
                }
            };
            let mut arrow = false;
            for scope in scopes.scope_ancestors(node.scope_id()) {
                let flags = scopes.scope_flags(scope);
                if flags.is_arrow() {
                    arrow = true;
                } else if flags.is_function() || flags.is_class_static_block() {
                    if arguments {
                        result.arguments.insert(scope);
                    } else if arrow || !matches!(kind, AstKind::ThisExpression(_)) {
                        result.environments.insert(scope);
                    }
                    break;
                }
            }
        }
        Ok(result)
    }
}

fn pattern_expression(pattern: &o::BindingPattern<'_>) -> bool {
    match pattern {
        o::BindingPattern::BindingIdentifier(_) => false,
        o::BindingPattern::AssignmentPattern(_) => true,
        o::BindingPattern::ObjectPattern(p) => {
            p.properties
                .iter()
                .any(|k| k.computed || pattern_expression(&k.value))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_expression(&r.argument))
        }
        o::BindingPattern::ArrayPattern(p) => {
            p.elements.iter().flatten().any(pattern_expression)
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_expression(&r.argument))
        }
    }
}

fn parameters<'a>(cx: &Cx<'_, 'a>, id: ScopeId) -> Option<&'a o::FormalParameters<'a>> {
    match cx.full().nodes().kind(cx.scoping().get_node_id(id)) {
        AstKind::Function(f) => Some(&f.params),
        AstKind::ArrowFunctionExpression(f) => Some(&f.params),
        _ => None,
    }
}

fn is_parameter(cx: &Cx<'_, '_>, symbol: SymbolId) -> bool {
    cx.scoping().symbol_declarations(symbol).any(|d| {
        matches!(
            cx.full().nodes().kind(d),
            AstKind::FormalParameter(_)
                | AstKind::FormalParameterRest(_)
                | AstKind::BindingRestElement(_)
        )
    })
}

fn has_var(cx: &Cx<'_, '_>, symbol: SymbolId) -> bool {
    cx.scoping()
        .symbol_declarations(symbol)
        .any(|d| matches!(cx.full().nodes().kind(d), AstKind::VariableDeclarator(_)))
}

fn captured(cx: &Cx<'_, '_>, id: ScopeId, symbol: SymbolId) -> bool {
    let scopes = cx.scoping();
    let frame = &cx.unit.frame;
    if let Some(index) = &frame.index {
        let owner = scopes.symbol_scope_id(symbol);
        let start = scopes.symbol_span(symbol).start;
        if index.escapes(frame.absolute(start)) {
            return true;
        }
        // 索引覆盖所有非根绑定，未命中也有意义。catch 参数和 Annex B 可能在
        // 不同作用域实例化，不能据原符号的归属排除逃逸。重解中保留直接 eval 的约束。
        if owner == id && id != scopes.root_scope_id() && index.can_reuse_facts() {
            return scopes.scope_flags(id).contains_direct_eval();
        }
    }
    has_escaping_reference(cx.full(), id, symbol)
}

pub(super) fn has_escaping_reference(
    semantic: &Semantic<'_>,
    id: ScopeId,
    symbol: SymbolId,
) -> bool {
    let scopes = semantic.scoping();
    scopes.scope_flags(id).contains_direct_eval()
        || scopes.get_resolved_references(symbol).any(|r| {
            scopes
                .scope_ancestors(r.scope_id())
                .take_while(|&s| s != id)
                .any(|s| {
                    let f = scopes.scope_flags(s);
                    // 类字段和静态块由后端单独编译，字段初始化器没有 Oxc 函数节点。
                    f.is_function()
                        || f.is_with()
                        || f.is_class_static_block()
                        || matches!(
                            semantic.nodes().kind(scopes.get_node_id(s)),
                            AstKind::Class(_)
                        )
                })
        })
}

fn finish_declarative(scope: &Scope) {
    scope.reorder_binding_indices();
    if scope.all_bindings_local()
        && let Some(parent) = scope.outer()
    {
        scope.set_index(parent.scope_index());
    }
}

/// 同一函数的建表、形参和 var 初始化共用判定，不跨函数保留语义编号。
#[derive(Clone, Copy, Default)]
pub(super) struct FrameInit {
    pub(super) split: bool,
    pub(super) arguments: bool,
    pub(super) mapped: bool,
}

impl FrameInit {
    pub(super) fn new(cx: &Cx<'_, '_>, id: ScopeId) -> Self {
        let params = parameters(cx, id);
        let split = params.is_some_and(|p| {
            p.items
                .iter()
                .any(|i| i.initializer.is_some() || pattern_expression(&i.pattern))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_expression(&r.rest.argument))
        });
        let arguments = Self::needs_arguments(cx, id, split);
        let mapped = arguments
            && !cx.scoping().scope_flags(id).is_strict_mode()
            && !split
            && params.is_some_and(|p| {
                p.rest.is_none() && p.items.iter().all(|i| i.pattern.is_binding_identifier())
            });
        Self {
            split,
            arguments,
            mapped,
        }
    }

    fn needs_arguments(cx: &Cx<'_, '_>, id: ScopeId, split: bool) -> bool {
        let scopes = cx.scoping();
        let flags = scopes.scope_flags(id);
        if flags.is_arrow()
            || !flags.is_function()
            || !(flags.contains_direct_eval()
                || cx.unit.facts.arguments.contains(&id)
                || cx.unit.frame.implicit(cx, id, true))
        {
            return false;
        }
        if let Some(&symbol) = scopes.get_bindings(id).get("arguments") {
            let f = scopes.symbol_flags(symbol);
            if is_parameter(cx, symbol)
                || (!split
                    && (f.is_block_scoped()
                        || (f.is_function() && !f.contains(Flags::FunctionExpression))))
            {
                return false;
            }
        }
        true
    }
}

impl ByteCompiler<'_> {
    pub(super) fn ox_needs_environment(&self, cx: &Cx<'_, '_>, id: ScopeId) -> bool {
        cx.scoping().scope_flags(id).contains_direct_eval()
            || cx.unit.facts.environments.contains(&id)
            || cx.unit.frame.implicit(cx, id, false)
    }

    fn ox_declare_symbol(
        &mut self,
        cx: &Cx<'_, '_>,
        scope: &Scope,
        id: ScopeId,
        symbol: SymbolId,
        var: bool,
        force: bool,
    ) {
        let escapes = !scope.is_global() && (force || captured(cx, id, symbol));
        self.ox_create_symbol(cx, scope, symbol, var, escapes);
    }

    fn ox_create_symbol(
        &mut self,
        cx: &Cx<'_, '_>,
        scope: &Scope,
        symbol: SymbolId,
        var: bool,
        escapes: bool,
    ) {
        let scopes = cx.scoping();
        let sym = self.ox_sym(scopes.symbol_name(symbol));
        let key = sym.to_js_string(self.interner());
        let access = escapes.then(|| key.clone());
        if scopes
            .symbol_flags(symbol)
            .intersects(Flags::ConstVariable | Flags::Import)
        {
            scope.create_immutable_binding_with_sym(sym, key, true);
        } else {
            scope.create_mutable_binding_with_sym(sym, key, var);
        }
        if let Some(key) = access {
            scope.access_binding(&key, true);
        }
    }

    pub(super) fn ox_root_scope(
        &mut self,
        cx: &Cx<'_, '_>,
        script_symbols: Option<&[SymbolId]>,
    ) -> Scope {
        let scopes = cx.scoping();
        let id = scopes.root_scope_id();
        if let Some(symbols) = script_symbols {
            let scope = self.lexical_scope.clone();
            #[cfg(feature = "annex-b")]
            if let Some(names) = cx.unit.facts.annex.get(&id) {
                for &symbol in names {
                    let name = scopes.symbol_name(symbol);
                    if scopes
                        .get_bindings(id)
                        .get(name)
                        .is_some_and(|&binding| !scopes.symbol_flags(binding).is_block_scoped())
                    {
                        let sym = self.ox_sym(name);
                        self.annex_b_function_names.push(sym);
                    }
                }
            }
            // 复用冲突检查已排序的声明，和 global_lexs 使用同一顺序。
            for &symbol in symbols {
                let flags = scopes.symbol_flags(symbol);
                if flags.is_block_scoped() {
                    self.ox_declare_symbol(
                        cx,
                        &scope,
                        id,
                        symbol,
                        flags.contains(Flags::FunctionScopedVariable),
                        false,
                    );
                }
            }
            return scope;
        }
        // 模块末尾统一标记所有绑定逃逸，不必为每个名称再做一次 access_binding 查找。
        let scope = Scope::new(self.lexical_scope.clone(), false);
        for symbol in scopes.iter_bindings_in(id) {
            let flags = scopes.symbol_flags(symbol);
            self.ox_create_symbol(
                cx,
                &scope,
                symbol,
                flags.contains(Flags::FunctionScopedVariable),
                false,
            );
        }
        for stmt in &cx.program.body {
            if let o::Statement::ExportDefaultDeclaration(d) = stmt {
                let anonymous = match &d.declaration {
                    o::ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.is_none(),
                    o::ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.is_none(),
                    _ => true,
                };
                if anonymous {
                    scope.create_immutable_binding_with_sym(
                        Sym::DEFAULT_EXPORT,
                        self.ox_name("*default*"),
                        true,
                    );
                }
                break;
            }
        }
        scope.escape_all_bindings();
        scope.reorder_binding_indices();
        scope
    }

    pub(super) fn ox_block_scope(&mut self, cx: &Cx<'_, '_>, id: Option<ScopeId>) -> Option<Scope> {
        let id = id?;
        let scopes = cx.scoping();
        // Oxc 将 catch 参数移动到块中，默认值求值时必须隔离块内声明。
        let catch = scopes.scope_flags(id).is_catch_clause();
        let source = if catch {
            match cx.full().nodes().kind(scopes.get_node_id(id)) {
                AstKind::CatchClause(c) => c.body.scope_id.get()?,
                _ => cx.fail(cx.program.span, "catch 作用域缺失"),
            }
        } else {
            id
        };
        let mut result = None;
        for symbol in scopes.iter_bindings_in(source) {
            if scopes.symbol_flags(symbol).contains(Flags::CatchVariable) == catch {
                let scope =
                    result.get_or_insert_with(|| Scope::new(self.lexical_scope.clone(), false));
                self.ox_declare_symbol(cx, scope, id, symbol, false, false);
            }
        }
        // Oxc 将非严格模式的块函数移入外层，块内仍须单独实例化。
        #[cfg(feature = "annex-b")]
        if let Some(moved) = cx.unit.facts.moved.get(&id) {
            for &symbol in moved {
                let scope =
                    result.get_or_insert_with(|| Scope::new(self.lexical_scope.clone(), false));
                self.ox_declare_symbol(cx, scope, id, symbol, false, true);
            }
        }
        if let Some(scope) = &result {
            finish_declarative(scope);
        }
        result
    }

    pub(super) fn ox_function_scope(&mut self, cx: &Cx<'_, '_>, id: ScopeId, arrow: bool) -> Scope {
        self.ox_frame_scope(cx, id, arrow, FrameInit::new(cx, id))
    }

    pub(super) fn ox_frame_scope(
        &mut self,
        cx: &Cx<'_, '_>,
        id: ScopeId,
        arrow: bool,
        init: FrameInit,
    ) -> Scope {
        let scope = Scope::new(self.lexical_scope.clone(), true);
        if arrow {
            scope.mark_arrow();
        }
        if init.arguments {
            let key = self.ox_name("arguments");
            if cx.scoping().scope_flags(id).is_strict_mode() {
                scope.create_immutable_binding_with_sym(Sym::ARGUMENTS, key.clone(), false);
            } else {
                scope.create_mutable_binding_with_sym(Sym::ARGUMENTS, key.clone(), true);
            }
            scope.access_binding(&key, true);
        }
        self.ox_function_bindings(cx, id, &scope, true, !init.split, init.mapped);
        scope.reorder_binding_indices();
        scope
    }

    pub(super) fn ox_body_scope(&mut self, cx: &Cx<'_, '_>, id: ScopeId) -> Scope {
        let scope = Scope::new(self.lexical_scope.clone(), false);
        self.ox_function_bindings(cx, id, &scope, false, true, false);
        finish_declarative(&scope);
        scope
    }

    fn ox_function_bindings(
        &mut self,
        cx: &Cx<'_, '_>,
        id: ScopeId,
        scope: &Scope,
        params: bool,
        body: bool,
        mapped: bool,
    ) {
        let scopes = cx.scoping();
        for symbol in scopes.iter_bindings_in(id) {
            let flags = scopes.symbol_flags(symbol);
            if flags.contains(Flags::FunctionExpression) {
                continue;
            }
            // 无独立形参环境且不需要参数别名时，每个符号只需声明一次。
            let unified = params && body && !mapped;
            let parameter = !unified && is_parameter(cx, symbol);
            if unified
                || (params && parameter)
                || (body && (!parameter || flags.is_function() || has_var(cx, symbol)))
            {
                self.ox_declare_symbol(
                    cx,
                    scope,
                    id,
                    symbol,
                    !flags.is_block_scoped(),
                    mapped && parameter,
                );
            }
        }
    }

    pub(super) fn ox_init_vars(&mut self, cx: &Cx<'_, '_>, id: ScopeId) {
        self.ox_init_frame_vars(cx, id, FrameInit::new(cx, id));
    }

    // var 在函数入口显式初始化。局部绑定直接写目标寄存器，其余绑定共享一个只读临时值。
    pub(super) fn ox_init_undefined_var(&mut self, name: &str, scratch: &mut Option<Register>) {
        let key = self.ox_name(name);
        let binding = self.lexical_scope.set_mutable_binding(key.clone());
        let index = match binding {
            Ok(binding) => self.insert_binding(binding),
            Err(BindingLocatorError::MutateImmutable) => {
                let index = self.get_or_insert_string(key);
                self.bytecode.emit_throw_mutate_immutable(index.into());
                return;
            }
            Err(BindingLocatorError::Silent) => return,
        };
        if let BindingKind::Local(Some(reg)) = index {
            self.bytecode.emit_store_undefined(reg.into());
            return;
        }
        let value = scratch.get_or_insert_with(|| {
            let value = self.register_allocator.alloc();
            self.bytecode.emit_store_undefined(value.variable());
            value
        });
        self.emit_binding_access(BindingAccessOpcode::DefInitVar, &index, value);
    }

    pub(super) fn ox_init_frame_vars(&mut self, cx: &Cx<'_, '_>, id: ScopeId, init: FrameInit) {
        let scopes = cx.scoping();
        if scopes.get_bindings(id).is_empty() {
            return;
        }
        #[cfg(feature = "annex-b")]
        let annex_names = cx.unit.facts.annex.get(&id);
        #[cfg(feature = "annex-b")]
        if let Some(names) = annex_names {
            for &symbol in names {
                let name = scopes.symbol_name(symbol);
                if let Some(&binding) = scopes.get_bindings(id).get(name)
                    && !is_parameter(cx, binding)
                    && !scopes.symbol_flags(binding).is_block_scoped()
                {
                    let sym = self.ox_sym(name);
                    self.annex_b_function_names.push(sym);
                }
            }
        }
        let mut scratch = None;
        for symbol in scopes.iter_bindings_in(id) {
            let flags = scopes.symbol_flags(symbol);
            #[cfg(feature = "annex-b")]
            let annex = annex_names.is_some_and(|v| v.contains(&symbol));
            #[cfg(not(feature = "annex-b"))]
            let annex = false;
            if !annex
                && (!flags.contains(Flags::FunctionScopedVariable)
                    || flags.is_function()
                    || !has_var(cx, symbol))
            {
                continue;
            }
            let name = scopes.symbol_name(symbol);
            if !is_parameter(cx, symbol) && !(init.arguments && name == "arguments") {
                self.ox_init_undefined_var(name, &mut scratch);
                continue;
            }
            if !init.split {
                continue;
            }
            let value = self.register_allocator.alloc();
            let key = self.ox_name(name);
            let binding = self
                .lexical_scope
                .outer()
                .and_then(|p| p.get_binding_reference(&key))
                .unwrap_or_else(|| cx.fail(scopes.symbol_span(symbol), "缺少参数绑定"));
            let index = self.get_binding(&binding);
            self.emit_binding_access(BindingAccessOpcode::GetName, &index, &value);
            self.emit_binding(BindingOpcode::InitVar, key, &value);
            self.register_allocator.dealloc(value);
        }
        if let Some(value) = scratch {
            self.register_allocator.dealloc(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_environment_and_arguments_are_independent() {
        for (source, split, arguments, mapped) in [
            ("function f(x,x){return arguments}", false, true, true),
            (
                "function f(x){'use strict';return arguments}",
                false,
                true,
                false,
            ),
            ("function f({x}){return arguments}", false, true, false),
            ("function f(...rest){return arguments}", false, true, false),
            ("function f(x=1){return arguments}", true, true, false),
            ("function f({x=2}){return x}", true, false, false),
            (
                "function f(arguments){return arguments}",
                false,
                false,
                false,
            ),
            (
                "function f(){function arguments(){} return arguments}",
                false,
                false,
                false,
            ),
        ] {
            with_program(source, SourceType::script(), 0, true, |cx| {
                let o::Statement::FunctionDeclaration(f) = &cx.program.body[0] else {
                    unreachable!();
                };
                let init = FrameInit::new(cx, f.scope_id());
                assert_eq!(
                    (init.split, init.arguments, init.mapped),
                    (split, arguments, mapped),
                    "{source}"
                );
                Ok(())
            })
            .unwrap();
        }
    }
}
