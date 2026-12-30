use super::*;
use b::expression::{
    Call, ImportCall, ImportPhase, New, Optional, OptionalOperation, OptionalOperationKind as Kind,
    Spread, SuperCall,
    access::{
        PrivatePropertyAccess, PropertyAccess, PropertyAccessField, SimplePropertyAccess,
        SuperPropertyAccess,
    },
};
use b::function::PrivateName;

#[derive(Clone, Copy)]
enum Step<'s, 'a> {
    Member(&'s o::MemberExpression<'a>),
    Call(&'s o::CallExpression<'a>),
}

impl Lower<'_> {
    fn access_name(&mut self, field: &o::PrivateIdentifier) -> PrivateName {
        PrivateName::new(self.sym(field.name.as_str()), self.span(field.span))
    }

    fn access_field(&mut self, m: &o::MemberExpression) -> L<PropertyAccessField> {
        match m {
            o::MemberExpression::ComputedMemberExpression(v) => {
                Ok(self.expr(&v.expression)?.into())
            }
            o::MemberExpression::StaticMemberExpression(v) => {
                Ok(self.id(v.property.name.as_str(), v.property.span).into())
            }
            o::MemberExpression::PrivateFieldExpression(v) => {
                Err(self.error(v.span, "私有字段不能用于 super"))
            }
        }
    }

    pub(super) fn member(&mut self, m: &o::MemberExpression) -> L<PropertyAccess> {
        if matches!(m.object(), o::Expression::Super(_)) {
            return Ok(SuperPropertyAccess::new(self.access_field(m)?, self.span(m.span())).into());
        }
        let object = self.expr(m.object())?;
        if let o::MemberExpression::PrivateFieldExpression(v) = m {
            return Ok(PrivatePropertyAccess::new(
                object,
                self.access_name(&v.field),
                self.span(v.span),
            )
            .into());
        }
        Ok(SimplePropertyAccess::new(object, self.access_field(m)?).into())
    }

    fn call_args(&mut self, args: &[o::Argument]) -> L<Box<[b::Expression]>> {
        args.iter()
            .map(|arg| match arg {
                o::Argument::SpreadElement(v) => {
                    Ok(Spread::new(self.expr(&v.argument)?, self.span(v.span)).into())
                }
                _ => self.expr(arg.to_expression()),
            })
            .collect()
    }

    pub(super) fn call(&mut self, v: &o::CallExpression) -> L<b::Expression> {
        if matches!(v.callee, o::Expression::Super(_)) {
            return Ok(SuperCall::new(self.call_args(&v.arguments)?, self.span(v.span)).into());
        }
        Ok(Call::new(
            self.expr(&v.callee)?,
            self.call_args(&v.arguments)?,
            self.span(v.span),
        )
        .into())
    }

    pub(super) fn construct(&mut self, v: &o::NewExpression) -> L<b::Expression> {
        Ok(New::from(Call::new(
            self.expr(&v.callee)?,
            self.call_args(&v.arguments)?,
            self.span(v.span),
        ))
        .into())
    }

    pub(super) fn import_call(&mut self, v: &o::ImportExpression) -> L<b::Expression> {
        let phase = match v.phase {
            Some(o::ImportPhase::Source) => ImportPhase::Source,
            Some(o::ImportPhase::Defer) => ImportPhase::Defer,
            None => ImportPhase::Evaluation,
        };
        Ok(ImportCall::new(
            self.expr(&v.source)?,
            v.options.as_ref().map(|e| self.expr(e)).transpose()?,
            phase,
            self.span(v.span),
        )
        .into())
    }

    pub(super) fn chain(&mut self, v: &o::ChainExpression) -> L<b::Expression> {
        let mut step = match &v.expression {
            o::ChainElement::CallExpression(c) => Step::Call(c),
            o::ChainElement::TSNonNullExpression(t) => {
                return Err(self.error(t.span, "不支持 TypeScript 非空断言"));
            }
            other => Step::Member(other.to_member_expression()),
        };
        // Oxc 从外向内嵌套。保留首个 ?. 之前的完整接收者，遇到括号或子链即停止。
        let mut steps = Vec::new();
        let mut base = None;
        loop {
            let (object, optional, end) = match step {
                Step::Member(m) => (m.object(), m.optional(), m.span().end),
                Step::Call(c) => (&c.callee, c.optional, c.span.end),
            };
            steps.push((step, optional, OS::new(object.span().end, end)));
            if optional {
                base = Some((object, steps.len()));
            }
            step = match object {
                o::Expression::CallExpression(c) => Step::Call(c),
                _ => match object.as_member_expression() {
                    Some(m) => Step::Member(m),
                    None => break,
                },
            };
        }
        let (object, count) = base.ok_or_else(|| self.error(v.span, "可选链缺少可选操作"))?;
        let target = self.expr(object)?;
        let mut ops = Vec::with_capacity(count);
        for (step, optional, span) in steps.into_iter().take(count).rev() {
            let kind = match step {
                Step::Call(c) => Kind::Call {
                    args: self.call_args(&c.arguments)?,
                },
                Step::Member(o::MemberExpression::PrivateFieldExpression(p)) => {
                    Kind::PrivatePropertyAccess {
                        field: self.access_name(&p.field),
                    }
                }
                Step::Member(m) => Kind::SimplePropertyAccess {
                    field: self.access_field(m)?,
                },
            };
            ops.push(OptionalOperation::new(kind, optional, self.span(span)));
        }
        Ok(Optional::new(target, ops.into_boxed_slice(), self.span(v.span)).into())
    }
}
