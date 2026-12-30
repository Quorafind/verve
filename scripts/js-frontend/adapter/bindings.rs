use super::*;
use b::{
    declaration::{Binding, Variable},
    expression::operator::assign::AssignTarget as Target,
    function::{FormalParameter, FormalParameterList},
    pattern::{
        ArrayPattern, ArrayPatternElement as ArrayItem, ObjectPattern,
        ObjectPatternElement as ObjectItem,
    },
    property::PropertyName,
};

// 声明与赋值共用 Boa 的解构元素，只有赋值允许属性访问目标。
struct Element {
    target: Target,
    default_init: Option<b::Expression>,
}

impl Element {
    fn new(target: Target, mut default_init: Option<b::Expression>) -> Self {
        if let (Target::Identifier(id), Some(expr)) = (&target, &mut default_init) {
            expr.set_anonymous_function_definition_name(id);
        }
        Self {
            target,
            default_init,
        }
    }

    fn array(self) -> ArrayItem {
        let Self {
            target,
            default_init,
        } = self;
        match target {
            Target::Identifier(ident) => ArrayItem::SingleName {
                ident,
                default_init,
            },
            Target::Access(access) => ArrayItem::PropertyAccess {
                access,
                default_init,
            },
            Target::Pattern(pattern) => ArrayItem::Pattern {
                pattern,
                default_init,
            },
        }
    }

    fn object(self, name: PropertyName) -> ObjectItem {
        let Self {
            target,
            default_init,
        } = self;
        match target {
            Target::Identifier(ident) => ObjectItem::SingleName {
                name,
                ident,
                default_init,
            },
            Target::Access(access) => ObjectItem::AssignmentPropertyAccess {
                name,
                access,
                default_init,
            },
            Target::Pattern(pattern) => ObjectItem::Pattern {
                name,
                pattern,
                default_init,
            },
        }
    }
}

