use super::*;
use o::MemberExpression as Member;

#[derive(Clone, Copy)]
enum Link<'s, 'a> {
    Member(&'s Member<'a>),
    Call(&'s o::CallExpression<'a>),
}

impl ByteCompiler<'_> {
    pub(super) fn ox_member(&mut self, cx: &Cx<'_, '_>, m: &Member<'_>, dst: &Register) {
        let this = self.register_allocator.alloc();
        self.ox_member_this(cx, m, &this, dst);
        self.register_allocator.dealloc(this);
    }

    pub(super) fn ox_member_this(
        &mut self,
        cx: &Cx<'_, '_>,
        m: &Member<'_>,
        this: &Register,
        dst: &Register,
    ) {
        if matches!(m.object(), o::Expression::Super(_)) {
            let object = self.register_allocator.alloc();
            self.super_(this, &object);
            self.ox_get_field(cx, m, &object, Some(this), dst);
            self.register_allocator.dealloc(object);
        } else {
            self.ox_expr(cx, m.object(), this);
            self.ox_get_field(cx, m, this, None, dst);
        }
    }

    fn ox_get_field(
        &mut self,
        cx: &Cx<'_, '_>,
        m: &Member<'_>,
        object: &Register,
        receiver: Option<&Register>,
        dst: &Register,
    ) {
        match m {
            Member::StaticMemberExpression(v) => {
                let mut compiler = self.position_guard(cx.span(v.property.span));
                let name = compiler.ox_sym(v.property.name.as_str());
                compiler.emit_get_property_by_name(dst, receiver, object, name);
            }
            Member::ComputedMemberExpression(v) => {
                let mut compiler = self.position_guard(cx.span(v.expression.span()));
                let key = compiler.register_allocator.alloc();
                compiler.ox_expr(cx, &v.expression, &key);
                compiler.emit_get_property_by_value(dst, &key, receiver.unwrap_or(object), object);
                compiler.register_allocator.dealloc(key);
            }
            Member::PrivateFieldExpression(v) => {
                let mut compiler = self.position_guard(cx.span(v.field.span));
                let name = compiler.ox_private(cx, &v.field);
                let index = compiler.get_or_insert_private_name(name);
                compiler.bytecode.emit_get_private_field(
                    dst.variable(),
                    object.variable(),
                    index.into(),
                );
            }
        }
    }

    pub(super) fn ox_delete(&mut self, cx: &Cx<'_, '_>, expr: &o::Expression<'_>, dst: &Register) {
        let expr = expr.without_parentheses();
        match expr {
            o::Expression::Identifier(id) => {
                let name = self.ox_name(id.name.as_str());
                let binding = self.lexical_scope.get_identifier_reference(name);
                let index = self.get_binding(&binding);
                self.emit_binding_access(BindingAccessOpcode::DeleteName, &index, dst);
            }
            o::Expression::ChainExpression(chain) => self.ox_chain_value(cx, chain, dst, true),
            _ => {
                let Some(m) = expr.as_member_expression() else {
                    self.ox_expr(cx, expr, dst);
                    self.bytecode.emit_store_true(dst.variable());
                    return;
                };
                if matches!(m.object(), o::Expression::Super(_)) {
                    self.bytecode.emit_this(dst.variable());
                    if let Member::ComputedMemberExpression(v) = m {
                        self.ox_expr(cx, &v.expression, dst);
                    }
                    self.bytecode.emit_delete_super_throw();
                } else {
                    self.ox_expr(cx, m.object(), dst);
                    self.ox_delete_field(cx, m, dst);
                }
            }
        }
    }

    fn ox_delete_field(&mut self, cx: &Cx<'_, '_>, m: &Member<'_>, dst: &Register) {
        match m {
            Member::StaticMemberExpression(v) => {
                let name = self.ox_sym(v.property.name.as_str());
                let index = self.get_or_insert_name(name);
                self.bytecode
                    .emit_delete_property_by_name(dst.variable(), index.into());
            }
            Member::ComputedMemberExpression(v) => {
                let key = self.register_allocator.alloc();
                self.ox_expr(cx, &v.expression, &key);
                self.bytecode
                    .emit_delete_property_by_value(dst.variable(), key.variable());
                self.register_allocator.dealloc(key);
            }
            Member::PrivateFieldExpression(v) => cx.fail(v.span, "不能删除私有字段"),
        }
    }

    pub(super) fn ox_chain(
        &mut self,
        cx: &Cx<'_, '_>,
        chain: &o::ChainExpression<'_>,
        dst: &Register,
    ) {
        self.ox_chain_value(cx, chain, dst, false);
    }

    fn ox_chain_value(
        &mut self,
        cx: &Cx<'_, '_>,
        chain: &o::ChainExpression<'_>,
        dst: &Register,
        delete: bool,
    ) {
        let this = self.register_allocator.alloc();
        self.ox_emit_chain(cx, chain, &this, dst, delete);
        self.register_allocator.dealloc(this);
    }

    pub(super) fn ox_chain_this(
        &mut self,
        cx: &Cx<'_, '_>,
        chain: &o::ChainExpression<'_>,
        this: &Register,
        dst: &Register,
    ) {
        self.ox_emit_chain(cx, chain, this, dst, false);
    }

    fn ox_emit_chain(
        &mut self,
        cx: &Cx<'_, '_>,
        chain: &o::ChainExpression<'_>,
        this: &Register,
        dst: &Register,
        delete: bool,
    ) {
        let mut link = match &chain.expression {
            o::ChainElement::CallExpression(c) => Link::Call(c),
            o::ChainElement::TSNonNullExpression(t) => {
                cx.fail(t.span, "不支持 TypeScript 非空断言")
            }
            other => Link::Member(other.to_member_expression()),
        };
        // 由外向内找到最早的 ?.，它之前的调用仍按普通表达式处理（如直接 eval）。
        let mut links = Vec::new();
        let mut base = None;
        loop {
            let (object, optional) = match link {
                Link::Member(m) => (m.object(), m.optional()),
                Link::Call(c) => (&c.callee, c.optional),
            };
            links.push((link, optional));
            if optional {
                base = Some((object, links.len()));
            }
            link = match object {
                o::Expression::CallExpression(c) => Link::Call(c),
                _ => match object.as_member_expression() {
                    Some(m) => Link::Member(m),
                    None => break,
                },
            };
        }
        let Some((object, count)) = base else {
            cx.fail(chain.span, "可选链缺少可选操作")
        };
        // 括号隔开短路范围，但 (obj?.method)?.() 仍需传递原接收者。
        let object = object.without_parentheses();
        if let Some(m) = object.as_member_expression() {
            self.ox_member_this(cx, m, this, dst);
        } else if let o::Expression::ChainExpression(inner) = object {
            self.ox_chain_this(cx, inner, this, dst);
        } else {
            self.bytecode.emit_store_undefined(this.variable());
            self.ox_expr(cx, object, dst);
        }

        let mut jumps = Vec::new();
        for (index, &(link, optional)) in links[..count].iter().enumerate().rev() {
            if optional {
                jumps.push(self.jump_if_null_or_undefined(dst));
            }
            let deleting = delete && index == 0;
            match link {
                Link::Member(m) if deleting => self.ox_delete_field(cx, m, dst),
                Link::Member(m) => {
                    self.bytecode.emit_move(this.variable(), dst.variable());
                    self.ox_get_field(cx, m, this, None, dst);
                }
                Link::Call(c) => {
                    self.ox_call_ready(cx, this, dst, &c.arguments, dst);
                    // 连续调用 f?.()() 时，第二次调用没有接收者。
                    self.bytecode.emit_store_undefined(this.variable());
                    if deleting {
                        self.bytecode.emit_store_true(dst.variable());
                    }
                }
            }
        }
        let done = self.jump();
        for label in jumps {
            self.patch_jump(label);
        }
        if delete {
            self.bytecode.emit_store_true(dst.variable());
        } else {
            self.bytecode.emit_store_undefined(dst.variable());
        }
        self.patch_jump(done);
    }
}
