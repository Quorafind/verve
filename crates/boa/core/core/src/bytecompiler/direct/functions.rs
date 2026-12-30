use super::*;
use boa_ast::{declaration::Variable, function::FormalParameter};
use rustc_hash::FxHashSet;

fn length(params: &o::FormalParameters<'_>) -> u32 {
    params
        .items
        .iter()
        .take_while(|p| p.initializer.is_none())
        .count() as u32
}

fn function_span(cx: &Cx<'_, '_>, node: AstKind<'_>, method: bool, span: OS) -> OS {
    if method {
        // Oxc 的方法函数节点从参数开始，源码回显还必须包含方法名。
        match cx.full().nodes().parent_kind(node.node_id()) {
            AstKind::ObjectProperty(p) => return p.span,
            AstKind::MethodDefinition(m) if !m.r#static => return m.span,
            AstKind::MethodDefinition(m) => {
                // static 是类元素修饰符，不属于方法本身。按已记录的注释边界跳过空白。
                let mut start = m.span.start + 6;
                let skip = |at: u32| {
                    let text = &cx.source[at as usize..];
                    let trimmed =
                        text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                    at + (text.len() - trimmed.len()) as u32
                };
                start = skip(start);
                for comment in cx.full().comments_range(start..m.span.end) {
                    if comment.span.start != start {
                        break;
                    }
                    start = skip(comment.span.end);
                }
                return OS::new(start, m.span.end);
            }
            _ => {}
        }
    }
    span
}

