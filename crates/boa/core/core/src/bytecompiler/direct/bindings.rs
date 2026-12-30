use super::*;

enum Key {
    Name(Sym),
    Computed(Register),
}

impl ByteCompiler<'_> {
    pub(super) fn ox_variables(&mut self, cx: &Cx<'_, '_>, decl: &o::VariableDeclaration<'_>) {
        use o::VariableDeclarationKind as Kind;
        let op = match decl.kind {
            Kind::Var => BindingOpcode::InitVar,
            Kind::Let | Kind::Const => BindingOpcode::InitLexical,
            Kind::Using | Kind::AwaitUsing => cx.fail(decl.span, "resource disposal not supported"),
        };
        for var in &decl.declarations {
            let o::BindingPattern::BindingIdentifier(id) = &var.id else {
                let Some(init) = &var.init else {
                    cx.fail(var.span, "missing destructuring initializer");
                };
                let value = self.register_allocator.alloc();
                self.ox_expr(cx, init, &value);
                self.ox_binding(cx, &var.id, op, &value);
                self.register_allocator.dealloc(value);
                continue;
            };

            let sym = self.ox_sym(id.name.as_str());
            let js_name = sym.to_js_string(self.interner());
            if decl.kind == Kind::Var {
                let value = self.register_allocator.alloc();
                if let Some(init) = &var.init {
                    let binding = self.lexical_scope.get_identifier_reference(js_name);
                    let index = self.insert_binding(binding);
                    self.emit_binding_access(BindingAccessOpcode::GetLocator, &index, &value);
                    self.ox_named(cx, init, Some(sym), &value);
                    self.emit_binding_access(BindingAccessOpcode::SetNameByLocator, &index, &value);
                } else {
                    self.emit_binding(BindingOpcode::Var, js_name, &value);
                }
                self.register_allocator.dealloc(value);
                continue;
            }

            // 初始化期间仍处于暂时性死区。常量直接写入最终缓存寄存器，初始化后才发布。
            let binding = self.lexical_scope.get_identifier_reference(js_name);
            let value = if binding.local() || decl.kind == Kind::Const {
                self.register_allocator.alloc_persistent()
            } else {
                self.register_allocator.alloc()
            };
            if let Some(init) = &var.init {
                self.ox_named(cx, init, Some(sym), &value);
            } else if decl.kind == Kind::Let {
                self.bytecode.emit_store_undefined(value.variable());
            } else {
                cx.fail(var.span, "missing const initializer");
            }
            if binding.local() {
                self.local_binding_registers.insert(binding, value.index());
            } else {
                let locator = (decl.kind == Kind::Const).then(|| binding.locator());
                let index = self.insert_binding(binding);
                self.emit_binding_access(BindingAccessOpcode::PutLexicalValue, &index, &value);
                if let Some(locator) = locator {
                    self.const_binding_cache.insert(locator, value.index());
                } else {
                    self.register_allocator.dealloc(value);
                }
            }
        }
    }

    fn ox_default_value(
        &mut self,
        cx: &Cx<'_, '_>,
        init: &o::Expression<'_>,
        name: Option<&str>,
        value: &Register,
    ) {
        let skip = self.jump_if_not_undefined(value);
        let inferred = name.map(|s| self.ox_sym(s));
        self.ox_named(cx, init, inferred, value);
        self.patch_jump(skip);
    }

    pub(super) fn ox_binding(
        &mut self,
        cx: &Cx<'_, '_>,
        pattern: &o::BindingPattern<'_>,
        op: BindingOpcode,
        value: &Register,
    ) {
        use o::BindingPattern as P;
        match pattern {
            P::BindingIdentifier(id) => self.ox_bind(op, id.name.as_str(), value),
            P::AssignmentPattern(p) => {
                let name = match &p.left {
                    P::BindingIdentifier(id) => Some(id.name.as_str()),
                    _ => None,
                };
                self.ox_default_value(cx, &p.right, name, value);
                self.ox_binding(cx, &p.left, op, value);
            }
            P::ArrayPattern(p) => self.ox_with_iterator(value, |compiler| {
                for item in &p.elements {
                    if let Some(item) = item {
                        let dst = compiler.register_allocator.alloc();
                        compiler.ox_next_element(&dst);
                        compiler.ox_binding(cx, item, op, &dst);
                        compiler.register_allocator.dealloc(dst);
                    } else {
                        compiler.bytecode.emit_iterator_next();
                    }
                }
                if let Some(rest) = &p.rest {
                    let dst = compiler.register_allocator.alloc();
                    compiler.bytecode.emit_iterator_to_array(dst.variable());
                    compiler.ox_binding(cx, &rest.argument, op, &dst);
                    compiler.register_allocator.dealloc(dst);
                }
            }),
            P::ObjectPattern(p) => {
                self.bytecode
                    .emit_value_not_null_or_undefined(value.variable());
                let mut excluded = Vec::new();
                for item in &p.properties {
                    let key = self.ox_pattern_key(cx, &item.key, item.computed);
                    let dst = self.register_allocator.alloc();
                    self.ox_extract_property(value, key, &dst, p.rest.is_some(), &mut excluded);
                    self.ox_binding(cx, &item.value, op, &dst);
                    self.register_allocator.dealloc(dst);
                }
                if let Some(rest) = &p.rest {
                    let dst = self.register_allocator.alloc();
                    self.ox_object_rest(value, excluded, &dst);
                    self.ox_binding(cx, &rest.argument, op, &dst);
                    self.register_allocator.dealloc(dst);
                }
            }
        }
    }

    fn ox_pattern_key(&mut self, cx: &Cx<'_, '_>, key: &o::PropertyKey<'_>, computed: bool) -> Key {
        if !computed && let o::PropertyKey::StaticIdentifier(id) = key {
            return Key::Name(self.ox_sym(id.name.as_str()));
        }
        let reg = self.register_allocator.alloc();
        self.ox_key(cx, key, computed, &reg);
        Key::Computed(reg)
    }

    fn ox_extract_property(
        &mut self,
        object: &Register,
        key: Key,
        dst: &Register,
        rest: bool,
        excluded: &mut Vec<Register>,
    ) {
        match key {
            Key::Name(sym) => {
                self.emit_get_property_by_name(dst, None, object, sym);
                if rest {
                    let reg = self.register_allocator.alloc();
                    self.emit_store_literal(
                        Literal::String(sym.to_js_string(self.interner())),
                        &reg,
                    );
                    excluded.push(reg);
                }
            }
            Key::Computed(reg) => {
                // ox_key 已做 ToPropertyKey，复制剩余属性时复用同一字符串或 Symbol。
                self.emit_get_property_by_value(dst, &reg, object, object);
                if rest {
                    excluded.push(reg);
                } else {
                    self.register_allocator.dealloc(reg);
                }
            }
        }
    }

    fn ox_object_rest(&mut self, object: &Register, excluded: Vec<Register>, dst: &Register) {
        self.bytecode.emit_store_empty_object(dst.variable());
        let keys = excluded.iter().map(|reg| reg.variable()).collect();
        self.bytecode
            .emit_copy_data_properties(dst.variable(), object.variable(), keys);
        for reg in excluded {
            self.register_allocator.dealloc(reg);
        }
    }

    fn ox_next_element(&mut self, dst: &Register) {
        self.bytecode.emit_iterator_next();
        self.bytecode.emit_iterator_done(dst.variable());
        self.if_else(
            dst,
            |c| c.bytecode.emit_store_undefined(dst.variable()),
            |c| c.bytecode.emit_iterator_value(dst.variable()),
        );
    }

    fn ox_with_iterator(&mut self, value: &Register, body: impl FnOnce(&mut Self)) {
        self.bytecode
            .emit_value_not_null_or_undefined(value.variable());
        self.bytecode.emit_get_iterator(value.variable());
        let handler = self.push_handler();
        body(self);
        let success = self.jump();
        self.patch_handler(handler);

        // 解构中途抛错也要关闭迭代器，关闭时的新异常不能覆盖原异常。
        let has_exception = self.register_allocator.alloc();
        let exception = self.register_allocator.alloc();
        self.bytecode
            .emit_maybe_exception(has_exception.variable(), exception.variable());
        let close_handler = self.push_handler();
        self.iterator_close(false);
        self.patch_handler(close_handler);
        let rethrow = self.jump_if_false(&has_exception);
        self.register_allocator.dealloc(has_exception);
        self.bytecode.emit_throw(exception.variable());
        self.register_allocator.dealloc(exception);
        self.patch_jump(rethrow);
        self.bytecode.emit_re_throw();
        self.patch_jump(success);
        self.iterator_close(false);
    }

    fn ox_assign_part(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::AssignmentTarget<'_>,
        init: Option<&o::Expression<'_>>,
        read: impl FnOnce(&mut Self, &Register),
    ) {
        // 简单目标要在读取属性或迭代前定位。嵌套模式则在取值后继续解构。
        if let Some(simple) = target.as_simple_assignment_target() {
            self.ox_store_with(cx, simple, |c, dst| {
                read(c, dst);
                if let Some(expr) = init {
                    let name = match simple {
                        o::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                            Some(id.name.as_str())
                        }
                        _ => None,
                    };
                    c.ox_default_value(cx, expr, name, dst);
                }
            });
        } else {
            let dst = self.register_allocator.alloc();
            read(self, &dst);
            if let Some(expr) = init {
                self.ox_default_value(cx, expr, None, &dst);
            }
            self.ox_store(cx, target, &dst);
            self.register_allocator.dealloc(dst);
        }
    }

    fn ox_assign_element(
        &mut self,
        cx: &Cx<'_, '_>,
        item: &o::AssignmentTargetMaybeDefault<'_>,
        read: impl FnOnce(&mut Self, &Register),
    ) {
        if let o::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(p) = item {
            self.ox_assign_part(cx, &p.binding, Some(&p.init), read);
        } else if let Some(target) = item.as_assignment_target() {
            self.ox_assign_part(cx, target, None, read);
        } else {
            cx.fail(item.span(), "invalid assignment element");
        }
    }

    pub(super) fn ox_destructure_assign(
        &mut self,
        cx: &Cx<'_, '_>,
        target: &o::AssignmentTarget<'_>,
        value: &Register,
    ) {
        match target {
            o::AssignmentTarget::ArrayAssignmentTarget(p) => self.ox_with_iterator(value, |c| {
                for item in &p.elements {
                    if let Some(item) = item {
                        c.ox_assign_element(cx, item, Self::ox_next_element);
                    } else {
                        c.bytecode.emit_iterator_next();
                    }
                }
                if let Some(rest) = &p.rest {
                    c.ox_assign_part(cx, &rest.target, None, |c, dst| {
                        c.bytecode.emit_iterator_to_array(dst.variable());
                    });
                }
            }),
            o::AssignmentTarget::ObjectAssignmentTarget(p) => {
                use o::AssignmentTargetProperty::*;
                self.bytecode
                    .emit_value_not_null_or_undefined(value.variable());
                let mut excluded = Vec::new();
                for item in &p.properties {
                    match item {
                        AssignmentTargetPropertyIdentifier(prop) => {
                            let name = prop.binding.name.as_str();
                            let sym = self.ox_sym(name);
                            let js_name = self.ox_name(name);
                            let dst = self.register_allocator.alloc();
                            let index =
                                self.lexical_scope
                                    .set_mutable_binding(js_name)
                                    .map(|binding| {
                                        let index = self.insert_binding(binding);
                                        self.emit_binding_access(
                                            BindingAccessOpcode::GetLocator,
                                            &index,
                                            &dst,
                                        );
                                        index
                                    });
                            self.ox_extract_property(
                                value,
                                Key::Name(sym),
                                &dst,
                                p.rest.is_some(),
                                &mut excluded,
                            );
                            if let Some(init) = &prop.init {
                                self.ox_default_value(cx, init, Some(name), &dst);
                            }
                            if let Ok(index) = index {
                                self.emit_binding_access(
                                    BindingAccessOpcode::SetNameByLocator,
                                    &index,
                                    &dst,
                                );
                            } else {
                                // 只读目标也先执行 getter 与默认值，再按绑定种类抛错或忽略。
                                self.ox_bind(BindingOpcode::SetName, name, &dst);
                            }
                            self.register_allocator.dealloc(dst);
                        }
                        AssignmentTargetPropertyProperty(prop) => {
                            let key = self.ox_pattern_key(cx, &prop.name, prop.computed);
                            self.ox_assign_element(cx, &prop.binding, |c, dst| {
                                c.ox_extract_property(
                                    value,
                                    key,
                                    dst,
                                    p.rest.is_some(),
                                    &mut excluded,
                                );
                            });
                        }
                    }
                }
                if let Some(rest) = &p.rest {
                    self.ox_assign_part(cx, &rest.target, None, |c, dst| {
                        c.ox_object_rest(value, excluded, dst);
                    });
                }
            }
            _ => cx.fail(
                target.span(),
                "expected an array or object assignment pattern",
            ),
        }
    }
}