impl Lower<'_> {
    pub(super) fn params(&mut self, params: &o::FormalParameters) -> L<FormalParameterList> {
        let mut items = Vec::with_capacity(params.items.len() + usize::from(params.rest.is_some()));
        for param in &params.items {
            let binding = self.binding(&param.pattern)?;
            let mut init = param
                .initializer
                .as_ref()
                .map(|expr| self.expr(expr))
                .transpose()?;
            if let (Binding::Identifier(id), Some(expr)) = (&binding, &mut init) {
                expr.set_anonymous_function_definition_name(id);
            }
            items.push(FormalParameter::new(
                parameter_variable(binding, init),
                false,
            ));
        }
        if let Some(rest) = &params.rest {
            items.push(FormalParameter::new(
                parameter_variable(self.binding(&rest.rest.argument)?, None),
                true,
            ));
        }
        Ok(FormalParameterList::from_parameters(items))
    }

    fn binding_target(&mut self, pattern: &o::BindingPattern) -> L<Target> {
        Ok(match self.binding(pattern)? {
            Binding::Identifier(id) => Target::Identifier(id),
            Binding::Pattern(pattern) => Target::Pattern(pattern),
        })
    }

    fn binding_element(&mut self, pattern: &o::BindingPattern) -> L<Element> {
        if let o::BindingPattern::AssignmentPattern(p) = pattern {
            return Ok(Element::new(
                self.binding_target(&p.left)?,
                Some(self.expr(&p.right)?),
            ));
        }
        Ok(Element::new(self.binding_target(pattern)?, None))
    }

    pub(super) fn binding(&mut self, pattern: &o::BindingPattern) -> L<Binding> {
        match pattern {
            o::BindingPattern::BindingIdentifier(id) => {
                Ok(Binding::Identifier(self.id(id.name.as_str(), id.span)))
            }
            o::BindingPattern::AssignmentPattern(p) => {
                Err(self.error(p.span, "unexpected standalone binding default"))
            }
            o::BindingPattern::ArrayPattern(p) => {
                let mut items =
                    Vec::with_capacity(p.elements.len() + usize::from(p.rest.is_some()));
                for item in &p.elements {
                    items.push(match item {
                        Some(item) => self.binding_element(item)?.array(),
                        None => ArrayItem::Elision,
                    });
                }
                if let Some(rest) = &p.rest {
                    items.push(array_rest(self.binding_target(&rest.argument)?));
                }
                Ok(Binding::Pattern(
                    ArrayPattern::new(items.into(), self.span(p.span)).into(),
                ))
            }
            o::BindingPattern::ObjectPattern(p) => {
                let mut items =
                    Vec::with_capacity(p.properties.len() + usize::from(p.rest.is_some()));
                for item in &p.properties {
                    let name = self.property(&item.key, item.computed)?;
                    items.push(self.binding_element(&item.value)?.object(name));
                }
                if let Some(rest) = &p.rest {
                    let Binding::Identifier(ident) = self.binding(&rest.argument)? else {
                        return Err(self.error(rest.span, "invalid object rest binding"));
                    };
                    items.push(ObjectItem::RestProperty { ident });
                }
                Ok(Binding::Pattern(
                    ObjectPattern::new(items.into(), self.span(p.span)).into(),
                ))
            }
        }
    }

    pub(super) fn simple_target(&mut self, t: &o::SimpleAssignmentTarget) -> L<Target> {
        if let o::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = t {
            return Ok(Target::Identifier(self.id(id.name.as_str(), id.span)));
        }
        let member = t
            .as_member_expression()
            .ok_or_else(|| self.error(t.span(), "unsupported assignment target"))?;
        Ok(Target::Access(self.member(member)?))
    }

    fn assignment_element(&mut self, t: &o::AssignmentTargetMaybeDefault) -> L<Element> {
        if let o::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(p) = t {
            return Ok(Element::new(
                self.target(&p.binding)?,
                Some(self.expr(&p.init)?),
            ));
        }
        let target = t
            .as_assignment_target()
            .ok_or_else(|| self.error(t.span(), "invalid assignment element"))?;
        Ok(Element::new(self.target(target)?, None))
    }

    pub(super) fn target(&mut self, t: &o::AssignmentTarget) -> L<Target> {
        match t {
            o::AssignmentTarget::ArrayAssignmentTarget(p) => {
                let mut items =
                    Vec::with_capacity(p.elements.len() + usize::from(p.rest.is_some()));
                for item in &p.elements {
                    items.push(match item {
                        Some(item) => self.assignment_element(item)?.array(),
                        None => ArrayItem::Elision,
                    });
                }
                if let Some(rest) = &p.rest {
                    items.push(array_rest(self.target(&rest.target)?));
                }
                Ok(Target::Pattern(
                    ArrayPattern::new(items.into(), self.span(p.span)).into(),
                ))
            }
            o::AssignmentTarget::ObjectAssignmentTarget(p) => {
                use o::AssignmentTargetProperty::*;
                let mut items =
                    Vec::with_capacity(p.properties.len() + usize::from(p.rest.is_some()));
                for prop in &p.properties {
                    items.push(match prop {
                        AssignmentTargetPropertyIdentifier(item) => {
                            let id = self.id(item.binding.name.as_str(), item.binding.span);
                            let init =
                                item.init.as_ref().map(|expr| self.expr(expr)).transpose()?;
                            Element::new(Target::Identifier(id), init).object(id.into())
                        }
                        AssignmentTargetPropertyProperty(item) => {
                            let name = self.property(&item.name, item.computed)?;
                            self.assignment_element(&item.binding)?.object(name)
                        }
                    });
                }
                if let Some(rest) = &p.rest {
                    items.push(match self.target(&rest.target)? {
                        Target::Identifier(ident) => ObjectItem::RestProperty { ident },
                        Target::Access(access) => {
                            ObjectItem::AssignmentRestPropertyAccess { access }
                        }
                        Target::Pattern(_) => {
                            return Err(self.error(rest.span, "invalid object rest assignment"));
                        }
                    });
                }
                Ok(Target::Pattern(
                    ObjectPattern::new(items.into(), self.span(p.span)).into(),
                ))
            }
            _ => self.simple_target(
                t.as_simple_assignment_target()
                    .ok_or_else(|| self.error(t.span(), "invalid assignment target"))?,
            ),
        }
    }
}

fn parameter_variable(binding: Binding, init: Option<b::Expression>) -> Variable {
    match binding {
        Binding::Identifier(id) => Variable::from_identifier(id, init),
        Binding::Pattern(pattern) => Variable::from_pattern(pattern, init),
    }
}

fn array_rest(target: Target) -> ArrayItem {
    match target {
        Target::Identifier(ident) => ArrayItem::SingleNameRest { ident },
        Target::Access(access) => ArrayItem::PropertyAccessRest { access },
        Target::Pattern(pattern) => ArrayItem::PatternRest { pattern },
    }
}
