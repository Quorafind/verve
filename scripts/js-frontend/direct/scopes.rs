use super::*;
use oxc_syntax::symbol::{SymbolFlags as Flags, SymbolId};
use rustc_hash::FxHashSet;

#[derive(Default, Debug)]
pub(super) struct ScopeFacts {
    pub(super) arguments: FxHashSet<ScopeId>,
    pub(super) environments: FxHashSet<ScopeId>,
    #[cfg(feature = "annex-b")]
    annex: FxHashMap<ScopeId, Vec<SymbolId>>,
    #[cfg(feature = "annex-b")]
    moved: FxHashMap<ScopeId, Vec<SymbolId>>,
}

impl ScopeFacts {
    // 每个源文件只扫描一次，延迟编译时直接按函数读取隐式绑定。
    pub(super) fn new(semantic: &oxc_semantic::Semantic<'_>) -> Self {
        let mut result = Self::default();
        let scopes = semantic.scoping();
        for node in semantic.nodes().iter() {
            let arguments = match node.kind() {
                AstKind::IdentifierReference(r) if r.name == "arguments" => true,
                AstKind::Super(_) => false,
                AstKind::NewTarget(_) => false,
                AstKind::ThisExpression(_) => false,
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
                _ => continue,
            };
            let mut arrow = false;
            for scope in scopes.scope_ancestors(node.scope_id()) {
                let flags = scopes.scope_flags(scope);
                if flags.is_arrow() {
                    arrow = true;
                } else if flags.is_function() || flags.is_class_static_block() {
                    if arguments {
                        result.arguments.insert(scope);
                    } else if arrow || !matches!(node.kind(), AstKind::ThisExpression(_)) {
                        result.environments.insert(scope);
                    }
                    break;
                }
            }
        }
        result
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
    match cx.semantic.nodes().kind(cx.scoping().get_node_id(id)) {
        AstKind::Function(f) => Some(&f.params),
        AstKind::ArrowFunctionExpression(f) => Some(&f.params),
        _ => None,
    }
}

fn is_parameter(cx: &Cx<'_, '_>, symbol: SymbolId) -> bool {
    cx.scoping().symbol_declarations(symbol).any(|d| {
        matches!(
            cx.semantic.nodes().kind(d),
            AstKind::FormalParameter(_)
                | AstKind::FormalParameterRest(_)
                | AstKind::BindingRestElement(_)
        )
    })
}

fn has_var(cx: &Cx<'_, '_>, symbol: SymbolId) -> bool {
    cx.scoping()
        .symbol_declarations(symbol)
        .any(|d| matches!(cx.semantic.nodes().kind(d), AstKind::VariableDeclarator(_)))
}

fn captured(cx: &Cx<'_, '_>, id: ScopeId, symbol: SymbolId) -> bool {
    #[cfg(feature = "oxc-index")]
    if cx
        .unit
        .frame
        .captured(cx.scoping().symbol_span(symbol).start)
    {
        return true;
    }
    has_escaping_reference(cx.semantic, id, symbol)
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

impl ByteCompiler<'_> {
    pub(super) fn ox_has_parameter_expr(&self, cx: &Cx<'_, '_>, id: ScopeId) -> bool {
        parameters(cx, id).is_some_and(|p| {
            p.items
                .iter()
                .any(|i| i.initializer.is_some() || pattern_expression(&i.pattern))
                || p.rest
                    .as_ref()
                    .is_some_and(|r| pattern_expression(&r.rest.argument))
        })
    }

    pub(super) fn ox_needs_environment(&self, cx: &Cx<'_, '_>, id: ScopeId) -> bool {
        cx.scoping().scope_flags(id).contains_direct_eval()
            || cx.unit.facts.environments.contains(&id)
            || cx.unit.frame.implicit(cx, id, false)
    }

    pub(super) fn ox_needs_arguments(&self, cx: &Cx<'_, '_>, id: ScopeId) -> bool {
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
                || (!self.ox_has_parameter_expr(cx, id)
                    && (f.is_block_scoped()
                        || (f.is_function() && !f.contains(Flags::FunctionExpression))))
            {
                return false;
            }
        }
        true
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
        let scopes = cx.scoping();
        let name = scopes.symbol_name(symbol);
        let sym = self.ox_sym(name);
        let key = self.ox_name(name);
        if scopes
            .symbol_flags(symbol)
            .intersects(Flags::ConstVariable | Flags::Import)
        {
            scope.create_immutable_binding_with_sym(sym, key.clone(), true);
        } else {
            scope.create_mutable_binding_with_sym(sym, key.clone(), var);
        }
        if !scope.is_global() && (force || captured(cx, id, symbol)) {
            scope.access_binding(&key, true);
        }
    }