impl ByteCompiler<'_> {
    pub(super) fn ox_function(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::Function<'_>,
        inferred: Option<Sym>,
        method: bool,
    ) -> u32 {
        if node.body.is_none()
            || node.declare
            || node.type_parameters.is_some()
            || node.this_param.is_some()
            || node.return_type.is_some()
        {
            cx.fail(node.span, "不支持无实现或带类型的函数");
        }
        let name = node
            .id
            .as_ref()
            .map(|id| self.ox_sym(id.name.as_str()))
            .or(inferred);
        self.ox_function_index(
            cx,
            AstKind::Function(node),
            name,
            &node.params,
            self.strict() || node.has_use_strict_directive(),
            false,
            method,
            node.r#async,
            node.generator,
            node.span,
        )
    }

    pub(super) fn ox_arrow(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::ArrowFunctionExpression<'_>,
        inferred: Option<Sym>,
    ) -> u32 {
        if node.type_parameters.is_some() || node.return_type.is_some() {
            cx.fail(node.span, "不支持带类型的箭头函数");
        }
        self.ox_function_index(
            cx,
            AstKind::ArrowFunctionExpression(node),
            inferred,
            &node.params,
            self.strict() || node.has_use_strict_directive(),
            true,
            false,
            node.r#async,
            false,
            node.span,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn ox_function_index(
        &mut self,
        cx: &Cx<'_, '_>,
        node: AstKind<'_>,
        name: Option<Sym>,
        params: &o::FormalParameters<'_>,
        strict: bool,
        arrow: bool,
        method: bool,
        async_: bool,
        generator: bool,
        span: OS,
    ) -> u32 {
        let name = name
            .unwrap_or(Sym::EMPTY_STRING)
            .to_js_string(self.interner());
        if self.lazy_functions && cx.unit.frame.defer(cx, node) {
            return self.ox_defer(
                cx,
                node,
                name,
                length(params),
                strict,
                arrow,
                method,
                async_,
                generator,
                function_span(cx, node, method, span),
            );
        }
        let code = Self::ox_compile_function(
            cx,
            node,
            name,
            method,
            strict,
            self.variable_scope.clone(),
            self.lexical_scope.clone(),
            self.source_text(),
            self.source_path.clone(),
            self.lazy_functions,
            self.interner,
            self.heap,
        );
        self.push_function_to_constants(code)
    }

    // 函数节点来自当前语法树。复用绑定布局时无需给整棵子树分配 NodeId。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ox_compile_function(
        cx: &Cx<'_, '_>,
        node: AstKind<'_>,
        name: JsString,
        method: bool,
        strict: bool,
        variable: Scope,
        lexical: Scope,
        source: SourceText,
        path: SourcePath,
        lazy_nested: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> HeapBox<CodeBlock> {
        let kind = node;
        let (params, arrow, async_, generator) = match kind {
            AstKind::Function(n) => (&*n.params, false, n.r#async, n.generator),
            AstKind::ArrowFunctionExpression(n) => (&*n.params, true, n.r#async, false),
            _ => cx.fail(kind.span(), "延迟编译节点并非函数"),
        };
        let in_with = cx.in_with(kind);
        let range = cx
            .unit
            .frame
            .method_range(kind.span())
            .unwrap_or_else(|| cx.range(function_span(cx, node, method, kind.span())));
        let text = SpannedSourceText::new(source, Some(range));
        let mut compiler = ByteCompiler::new(
            name, strict, false, variable, lexical, async_, generator, interner, heap, in_with,
            text, path,
        );
        compiler.lazy_functions = lazy_nested;
        compiler.code_block_flags.set(
            CodeBlockFlags::HAS_PROTOTYPE_PROPERTY,
            !arrow && !method && !async_ && !generator,
        );
        if arrow {
            compiler.this_mode = ThisMode::Lexical;
        }
        match kind {
            AstKind::Function(n) => {
                // 命名函数表达式的自引用位于参数环境之外。推断出来的 name 不创建绑定。
                if !method
                    && n.r#type == o::FunctionType::FunctionExpression
                    && let Some(id) = &n.id
                    && cx.unit.frame.layout.map_or_else(
                        || {
                            cx.scoping()
                                .scope_flags(n.scope_id())
                                .contains_direct_eval()
                                || cx.unit.frame.captured(id.span.start)
                                || id.symbol_id.get().is_none_or(|symbol| {
                                    !cx.scoping().get_resolved_reference_ids(symbol).is_empty()
                                })
                        },
                        |layout| layout.self_name,
                    )
                {
                    let sym = compiler.ox_sym(id.name.as_str());
                    let scope = Scope::new(compiler.lexical_scope.clone(), false);
                    scope.create_immutable_binding_with_sym(
                        sym,
                        sym.to_js_string(compiler.interner()),
                        strict,
                    );
                    scope.escape_all_bindings();
                    compiler.code_block_flags |= CodeBlockFlags::HAS_BINDING_IDENTIFIER;
                    let _ = compiler.push_scope(&scope);
                }
                compiler.ox_function_setup(cx, n, false);
                let body = n
                    .body
                    .as_ref()
                    .unwrap_or_else(|| cx.fail(n.span, "缺少函数体"));
                if !method && !async_ && !generator {
                    let mut seen = FxHashSet::default();
                    compiler.ox_this_properties(&body.statements, &mut seen);
                    compiler.expected_properties = seen.len().min(u16::MAX as usize) as u16;
                }
                compiler.push_source_position(cx.pos(body.span.start));
                compiler.ox_list(cx, &body.statements, false, false);
                compiler.pop_source_position();
            }
            AstKind::ArrowFunctionExpression(n) => {
                let body = n.body.as_function_body();
                compiler.ox_setup_frame(
                    cx,
                    n.scope_id.get(),
                    params,
                    body.map_or(&[], |block| block.statements.as_slice()),
                    true,
                    false,
                );
                compiler.push_source_position(cx.pos(n.body.span().start));
                if let Some(block) = body {
                    compiler.ox_list(cx, &block.statements, false, false);
                } else if let Some(expr) = n.get_expression() {
                    compiler.ox_stack(cx, expr);
                    compiler.r#return(true);
                } else {
                    cx.fail(n.span, "缺少箭头函数体");
                }
                compiler.pop_source_position();
            }
            _ => cx.fail(kind.span(), "无法编译该函数节点"),
        }
        let mut code = compiler.finish();
        // rest 的起始位置依赖形参槽总数，与第一个默认参数截断的 .length 不同。
        code.parameter_length = params.items.len() as u32 + u32::from(params.rest.is_some());
        HeapBox::new_in(code, heap)
    }

    pub(super) fn ox_function_setup(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::Function<'_>,
        force_scope: bool,
    ) {
        let body = node
            .body
            .as_ref()
            .unwrap_or_else(|| cx.fail(node.span, "缺少函数体"));
        self.ox_setup_frame(
            cx,
            node.scope_id.get(),
            &node.params,
            &body.statements,
            false,
            force_scope,
        );
    }

    fn ox_setup_frame(
        &mut self,
        cx: &Cx<'_, '_>,
        id: Option<ScopeId>,
        params: &o::FormalParameters<'_>,
        statements: &[o::Statement<'_>],
        arrow: bool,
        force_scope: bool,
    ) {
        self.length = length(params);
        let (scope, environment, init) = if let Some(layout) = cx.unit.frame.layout {
            (
                layout.scope(self, cx, arrow),
                layout.environment,
                scopes::FrameInit::default(),
            )
        } else {
            let id = id.expect("函数缺少作用域");
            let init = scopes::FrameInit::new(cx, id);
            (
                self.ox_frame_scope(cx, id, arrow, init),
                self.ox_needs_environment(cx, id),
                init,
            )
        };
        if force_scope || !scope.all_bindings_local() || environment {
            self.code_block_flags |= CodeBlockFlags::HAS_FUNCTION_SCOPE;
            let _ = self.push_scope(&scope);
        } else {
            scope.set_index(self.lexical_scope.scope_index());
            self.variable_scope = scope.clone();
            self.lexical_scope = scope.clone();
        }
        self.parameter_scope = scope;
        // 普通 async 函数的形参初始化异常要拒绝 Promise；异步生成器在启动后才捕获。
        if self.is_async() && !self.is_generator() {
            self.bytecode.emit_create_promise_capability();
            self.async_handler = Some(self.push_handler());
        }
        if init.arguments {
            self.ox_arguments_object(cx, params, init.mapped);
        }
        self.ox_parameters(cx, params);
        if self.is_generator() {
            if self.is_async() {
                self.bytecode.emit_async_generator();
            } else {
                self.bytecode.emit_generator();
            }
            self.bytecode.emit_pop();
        }
        if let Some(layout) = cx.unit.frame.layout {
            layout.init_vars(self, cx);
        } else {
            let id = id.expect("函数缺少作用域");
            // 默认值闭包只能看到形参环境，函数体的 var 在此之后才可见。
            if init.split {
                let body = self.ox_body_scope(cx, id);
                drop(self.push_declarative_scope(Some(&body)));
                self.variable_scope = body;
            }
            self.ox_init_frame_vars(cx, id, init);
        }
        self.ox_hoist(cx, statements, false);
        if self.is_async_generator() {
            self.async_handler = Some(self.push_handler());
        }
    }

    fn ox_arguments_object(
        &mut self,
        cx: &Cx<'_, '_>,
        params: &o::FormalParameters<'_>,
        mapped: bool,
    ) {
        let value = self.register_allocator.alloc();
        if self.strict() || !mapped {
            self.bytecode
                .emit_create_unmapped_arguments_object(value.variable());
        } else {
            // 仅旧 VM 的 mapped arguments 索引表需要名字元数据（含重复参数的顺序）。
            let mut names = Vec::with_capacity(params.items.len());
            for p in &params.items {
                let o::BindingPattern::BindingIdentifier(id) = &p.pattern else {
                    cx.fail(p.span, "非简单形参不能映射 arguments");
                };
                let ident = Identifier::new(self.ox_sym(id.name.as_str()), cx.span(id.span));
                names.push(FormalParameter::new(
                    Variable::from_identifier(ident, None),
                    false,
                ));
            }
            self.params = FormalParameterList::from_parameters(names);
            self.bytecode
                .emit_create_mapped_arguments_object(value.variable());
            self.emitted_mapped_arguments_object_opcode = true;
        }
        self.ox_bind(BindingOpcode::InitLexical, "arguments", &value);
        self.register_allocator.dealloc(value);
    }

    fn ox_parameters(&mut self, cx: &Cx<'_, '_>, params: &o::FormalParameters<'_>) {
        for (i, p) in params.items.iter().enumerate() {
            // 简单形参无需先写临时寄存器再 Move。重复形参复用同一槽，按源码顺序覆盖。
            // 默认值或解构仍须先求值，不能提前结束形参的暂时性死区。
            if p.initializer.is_none()
                && let o::BindingPattern::BindingIdentifier(id) = &p.pattern
            {
                let name = self.ox_name(id.name.as_str());
                let binding = self.lexical_scope.get_identifier_reference(name);
                let index = self.insert_binding(binding);
                if let BindingKind::Local(Some(reg)) = index {
                    self.bytecode
                        .emit_get_argument((i as u32).into(), reg.into());
                } else {
                    let value = self.register_allocator.alloc();
                    self.bytecode
                        .emit_get_argument((i as u32).into(), value.variable());
                    self.emit_binding_access(BindingAccessOpcode::PutLexicalValue, &index, &value);
                    self.register_allocator.dealloc(value);
                }
                continue;
            }
            let value = self.register_allocator.alloc();
            self.bytecode
                .emit_get_argument((i as u32).into(), value.variable());
            if let Some(init) = &p.initializer {
                let skip = self.jump_if_not_undefined(&value);
                let name = match &p.pattern {
                    o::BindingPattern::BindingIdentifier(id) => Some(self.ox_sym(id.name.as_str())),
                    _ => None,
                };
                self.ox_named(cx, init, name, &value);
                self.patch_jump(skip);
            }
            self.ox_binding(cx, &p.pattern, BindingOpcode::InitLexical, &value);
            self.register_allocator.dealloc(value);
        }
        if let Some(rest) = &params.rest {
            let value = self.register_allocator.alloc();
            self.bytecode.emit_rest_parameter_init(value.variable());
            self.ox_binding(cx, &rest.rest.argument, BindingOpcode::InitLexical, &value);
            self.register_allocator.dealloc(value);
        }
    }

    pub(super) fn ox_this_properties(
        &mut self,
        body: &[o::Statement<'_>],
        seen: &mut FxHashSet<Sym>,
    ) {
        for stmt in body {
            self.ox_this_statement(stmt, seen);
        }
    }

    fn ox_this_statement(&mut self, stmt: &o::Statement<'_>, seen: &mut FxHashSet<Sym>) {
        use o::Statement as S;
        match stmt {
            S::ExpressionStatement(s) => {
                if let o::Expression::AssignmentExpression(a) = &s.expression
                    && a.operator == oxc_syntax::operator::AssignmentOperator::Assign
                    && let o::AssignmentTarget::StaticMemberExpression(m) = &a.left
                    && matches!(m.object, o::Expression::ThisExpression(_))
                {
                    seen.insert(self.ox_sym(m.property.name.as_str()));
                }
            }
            S::BlockStatement(s) => self.ox_this_properties(&s.body, seen),
            S::IfStatement(s) => {
                self.ox_this_statement(&s.consequent, seen);
                if let Some(other) = &s.alternate {
                    self.ox_this_statement(other, seen);
                }
            }
            S::TryStatement(s) => {
                self.ox_this_properties(&s.block.body, seen);
                if let Some(catch) = &s.handler {
                    self.ox_this_properties(&catch.body.body, seen);
                }
                if let Some(finally) = &s.finalizer {
                    self.ox_this_properties(&finally.body, seen);
                }
            }
            S::SwitchStatement(s) => {
                for case in &s.cases {
                    self.ox_this_properties(&case.consequent, seen);
                }
            }
            S::ForStatement(s) => self.ox_this_statement(&s.body, seen),
            S::ForInStatement(s) => self.ox_this_statement(&s.body, seen),
            S::ForOfStatement(s) => self.ox_this_statement(&s.body, seen),
            S::WhileStatement(s) => self.ox_this_statement(&s.body, seen),
            S::DoWhileStatement(s) => self.ox_this_statement(&s.body, seen),
            S::LabeledStatement(s) => self.ox_this_statement(&s.body, seen),
            _ => {}
        }
    }
}
