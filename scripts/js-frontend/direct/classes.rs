use super::*;
use o::MethodDefinitionKind as Method;
use rustc_hash::FxHashSet;

#[derive(Clone)]
pub(super) struct Constructor {
    derived: bool,
    range: LinearSpan,
    expected_properties: u16,
}

impl Constructor {
    fn flags(&self) -> CodeBlockFlags {
        let mut flags =
            CodeBlockFlags::IS_CLASS_CONSTRUCTOR | CodeBlockFlags::HAS_PROTOTYPE_PROPERTY;
        flags.set(CodeBlockFlags::IS_DERIVED_CONSTRUCTOR, self.derived);
        flags
    }
}

fn parameter_length(function: &o::Function<'_>) -> u32 {
    function.params.items.len() as u32 + u32::from(function.params.rest.is_some())
}

enum ClassKey {
    Private(u32),
    Named(u32),
    Computed(Register),
}

struct StaticInit {
    function: u32,
    field: Option<ClassKey>,
    anonymous: bool,
}

impl ByteCompiler<'_> {
    pub(super) fn ox_class(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::Class<'_>,
        inferred: Option<Sym>,
        dst: &Register,
    ) {
        if !node.decorators.is_empty() {
            cx.fail(node.span, "暂不支持类装饰器");
        }
        let strict = self.strict();
        self.code_block_flags |= CodeBlockFlags::STRICT;
        let id = node.id.as_ref().map(|id| self.ox_sym(id.name.as_str()));
        let name = id
            .or(inferred)
            .unwrap_or(Sym::EMPTY_STRING)
            .to_js_string(self.interner());
        // 类内部的名字是独立的不可变绑定。推断出的显示名称不能遮蔽外部变量。
        let scope = id.map(|sym| {
            let scope = Scope::new(self.lexical_scope.clone(), false);
            scope.create_immutable_binding_with_sym(sym, name.clone(), true);
            scope.escape_all_bindings();
            scope
        });
        let outer = self.push_declarative_scope(scope.as_ref());
        let index = self.ox_class_constructor(cx, node, name.clone());
        let class = self.register_allocator.alloc();
        self.emit_get_function(&class, index);
        let parent = self.register_allocator.alloc();
        if let Some(base) = &node.heritage {
            self.ox_expr(cx, &base.expression, &parent);
            self.bytecode.emit_store_class_prototype(
                parent.variable(),
                class.variable(),
                parent.variable(),
            );
        } else {
            self.bytecode.emit_store_undefined(parent.variable());
        }
        let proto = self.register_allocator.alloc();
        self.bytecode.emit_set_class_prototype(
            proto.variable(),
            parent.variable(),
            class.variable(),
        );
        self.register_allocator.dealloc(parent);
        let mut names = ThinVec::new();
        for element in &node.body.body {
            if let Some(o::PropertyKey::PrivateIdentifier(id)) = element.property_key() {
                let private = self.ox_private(cx, id);
                names.push(self.get_or_insert_private_name(private));
            }
        }
        self.bytecode
            .emit_push_private_environment(class.variable(), names);
        let mut pending = Vec::new();
        for element in &node.body.body {
            match element {
                o::ClassElement::MethodDefinition(m) => {
                    if !m.decorators.is_empty() {
                        cx.fail(m.span, "暂不支持类方法装饰器");
                    }
                    if m.kind != Method::Constructor {
                        self.ox_class_method(cx, m, &class, &proto);
                    }
                }
                o::ClassElement::PropertyDefinition(field) => {
                    self.ox_class_field(cx, field, &class, &mut pending);
                }
                o::ClassElement::StaticBlock(block) => {
                    let id = block
                        .scope_id
                        .get()
                        .unwrap_or_else(|| cx.fail(block.span, "静态块缺少作用域"));
                    let mut child = self.ox_class_child(js_string!(), None);
                    let scope = child.ox_function_scope(cx, id, false);
                    child.code_block_flags |= CodeBlockFlags::HAS_FUNCTION_SCOPE;
                    let _ = child.push_scope(&scope);
                    child.ox_init_vars(cx, id);
                    child.ox_hoist(cx, &block.body, false);
                    child.ox_list(cx, &block.body, false, false);
                    let code = HeapBox::new_in(child.finish(), self.heap);
                    pending.push(StaticInit {
                        function: self.push_function_to_constants(code),
                        field: None,
                        anonymous: false,
                    });
                }
                _ => cx.fail(element.span(), "暂不支持自动访问器或 TypeScript 类成员"),
            }
        }
        // 计算键求值期间类名还处于暂时性死区。先安装方法，再按源码顺序执行静态初始化。
        if let Some(scope) = scope {
            let index = self.insert_binding(scope.get_identifier_reference(name));
            self.emit_binding_access(BindingAccessOpcode::PutLexicalValue, &index, &class);
        }
        self.register_allocator.dealloc(proto);
        for init in pending {
            self.ox_static_init(&class, init);
        }
        self.pop_declarative_scope(outer);
        self.bytecode.emit_pop_private_environment();
        self.bytecode.emit_move(dst.variable(), class.variable());
        self.register_allocator.dealloc(class);
        self.code_block_flags.set(CodeBlockFlags::STRICT, strict);
    }

    fn ox_class_child(&mut self, name: JsString, span: Option<LinearSpan>) -> ByteCompiler<'_> {
        let source = SpannedSourceText::new(self.spanned_source_text.source_text(), span);
        let mut child = ByteCompiler::new(
            name,
            true,
            self.json_parse,
            self.variable_scope.clone(),
            self.lexical_scope.clone(),
            false,
            false,
            self.interner,
            self.heap,
            self.in_with,
            source,
            self.source_path.clone(),
        );
        child.lazy_functions = self.lazy_functions;
        child
    }

    fn ox_class_constructor(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::Class<'_>,
        name: JsString,
    ) -> u32 {
        let mut ctor = None;
        let mut seen = FxHashSet::default();
        let mut computed = 0usize;
        for element in &node.body.body {
            match element {
                o::ClassElement::MethodDefinition(m) if m.kind == Method::Constructor => {
                    if ctor.replace(&*m.value).is_some() {
                        cx.fail(m.span, "重复的类构造器");
                    }
                }
                o::ClassElement::PropertyDefinition(f)
                    if !f.r#static && !f.key.is_private_identifier() =>
                {
                    if !f.computed
                        && let Some(key) = self.ox_static_key(&f.key)
                    {
                        seen.insert(key);
                    } else {
                        computed += 1;
                    }
                }
                _ => {}
            }
        }
        // 构造器在首次解析时有完整函数体。先合并显式字段与 this 赋值，只保存容量估值。
        if let Some(function) = ctor {
            let body = function
                .body
                .as_ref()
                .unwrap_or_else(|| cx.fail(function.span, "缺少构造器函数体"));
            self.ox_this_properties(&body.statements, &mut seen);
        }
        let constructor = Constructor {
            derived: node.heritage.is_some(),
            range: cx.range(node.span),
            expected_properties: seen.len().saturating_add(computed).min(u16::MAX as usize) as u16,
        };
        let code = if let Some(function) = ctor
            && self.lazy_functions
            && cx.unit.frame.ranges()
        {
            self.ox_defer_constructor(cx, function, constructor, name)
        } else {
            self.ox_class_child(name, Some(constructor.range))
                .ox_finish_constructor(cx, ctor, constructor)
        };
        let code = HeapBox::new_in(code, self.heap);
        self.push_function_to_constants(code)
    }

    fn ox_defer_constructor(
        &mut self,
        cx: &Cx<'_, '_>,
        function: &o::Function<'_>,
        constructor: Constructor,
        name: JsString,
    ) -> CodeBlock {
        use crate::vm::{LazyCode, source_info::SourceMap};
        let length = function
            .params
            .items
            .iter()
            .take_while(|p| p.initializer.is_none())
            .count() as u32;
        let mut code = CodeBlock::new(name.clone(), length, true);
        code.flags.set(code.flags.get() | constructor.flags());
        code.parameter_length = parameter_length(function);
        code.expected_properties = constructor.expected_properties;
        let source = self.source_text();
        // toString 使用整个类的源码范围，重解只需要构造器的参数和函数体。
        code.source_info = SourceInfo::new(
            SourceMap::empty(self.source_path.clone()),
            name.clone(),
            SpannedSourceText::new(source.clone(), Some(constructor.range)),
        );
        code.lazy = Some(Box::new(LazyCode::direct(Deferred {
            body: preparse::Body::capture(cx, function.node_id.get(), function.span, true),
            constructor: Some(Box::new(constructor)),
            name,
            method: true,
            strict: true,
            variable: self.variable_scope.clone(),
            lexical: self.lexical_scope.clone(),
            source,
            path: self.source_path.clone(),
            interner: self.interner.id(),
        })));
        metric(4, 1);
        code
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn ox_compile_constructor(
        cx: &Cx<'_, '_>,
        node: NodeId,
        constructor: Constructor,
        name: JsString,
        variable: Scope,
        lexical: Scope,
        source: SourceText,
        path: SourcePath,
        lazy_nested: bool,
        interner: &mut Interner,
        heap: &mut boa_heap::Heap,
    ) -> HeapBox<CodeBlock> {
        let kind = cx.semantic.nodes().kind(node);
        let AstKind::Function(function) = kind else {
            cx.fail(kind.span(), "延迟构造器节点并非函数");
        };
        if cx.unit.frame.is_summary(kind) {
            cx.fail(function.span, "不能对构造器摘要生成字节码");
        }
        let text = SpannedSourceText::new(source, Some(constructor.range));
        let mut compiler = ByteCompiler::new(
            name,
            true,
            false,
            variable,
            lexical,
            false,
            false,
            interner,
            heap,
            cx.unit.frame.in_with,
            text,
            path,
        );
        compiler.lazy_functions = lazy_nested;
        let code = compiler.ox_finish_constructor(cx, Some(function), constructor);
        HeapBox::new_in(code, heap)
    }

    fn ox_finish_constructor(
        mut self,
        cx: &Cx<'_, '_>,
        ctor: Option<&o::Function<'_>>,
        constructor: Constructor,
    ) -> CodeBlock {
        self.code_block_flags |= constructor.flags();
        self.expected_properties = constructor.expected_properties;
        if let Some(function) = ctor {
            self.ox_function_setup(cx, function, constructor.derived);
            let body = function
                .body
                .as_ref()
                .unwrap_or_else(|| cx.fail(function.span, "缺少构造器函数体"));
            self.ox_list(cx, &body.statements, false, false);
        } else {
            let scope = Scope::new(self.lexical_scope.clone(), true);
            if constructor.derived {
                self.code_block_flags |= CodeBlockFlags::HAS_FUNCTION_SCOPE;
                let _ = self.push_scope(&scope);
            } else {
                self.variable_scope = scope.clone();
                self.lexical_scope = scope;
            }
        }
        let value = self.register_allocator.alloc();
        if constructor.derived && ctor.is_none() {
            self.bytecode.emit_super_call_derived();
            self.pop_into_register(&value);
            self.bytecode.emit_bind_this_value(value.variable());
        } else {
            self.bytecode.emit_store_undefined(value.variable());
        }
        self.bytecode.emit_set_accumulator(value.variable());
        self.register_allocator.dealloc(value);
        let mut code = self.finish();
        if let Some(function) = ctor {
            code.parameter_length = parameter_length(function);
        }
        code
    }

    fn ox_class_key(
        &mut self,
        cx: &Cx<'_, '_>,
        key: &o::PropertyKey<'_>,
        computed: bool,
        instance: bool,
    ) -> (ClassKey, Option<Sym>) {
        if let o::PropertyKey::PrivateIdentifier(id) = key {
            let private = self.ox_private(cx, id);
            let index = self.get_or_insert_private_name(private);
            return (
                ClassKey::Private(index),
                Some(self.ox_sym(&format!("#{}", id.name.as_str()))),
            );
        }
        if !computed && let Some(sym) = self.ox_static_key(key) {
            if instance {
                let register = self.register_allocator.alloc();
                self.emit_store_literal(
                    Literal::String(sym.to_js_string(self.interner())),
                    &register,
                );
                return (ClassKey::Computed(register), Some(sym));
            }
            return (ClassKey::Named(self.get_or_insert_name(sym)), Some(sym));
        }
        let register = self.register_allocator.alloc();
        self.ox_key(cx, key, computed, &register);
        (ClassKey::Computed(register), None)
    }

    fn ox_class_method(
        &mut self,
        cx: &Cx<'_, '_>,
        m: &o::MethodDefinition<'_>,
        class: &Register,
        proto: &Register,
    ) {
        let (key, inferred) = self.ox_class_key(cx, &m.key, m.computed, false);
        let index = self.ox_function(cx, &m.value, inferred, true);
        let function = self.register_allocator.alloc();
        self.emit_get_function(&function, index);
        let fun = function.variable();
        let target = if m.r#static { class } else { proto }.variable();
        let kind = (m.r#static, m.kind);
        match key {
            ClassKey::Named(index) => match kind {
                (true, Method::Get) => {
                    self.bytecode
                        .emit_define_class_static_getter_by_name(fun, target, index.into())
                }
                (true, Method::Set) => {
                    self.bytecode
                        .emit_define_class_static_setter_by_name(fun, target, index.into())
                }
                (true, _) => {
                    self.bytecode
                        .emit_define_class_static_method_by_name(fun, target, index.into())
                }
                (false, Method::Get) => {
                    self.bytecode
                        .emit_define_class_getter_by_name(fun, target, index.into())
                }
                (false, Method::Set) => {
                    self.bytecode
                        .emit_define_class_setter_by_name(fun, target, index.into())
                }
                (false, _) => {
                    self.bytecode
                        .emit_define_class_method_by_name(fun, target, index.into())
                }
            },
            ClassKey::Private(index) => match kind {
                (true, Method::Get) => {
                    self.bytecode
                        .emit_set_private_getter(class.variable(), fun, index.into())
                }
                (true, Method::Set) => {
                    self.bytecode
                        .emit_set_private_setter(class.variable(), fun, index.into())
                }
                (true, _) => {
                    self.bytecode
                        .emit_set_private_method(class.variable(), fun, index.into())
                }
                (false, Method::Get) => self.bytecode.emit_push_class_private_getter(
                    class.variable(),
                    fun,
                    index.into(),
                ),
                (false, Method::Set) => self.bytecode.emit_push_class_private_setter(
                    class.variable(),
                    fun,
                    index.into(),
                ),
                (false, _) => self.bytecode.emit_push_class_private_method(
                    class.variable(),
                    proto.variable(),
                    fun,
                    index.into(),
                ),
            },
            ClassKey::Computed(key) => {
                match kind {
                    (true, Method::Get) => self.bytecode.emit_define_class_static_getter_by_value(
                        fun,
                        key.variable(),
                        target,
                    ),
                    (true, Method::Set) => self.bytecode.emit_define_class_static_setter_by_value(
                        fun,
                        key.variable(),
                        target,
                    ),
                    (true, _) => self.bytecode.emit_define_class_static_method_by_value(
                        fun,
                        key.variable(),
                        target,
                    ),
                    (false, Method::Get) => {
                        self.bytecode
                            .emit_define_class_getter_by_value(fun, key.variable(), target)
                    }
                    (false, Method::Set) => {
                        self.bytecode
                            .emit_define_class_setter_by_value(fun, key.variable(), target)
                    }
                    (false, _) => {
                        self.bytecode
                            .emit_define_class_method_by_value(fun, key.variable(), target)
                    }
                }
                self.register_allocator.dealloc(key);
            }
        }
        self.register_allocator.dealloc(function);
    }

    fn ox_class_field(
        &mut self,
        cx: &Cx<'_, '_>,
        field: &o::PropertyDefinition<'_>,
        class: &Register,
        pending: &mut Vec<StaticInit>,
    ) {
        if !field.decorators.is_empty() {
            cx.fail(field.span, "暂不支持类字段装饰器");
        }
        let (key, inferred) = self.ox_class_key(cx, &field.key, field.computed, !field.r#static);
        // 初始化器在独立函数环境执行。实例字段的计算键在定义类时求值，字段值在构造时求值。
        let mut child = self.ox_class_child(js_string!(), None);
        child.code_block_flags |=
            CodeBlockFlags::HAS_FUNCTION_SCOPE | CodeBlockFlags::IN_CLASS_FIELD_INITIALIZER;
        let _ = child.push_scope(&Scope::new(child.lexical_scope.clone(), true));
        let value = child.register_allocator.alloc();
        let anonymous = if let Some(expr) = &field.value {
            child.ox_named(cx, expr, inferred, &value);
            inferred.is_none() && expr.is_anonymous_function_definition()
        } else {
            child.bytecode.emit_store_undefined(value.variable());
            false
        };
        child.bytecode.emit_set_accumulator(value.variable());
        child.register_allocator.dealloc(value);
        let code = HeapBox::new_in(child.finish(), self.heap);
        let function = self.push_function_to_constants(code);
        if field.r#static {
            pending.push(StaticInit {
                function,
                field: Some(key),
                anonymous,
            });
            return;
        }
        let init = self.register_allocator.alloc();
        self.emit_get_function(&init, function);
        match key {
            ClassKey::Private(index) => self.bytecode.emit_push_class_field_private(
                class.variable(),
                init.variable(),
                index.into(),
            ),
            ClassKey::Computed(key) => {
                self.bytecode.emit_push_class_field(
                    class.variable(),
                    key.variable(),
                    init.variable(),
                    anonymous.into(),
                );
                self.register_allocator.dealloc(key);
            }
            ClassKey::Named(_) => cx.fail(field.span, "实例字段键缺少寄存器"),
        }
        self.register_allocator.dealloc(init);
    }

    fn ox_static_init(&mut self, class: &Register, init: StaticInit) {
        let function = self.register_allocator.alloc();
        self.emit_get_function(&function, init.function);
        self.bytecode
            .emit_set_home_object(function.variable(), class.variable());
        self.push_from_register(class);
        self.push_from_register(&function);
        self.register_allocator.dealloc(function);
        self.bytecode.emit_call(0u32.into());
        let Some(field) = init.field else {
            self.bytecode.emit_pop();
            return;
        };
        let value = self.register_allocator.alloc();
        self.pop_into_register(&value);
        match field {
            ClassKey::Private(index) => self.bytecode.emit_define_private_field(
                class.variable(),
                value.variable(),
                index.into(),
            ),
            ClassKey::Named(index) => self.bytecode.emit_define_own_property_by_name(
                class.variable(),
                value.variable(),
                index.into(),
            ),
            ClassKey::Computed(key) => {
                if init.anonymous {
                    self.bytecode.emit_set_function_name(
                        value.variable(),
                        key.variable(),
                        0u32.into(),
                    );
                }
                self.bytecode.emit_define_own_property_by_value(
                    value.variable(),
                    key.variable(),
                    class.variable(),
                );
                self.register_allocator.dealloc(key);
            }
        }
        self.register_allocator.dealloc(value);
    }
}