    pub(super) fn ox_root_scope(&mut self, cx: &Cx<'_, '_>, module: bool) -> Scope {
        let scopes = cx.scoping();
        let id = scopes.root_scope_id();
        let scope = if module {
            Scope::new(self.lexical_scope.clone(), false)
        } else {
            self.lexical_scope.clone()
        };
        let mut symbols: Vec<_> = scopes.iter_bindings_in(id).collect();
        if !module {
            // 与脚本实例化的 global_lexs 顺序一致。
            symbols.sort_unstable_by_key(|&symbol| scopes.symbol_span(symbol).start);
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
        }
        for symbol in symbols {
            let flags = scopes.symbol_flags(symbol);
            if module || flags.is_block_scoped() {
                self.ox_declare_symbol(
                    cx,
                    &scope,
                    id,
                    symbol,
                    flags.contains(Flags::FunctionScopedVariable),
                    module,
                );
            }
        }
        if module {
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
                }
            }
            scope.escape_all_bindings();
            scope.reorder_binding_indices();
        }
        scope
    }

    pub(super) fn ox_block_scope(&mut self, cx: &Cx<'_, '_>, id: Option<ScopeId>) -> Option<Scope> {
        let id = id?;
        let scopes = cx.scoping();
        // Oxc 将 catch 参数移动到块中，默认值求值时必须隔离块内声明。
        let catch = scopes.scope_flags(id).is_catch_clause();
        let source = if catch {
            match cx.semantic.nodes().kind(scopes.get_node_id(id)) {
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
        let scope = Scope::new(self.lexical_scope.clone(), true);
        if arrow {
            scope.mark_arrow();
        }
        let arguments = !arrow && self.ox_needs_arguments(cx, id);
        if arguments {
            let key = self.ox_name("arguments");
            if cx.scoping().scope_flags(id).is_strict_mode() {
                scope.create_immutable_binding_with_sym(Sym::ARGUMENTS, key.clone(), false);
            } else {
                scope.create_mutable_binding_with_sym(Sym::ARGUMENTS, key.clone(), true);
            }
            scope.access_binding(&key, true);
        }
        let mapped = arguments
            && !cx.scoping().scope_flags(id).is_strict_mode()
            && parameters(cx, id).is_some_and(|p| {
                p.rest.is_none()
                    && p.items
                        .iter()
                        .all(|i| i.pattern.is_binding_identifier() && i.initializer.is_none())
            });
        let split = self.ox_has_parameter_expr(cx, id);
        self.ox_function_bindings(cx, id, &scope, true, !split, mapped);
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
            let parameter = is_parameter(cx, symbol);
            if (params && parameter)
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
        let scopes = cx.scoping();
        let split = self.ox_has_parameter_expr(cx, id);
        let arguments = self.ox_needs_arguments(cx, id);
        #[cfg(feature = "annex-b")]
        if let Some(names) = cx.unit.facts.annex.get(&id) {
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
        for symbol in scopes.iter_bindings_in(id) {
            let flags = scopes.symbol_flags(symbol);
            let name = scopes.symbol_name(symbol);
            #[cfg(feature = "annex-b")]
            let annex = cx
                .unit
                .facts
                .annex
                .get(&id)
                .is_some_and(|v| v.contains(&symbol));
            #[cfg(not(feature = "annex-b"))]
            let annex = false;
            if !annex
                && (!flags.contains(Flags::FunctionScopedVariable)
                    || flags.is_function()
                    || !has_var(cx, symbol))
            {
                continue;
            }
            let copy = is_parameter(cx, symbol) || (name == "arguments" && arguments);
            if copy && !split {
                continue;
            }
            let value = self.register_allocator.alloc();
            if copy {
                let key = self.ox_name(name);
                let binding = self
                    .lexical_scope
                    .outer()
                    .and_then(|p| p.get_binding_reference(&key))
                    .unwrap_or_else(|| cx.fail(scopes.symbol_span(symbol), "缺少参数绑定"));
                let index = self.get_binding(&binding);
                self.emit_binding_access(BindingAccessOpcode::GetName, &index, &value);
            } else {
                self.bytecode.emit_store_undefined(value.variable());
            }
            self.ox_bind(BindingOpcode::InitVar, name, &value);
            self.register_allocator.dealloc(value);
        }
    }
}
