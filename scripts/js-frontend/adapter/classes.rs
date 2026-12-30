use super::*;
use b::function::{
    ClassDeclaration, ClassElement, ClassElementName, ClassExpression, ClassFieldDefinition,
    ClassMethodDefinition, FunctionBody, FunctionExpression, PrivateFieldDefinition, PrivateName,
    StaticBlockBody,
};
use b::property::MethodDefinitionKind as Kind;

struct ClassParts {
    parent: Option<b::Expression>,
    constructor: Option<FunctionExpression>,
    elements: Box<[ClassElement]>,
}

impl Lower<'_> {
    pub(super) fn class_expr(&mut self, class: &o::Class) -> L<b::Expression> {
        let name = class
            .id
            .as_ref()
            .map(|id| self.id(id.name.as_str(), id.span));
        let parts = self.class_parts(class, name)?;
        Ok(ClassExpression::new(
            name,
            parts.parent,
            parts.constructor,
            parts.elements,
            name.is_some(),
            self.span(class.span),
        )
        .with_linear_span(self.range(class.span))
        .into())
    }

    pub(super) fn class_decl(&mut self, class: &o::Class, default: bool) -> L<b::Declaration> {
        let name = match &class.id {
            Some(id) => self.id(id.name.as_str(), id.span),
            None if default => Id::new(Sym::DEFAULT, self.span(class.span)),
            None => return Err(self.error(class.span, "缺少类声明名称")),
        };
        let parts = self.class_parts(class, Some(name))?;
        Ok(
            ClassDeclaration::new(name, parts.parent, parts.constructor, parts.elements)
                .with_linear_span(self.range(class.span))
                .into(),
        )
    }

    fn class_parts(&mut self, class: &o::Class, name: Option<Id>) -> L<ClassParts> {
        if !class.decorators.is_empty() {
            return Err(self.error(class.span, "不支持类装饰器"));
        }
        // extends 表达式也属于严格模式，失败时同样恢复外层状态。
        let outer = std::mem::replace(&mut self.strict, true);
        let result = self.strict_class_parts(class, name);
        self.strict = outer;
        result
    }

    fn strict_class_parts(&mut self, class: &o::Class, name: Option<Id>) -> L<ClassParts> {
        let parent = class
            .heritage
            .as_ref()
            .map(|h| self.expr(&h.expression))
            .transpose()?;
        let mut constructor = None;
        let mut elements = Vec::with_capacity(class.body.body.len());
        for element in &class.body.body {
            elements.push(match element {
                o::ClassElement::StaticBlock(block) => {
                    let list = self.list(&[], &block.body, block.span.end, true)?;
                    ClassElement::StaticBlock(StaticBlockBody::new(FunctionBody::new(
                        list, self.span(block.span))))
                }
                o::ClassElement::PropertyDefinition(field) => self.class_field(field)?,
                o::ClassElement::MethodDefinition(method) => {
                    if !method.decorators.is_empty() {
                        return Err(self.error(method.span, "不支持方法装饰器"));
                    }
                    // Boa 将构造器独立保存在类节点上，计算属性名仍由普通方法处理。
                    if method.kind == o::MethodDefinitionKind::Constructor {
                        if constructor.is_some() {
                            return Err(self.error(method.span, "重复的类构造器"));
                        }
                        let (params, body) = self.function_parts(&method.value)?;
                        constructor = Some(FunctionExpression::new(name, params, body,
                            Some(self.range(method.span)), false, self.span(method.span)));
                        continue;
                    }
                    let key = self.class_key(&method.key, method.computed)?;
                    let (params, body) = self.function_parts(&method.value)?;
                    let kind = match method.kind {
                        o::MethodDefinitionKind::Get => Kind::Get,
                        o::MethodDefinitionKind::Set => Kind::Set,
                        _ => match (method.value.r#async, method.value.generator) {
                            (true, true) => Kind::AsyncGenerator,
                            (true, false) => Kind::Async,
                            (false, true) => Kind::Generator,
                            (false, false) => Kind::Ordinary,
                        },
                    };
                    ClassElement::MethodDefinition(ClassMethodDefinition::new(
                        key, params, body, kind, method.r#static, self.linear(method.span.start)))
                }
                o::ClassElement::AccessorProperty(_) | o::ClassElement::TSIndexSignature(_) =>
                    return Err(self.error(element.span(), "不支持自动访问器或 TypeScript 索引签名")),
            });
        }
        Ok(ClassParts {
            parent,
            constructor,
            elements: elements.into_boxed_slice(),
        })
    }

    fn class_key(&mut self, key: &o::PropertyKey, computed: bool) -> L<ClassElementName> {
        match key {
            o::PropertyKey::PrivateIdentifier(id) => Ok(ClassElementName::PrivateName(
                PrivateName::new(self.sym(id.name.as_str()), self.span(id.span)),
            )),
            _ => self
                .property(key, computed)
                .map(ClassElementName::PropertyName),
        }
    }

    fn class_field(&mut self, field: &o::PropertyDefinition) -> L<ClassElement> {
        if !field.decorators.is_empty() {
            return Err(self.error(field.span, "不支持字段装饰器"));
        }
        let key = self.class_key(&field.key, field.computed)?;
        let mut value = field.value.as_ref().map(|v| self.expr(v)).transpose()?;
        Ok(match key {
            ClassElementName::PrivateName(name) => {
                if let Some(expr) = &mut value
                    && expr.is_anonymous_function_definition()
                    && let o::PropertyKey::PrivateIdentifier(id) = &field.key
                {
                    expr.set_anonymous_function_definition_name(
                        &self.id(&format!("#{}", id.name.as_str()), id.span),
                    );
                }
                let def = PrivateFieldDefinition::new(name, value);
                if field.r#static {
                    ClassElement::PrivateStaticFieldDefinition(def)
                } else {
                    ClassElement::PrivateFieldDefinition(def)
                }
            }
            ClassElementName::PropertyName(name) => {
                if let (Some(expr), Some(id)) = (&mut value, name.literal()) {
                    expr.set_anonymous_function_definition_name(&id);
                }
                let def = ClassFieldDefinition::new(name, value);
                if field.r#static {
                    ClassElement::StaticFieldDefinition(def)
                } else {
                    ClassElement::FieldDefinition(def)
                }
            }
        })
    }
}
