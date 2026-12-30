use super::*;
use crate::{property::PropertyKey, vm::ArrayLiteralElement as Element};
use arrayvec::ArrayVec;
use oxc_syntax::operator::UnaryOperator;
use rustc_hash::FxHashSet;

fn number_element(n: f64) -> Element {
    let i = n as i32;
    // 按位比较，避免将 -0 存成整数 0。
    if f64::from(i).to_bits() == n.to_bits() {
        Element::Int32(i)
    } else {
        Element::Float64(n)
    }
}

impl ByteCompiler<'_> {
    pub(super) fn ox_static_key(&mut self, key: &o::PropertyKey<'_>) -> Option<Sym> {
        match key {
            o::PropertyKey::StaticIdentifier(id) => Some(self.ox_sym(&id.name)),
            o::PropertyKey::StringLiteral(s) if s.lone_surrogates => {
                let value = self.ox_string(&s.value, true);
                Some(self.interner.get_or_intern(value.to_vec().as_slice()))
            }
            o::PropertyKey::StringLiteral(s) => Some(self.ox_sym(&s.value)),
            _ => None,
        }
    }

    pub(super) fn ox_key(
        &mut self,
        cx: &Cx<'_, '_>,
        key: &o::PropertyKey<'_>,
        computed: bool,
        dst: &Register,
    ) {
        if !computed && let Some(name) = self.ox_static_key(key) {
            self.emit_store_literal(Literal::String(name.to_js_string(self.interner())), dst);
            return;
        }
        let expr = key
            .as_expression()
            .unwrap_or_else(|| cx.fail(key.span(), "属性名缺少表达式"));
        self.ox_expr(cx, expr, dst);
        self.bytecode
            .emit_to_property_key(dst.variable(), dst.variable());
    }

    fn ox_fast_object(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::ObjectExpression<'_>,
        dst: &Register,
    ) -> bool {
        let len = node.properties.len();
        if !(1..=64).contains(&len) {
            return false;
        }
        let mut seen = FxHashSet::default();
        let mut keys = Vec::with_capacity(len);
        let mut fields = Vec::with_capacity(len);
        for prop in &node.properties {
            let o::ObjectPropertyKind::ObjectProperty(p) = prop else {
                return false;
            };
            if p.computed || p.method || p.kind != o::PropertyKind::Init {
                return false;
            }
            let Some(name) = self.ox_static_key(&p.key) else {
                return false;
            };
            if name == Sym::__PROTO__ && !p.shorthand && !self.json_parse {
                return false;
            }
            // 小对象直接在已有字段里查重，避免额外分配哈希表。
            let duplicate = if len <= 8 {
                fields.iter().any(|&(previous, _)| previous == name)
            } else {
                !seen.insert(name)
            };
            if duplicate {
                return false;
            }
            let PropertyKey::String(key) = PropertyKey::from(name.to_js_string(self.interner()))
            else {
                return false;
            };
            keys.push(key);
            fields.push((name, &p.value));
        }
        let site = self.object_literals.len() as u32;
        self.object_literals
            .push(ObjectLiteralSite::new(keys.into_boxed_slice()));
        // 小对象先求值，避免分配和槽初始化之间出现调用或二次分配。
        let mut pending = ArrayVec::<Register, 16>::new();
        let pre_eval = len <= pending.capacity();
        if !pre_eval {
            self.bytecode
                .emit_store_object_literal(dst.variable(), site.into());
        }
        for (slot, (name, expr)) in fields.into_iter().enumerate() {
            let value = self.register_allocator.alloc();
            self.ox_named(cx, expr, Some(name), &value);
            if pre_eval {
                pending.push(value);
            } else {
                self.bytecode.emit_init_in_object_slot(
                    dst.variable(),
                    value.variable(),
                    (slot as u32).into(),
                );
                self.register_allocator.dealloc(value);
            }
        }
        if pre_eval {
            self.bytecode
                .emit_store_object_literal(dst.variable(), site.into());
            for (slot, value) in pending.into_iter().enumerate() {
                self.bytecode.emit_init_in_object_slot(
                    dst.variable(),
                    value.variable(),
                    (slot as u32).into(),
                );
                self.register_allocator.dealloc(value);
            }
        }
        true
    }

    pub(super) fn ox_object(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::ObjectExpression<'_>,
        dst: &Register,
    ) {
        if self.ox_fast_object(cx, node, dst) {
            return;
        }
        self.bytecode.emit_store_empty_object(dst.variable());
        for prop in &node.properties {
            match prop {
                o::ObjectPropertyKind::SpreadProperty(s) => {
                    let source = self.register_allocator.alloc();
                    self.ox_expr(cx, &s.argument, &source);
                    self.bytecode.emit_copy_data_properties(
                        dst.variable(),
                        source.variable(),
                        ThinVec::new(),
                    );
                    self.register_allocator.dealloc(source);
                }
                o::ObjectPropertyKind::ObjectProperty(p) => self.ox_object_field(cx, p, dst),
            }
        }
    }

    fn ox_object_field(&mut self, cx: &Cx<'_, '_>, p: &o::ObjectProperty<'_>, dst: &Register) {
        use o::PropertyKind::{Get, Init, Set};
        let name = if p.computed {
            None
        } else {
            self.ox_static_key(&p.key)
        };
        let key = if name.is_none() {
            let key = self.register_allocator.alloc();
            self.ox_key(cx, &p.key, p.computed, &key);
            Some(key)
        } else {
            None
        };
        let value = self.register_allocator.alloc();
        let method = p.method || p.kind != Init;
        let proto = !method && !p.shorthand && !self.json_parse && name == Some(Sym::__PROTO__);
        if method {
            let o::Expression::FunctionExpression(f) = &p.value else {
                cx.fail(p.span, "方法缺少函数体")
            };
            let inferred = name.map(|sym| {
                let prefix = match p.kind {
                    Init => return sym,
                    Get => "get ",
                    Set => "set ",
                };
                let mut units: Vec<u16> = prefix.encode_utf16().collect();
                units.extend(sym.to_js_string(self.interner()).to_vec());
                self.interner.get_or_intern(units.as_slice())
            });
            let index = self.ox_function(cx, f, inferred, true);
            self.emit_get_function(&value, index);
            self.bytecode
                .emit_set_home_object(value.variable(), dst.variable());
        } else {
            self.ox_named(cx, &p.value, name.filter(|_| !proto), &value);
        }
        let obj = dst.variable();
        let val = value.variable();
        if let Some(key) = key {
            let k = key.variable();
            if method
                || p.value
                    .without_parentheses()
                    .is_anonymous_function_definition()
            {
                let prefix: u32 = match p.kind {
                    Init => 0,
                    Get => 1,
                    Set => 2,
                };
                self.bytecode.emit_set_function_name(val, k, prefix.into());
            }
            match p.kind {
                Init => self.bytecode.emit_define_own_property_by_value(val, k, obj),
                Get => self.bytecode.emit_set_property_getter_by_value(val, k, obj),
                Set => self.bytecode.emit_set_property_setter_by_value(val, k, obj),
            }
            self.register_allocator.dealloc(key);
        } else if proto {
            self.bytecode.emit_set_prototype(obj, val);
        } else {
            let idx =
                self.get_or_insert_name(name.unwrap_or_else(|| cx.fail(p.span, "缺少静态属性名")));
            match p.kind {
                Init => self
                    .bytecode
                    .emit_define_own_property_by_name(obj, val, idx.into()),
                Get => self
                    .bytecode
                    .emit_set_property_getter_by_name(obj, val, idx.into()),
                Set => self
                    .bytecode
                    .emit_set_property_setter_by_name(obj, val, idx.into()),
            }
        }
        self.register_allocator.dealloc(value);
    }

    fn ox_const_element(&mut self, item: &o::ArrayExpressionElement<'_>) -> Option<Element> {
        use o::ArrayExpressionElement as E;
        Some(match item {
            E::Elision(_) => Element::Hole,
            E::BooleanLiteral(b) => Element::Bool(b.value),
            E::NullLiteral(_) => Element::Null,
            E::NumericLiteral(n) => number_element(n.value),
            E::StringLiteral(s) => Element::String(self.ox_string(&s.value, s.lone_surrogates)),
            E::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                let o::Expression::NumericLiteral(n) = &u.argument else {
                    return None;
                };
                number_element(-n.value)
            }
            _ => return None,
        })
    }

    pub(super) fn ox_array(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::ArrayExpression<'_>,
        dst: &Register,
    ) {
        let out = dst.variable();
        if (1..=1024).contains(&node.elements.len())
            && let Some(items) = node
                .elements
                .iter()
                .map(|e| self.ox_const_element(e))
                .collect::<Option<Vec<_>>>()
        {
            let site = self.array_literals.len() as u32;
            self.array_literals
                .push(ArrayLiteralSite::new(items.into_boxed_slice()));
            self.bytecode.emit_store_array_literal(out, site.into());
            return;
        }
        self.bytecode.emit_store_new_array(out);
        for item in &node.elements {
            match item {
                o::ArrayExpressionElement::Elision(_) => {
                    self.bytecode.emit_push_elision_to_array(out)
                }
                o::ArrayExpressionElement::SpreadElement(s) => {
                    let temp = self.register_allocator.alloc();
                    self.ox_expr(cx, &s.argument, &temp);
                    self.bytecode.emit_get_iterator(temp.variable());
                    self.bytecode.emit_push_iterator_to_array(out);
                    self.register_allocator.dealloc(temp);
                }
                _ => {
                    let expr = item
                        .as_expression()
                        .unwrap_or_else(|| cx.fail(item.span(), "数组元素无效"));
                    self.ox_operand(cx, expr, |compiler, op| {
                        compiler.bytecode.emit_push_value_to_array(op, out)
                    });
                }
            }
        }
    }

    pub(super) fn ox_template(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::TemplateLiteral<'_>,
        dst: &Register,
    ) {
        let mut parts = Vec::with_capacity(node.quasis.len() + node.expressions.len());
        for (i, part) in node.quasis.iter().enumerate() {
            let cooked = part
                .value
                .cooked
                .unwrap_or_else(|| cx.fail(part.span, "模板转义无效"));
            if !cooked.is_empty() || node.expressions.is_empty() {
                let text = self.ox_string(&cooked, part.lone_surrogates);
                if node.expressions.is_empty() {
                    self.emit_store_literal(Literal::String(text), dst);
                    return;
                }
                let value = self.register_allocator.alloc();
                self.emit_store_literal(Literal::String(text), &value);
                parts.push(value);
            }
            if let Some(expr) = node.expressions.get(i) {
                let value = self.register_allocator.alloc();
                self.ox_expr(cx, expr, &value);
                // ToString 可触发用户代码，必须先于下一次插值求值。
                if i + 1 < node.expressions.len() {
                    self.bytecode.emit_concat_to_string(
                        value.variable(),
                        thin_vec::thin_vec![value.variable()],
                    );
                }
                parts.push(value);
            }
        }
        let args = parts.iter().map(|r| r.variable()).collect();
        self.bytecode.emit_concat_to_string(dst.variable(), args);
        for part in parts {
            self.register_allocator.dealloc(part);
        }
    }

    pub(super) fn ox_tagged(
        &mut self,
        cx: &Cx<'_, '_>,
        node: &o::TaggedTemplateExpression<'_>,
        dst: &Register,
    ) {
        let this = self.register_allocator.alloc();
        let function = self.register_allocator.alloc();
        let tag = node.tag.without_parentheses();
        if let Some(member) = tag.as_member_expression() {
            self.ox_member_this(cx, member, &this, &function);
        } else if let o::Expression::ChainExpression(chain) = tag {
            self.ox_chain_this(cx, chain, &this, &function);
        } else {
            self.bytecode.emit_store_undefined(this.variable());
            self.ox_expr(cx, tag, &function);
        }
        self.push_from_register(&this);
        self.push_from_register(&function);
        self.register_allocator.dealloc(this);
        self.register_allocator.dealloc(function);

        // 链式标签共享表达式起点，用反引号位置区分每个模板实例。
        let t = &node.quasi;
        let site =
            (u64::from(cx.unit.frame.absolute(t.span.start)) << 32) | u64::from(cx.identifier);
        let jump = self.template_lookup(dst, site);
        let mut parts = Vec::with_capacity(2 * t.quasis.len());
        for part in &t.quasis {
            let cooked = self.register_allocator.alloc();
            if let Some(value) = part.value.cooked {
                let text = self.ox_string(&value, part.lone_surrogates);
                self.emit_store_literal(Literal::String(text), &cooked);
            } else {
                self.bytecode.emit_store_undefined(cooked.variable());
            }
            parts.push(cooked);
            let raw = self.register_allocator.alloc();
            let text = self.ox_string(&part.value.raw, false);
            self.emit_store_literal(Literal::String(text), &raw);
            parts.push(raw);
        }
        let args = parts.iter().map(|r| r.index()).collect();
        self.bytecode
            .emit_template_create(site, dst.variable(), args);
        for part in parts {
            self.register_allocator.dealloc(part);
        }
        self.patch_jump(jump);
        self.push_from_register(dst);
        for expr in &t.expressions {
            self.ox_stack(cx, expr);
        }
        self.bytecode
            .emit_call((t.expressions.len() as u32 + 1).into());
        self.pop_into_register(dst);
    }
}
