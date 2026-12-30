use super::*;
use b::expression::literal::{
    ArrayLiteral, ObjectLiteral, ObjectMethodDefinition, PropertyDefinition, TemplateElement,
    TemplateLiteral,
};
use b::property::{MethodDefinitionKind, PropertyName};

impl Lower<'_> {
    pub(super) fn property(&mut self, key: &o::PropertyKey, computed: bool) -> L<PropertyName> {
        if !computed {
            match key {
                o::PropertyKey::StaticIdentifier(id) => {
                    return Ok(PropertyName::Literal(self.id(&id.name, id.span)));
                }
                o::PropertyKey::StringLiteral(s) => {
                    return Ok(PropertyName::Literal(Id::new(
                        self.string(s)?,
                        self.span(s.span),
                    )));
                }
                // Boa 保留数字表达式，由运行时按 JS 规则转为属性名。
                o::PropertyKey::NumericLiteral(_) | o::PropertyKey::BigIntLiteral(_) => {}
                _ => return Err(self.error(key.span(), "不支持的静态属性名")),
            }
        }
        let expr = key
            .as_expression()
            .ok_or_else(|| self.error(key.span(), "计算属性缺少表达式"))?;
        Ok(PropertyName::Computed(self.expr(expr)?))
    }

    pub(super) fn object(&mut self, obj: &o::ObjectExpression) -> L<b::Expression> {
        let mut properties = Vec::with_capacity(obj.properties.len());
        for prop in &obj.properties {
            properties.push(match prop {
                o::ObjectPropertyKind::SpreadProperty(s) => {
                    PropertyDefinition::SpreadObject(self.expr(&s.argument)?)
                }
                o::ObjectPropertyKind::ObjectProperty(p) if p.shorthand => {
                    let o::Expression::Identifier(id) = &p.value else {
                        return Err(self.error(p.span, "对象简写属性必须是标识符"));
                    };
                    PropertyDefinition::IdentifierReference(self.id(&id.name, id.span))
                }
                o::ObjectPropertyKind::ObjectProperty(p) => {
                    let key = self.property(&p.key, p.computed)?;
                    if p.method || p.kind != o::PropertyKind::Init {
                        let o::Expression::FunctionExpression(f) = &p.value else {
                            return Err(self.error(p.span, "对象方法缺少函数"));
                        };
                        let kind = match p.kind {
                            o::PropertyKind::Get => MethodDefinitionKind::Get,
                            o::PropertyKind::Set => MethodDefinitionKind::Set,
                            o::PropertyKind::Init => match (f.r#async, f.generator) {
                                (true, true) => MethodDefinitionKind::AsyncGenerator,
                                (true, false) => MethodDefinitionKind::Async,
                                (false, true) => MethodDefinitionKind::Generator,
                                (false, false) => MethodDefinitionKind::Ordinary,
                            },
                        };
                        let (params, body) = self.function_parts(f)?;
                        PropertyDefinition::MethodDefinition(ObjectMethodDefinition::new(
                            key,
                            params,
                            body,
                            kind,
                            self.linear(p.span.start),
                        ))
                    } else {
                        PropertyDefinition::Property(key, self.expr(&p.value)?)
                    }
                }
            });
        }
        Ok(ObjectLiteral::new(properties, self.span(obj.span)).into())
    }

    pub(super) fn array(&mut self, array: &o::ArrayExpression) -> L<b::Expression> {
        let mut elements = Vec::with_capacity(array.elements.len());
        for item in &array.elements {
            elements.push(match item {
                o::ArrayExpressionElement::Elision(_) => None,
                o::ArrayExpressionElement::SpreadElement(s) => Some(b::Expression::Spread(
                    b::expression::Spread::new(self.expr(&s.argument)?, self.span(s.span)),
                )),
                _ => Some(
                    self.expr(
                        item.as_expression()
                            .ok_or_else(|| self.error(item.span(), "无效数组元素"))?,
                    )?,
                ),
            });
        }
        // Oxc 已将赋值模式单独建模，普通数组不需要解构时的尾逗号检查。
        Ok(ArrayLiteral::new(elements, false, self.span(array.span)).into())
    }

    fn cooked_template(&mut self, part: &o::TemplateElement) -> L<Option<Sym>> {
        part.value
            .cooked
            .map(|value| self.cooked(value.as_str(), part.lone_surrogates))
            .transpose()
    }

    pub(super) fn template_expr(&mut self, t: &o::TemplateLiteral) -> L<b::Expression> {
        let mut elements = Vec::with_capacity(t.quasis.len() + t.expressions.len());
        for (i, part) in t.quasis.iter().enumerate() {
            let value = self
                .cooked_template(part)?
                .ok_or_else(|| self.error(part.span, "模板字符串转义无效"))?;
            elements.push(TemplateElement::String(value));
            if let Some(expr) = t.expressions.get(i) {
                elements.push(TemplateElement::Expr(self.expr(expr)?));
            }
        }
        Ok(TemplateLiteral::new(elements.into_boxed_slice(), self.span(t.span)).into())
    }

    pub(super) fn tagged(&mut self, t: &o::TaggedTemplateExpression) -> L<b::Expression> {
        let tag = self.expr(&t.tag)?;
        let mut raw = Vec::with_capacity(t.quasi.quasis.len());
        let mut cooked = Vec::with_capacity(t.quasi.quasis.len());
        for part in &t.quasi.quasis {
            raw.push(self.sym(&part.value.raw));
            cooked.push(self.cooked_template(part)?);
        }
        let exprs = t
            .quasi
            .expressions
            .iter()
            .map(|expr| self.expr(expr))
            .collect::<L<Vec<_>>>()?;
        // 与 Boa 游标一致，嵌套模板先分配编号，低 32 位保留脚本标识。
        self.template += 1;
        let identifier = (u64::from(self.template) << 32) | u64::from(self.identifier);
        Ok(b::expression::TaggedTemplate::new(
            tag,
            raw.into(),
            cooked.into(),
            exprs.into(),
            identifier,
            self.span(t.span),
        )
        .into())
    }
}
