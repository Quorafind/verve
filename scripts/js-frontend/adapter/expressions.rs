use super::*;
use crate::lexer::regex::RegExpFlags;
use b::expression::{
    Await, ImportMeta, NewTarget, Parenthesized, RegExpLiteral, This, Yield,
    literal::{Literal, LiteralKind},
    operator::{Binary, Conditional, binary::BinaryOp},
};
use num_bigint::BigInt;

impl Lower<'_> {
    pub(super) fn expr(&mut self, expr: &o::Expression<'_>) -> L<b::Expression> {
        use o::Expression as E;
        let kind = match expr {
            E::BooleanLiteral(v) => LiteralKind::Bool(v.value),
            E::NullLiteral(_) => LiteralKind::Null,
            E::StringLiteral(v) => LiteralKind::String(self.string(v)?),
            E::NumericLiteral(v) => {
                // 只有无损往返的数字才能走 Boa 的 i32 快路径，保留负零。
                #[allow(clippy::cast_possible_truncation)]
                let int = v.value as i32;
                if f64::from(int).to_bits() == v.value.to_bits() {
                    LiteralKind::Int(int)
                } else {
                    LiteralKind::Num(v.value)
                }
            }
            E::BigIntLiteral(v) => {
                // Oxc 已将不同进制的字面量规范化为十进制数字。
                let value = BigInt::parse_bytes(v.value.as_bytes(), 10)
                    .ok_or_else(|| self.error(v.span, "无效的 BigInt 字面量"))?;
                LiteralKind::BigInt(Box::new(value))
            }
            E::RegExpLiteral(v) => return self.regexp_literal(v),
            E::Identifier(v) => return Ok(self.id(v.name.as_str(), v.span).into()),
            E::ThisExpression(v) => return Ok(This::new(self.span(v.span)).into()),
            E::NewTarget(v) => return Ok(NewTarget::new(self.span(v.span)).into()),
            E::ImportMeta(v) => return Ok(ImportMeta::new(self.span(v.span)).into()),
            E::ParenthesizedExpression(v) => {
                return Ok(Parenthesized::new(self.expr(&v.expression)?, self.span(v.span)).into());
            }
            E::AwaitExpression(v) => {
                return Ok(Await::new(Box::new(self.expr(&v.argument)?), self.span(v.span)).into());
            }
            E::YieldExpression(v) => {
                let argument = v.argument.as_ref().map(|arg| self.expr(arg)).transpose()?;
                return Ok(Yield::new(argument, v.delegate, self.span(v.span)).into());
            }
            E::ConditionalExpression(v) => {
                return Ok(Conditional::new(
                    self.expr(&v.test)?,
                    self.expr(&v.consequent)?,
                    self.expr(&v.alternate)?,
                )
                .into());
            }
            E::SequenceExpression(v) => return self.sequence_expr(v),
            E::ArrayExpression(v) => return self.array(v),
            E::ObjectExpression(v) => return self.object(v),
            E::TemplateLiteral(v) => return self.template_expr(v),
            E::TaggedTemplateExpression(v) => return self.tagged(v),
            E::ClassExpression(v) => return self.class_expr(v),
            E::FunctionExpression(v) => return self.function_expr(v),
            E::ArrowFunctionExpression(v) => return self.arrow(v),
            E::AssignmentExpression(v) => return self.assignment(v),
            E::BinaryExpression(v) => return self.binary(v),
            E::LogicalExpression(v) => return self.logical(v),
            E::UnaryExpression(v) => return self.unary(v),
            E::UpdateExpression(v) => return self.update(v),
            E::PrivateInExpression(v) => return self.private_in(v),
            E::CallExpression(v) => return self.call(v),
            E::NewExpression(v) => return self.construct(v),
            E::ChainExpression(v) => return self.chain(v),
            E::ImportExpression(v) => return self.import_call(v),
            E::ComputedMemberExpression(_)
            | E::StaticMemberExpression(_)
            | E::PrivateFieldExpression(_) => {
                return Ok(self.member(expr.to_member_expression())?.into());
            }
            E::Super(_) => return Err(self.error(expr.span(), "super 不能单独作为表达式")),
            E::JSXElement(_) | E::JSXFragment(_) => {
                return Err(self.error(expr.span(), "不支持 JSX 表达式"));
            }
            E::TSAsExpression(_)
            | E::TSSatisfiesExpression(_)
            | E::TSTypeAssertion(_)
            | E::TSNonNullExpression(_)
            | E::TSInstantiationExpression(_) => {
                return Err(self.error(expr.span(), "不支持 TypeScript 表达式"));
            }
            E::V8IntrinsicExpression(_) => {
                return Err(self.error(expr.span(), "不支持 V8 内部函数"));
            }
        };
        Ok(Literal::new(kind, self.span(expr.span())).into())
    }

    fn sequence_expr(&mut self, seq: &o::SequenceExpression<'_>) -> L<b::Expression> {
        // Oxc 用列表表示逗号表达式，Boa 的二元运算按从左到右结合。
        let (first, rest) = seq
            .expressions
            .split_first()
            .ok_or_else(|| self.error(seq.span, "逗号表达式不能为空"))?;
        let mut lhs = self.expr(first)?;
        for rhs in rest {
            lhs = Binary::new(BinaryOp::Comma, lhs, self.expr(rhs)?).into();
        }
        Ok(lhs)
    }

    fn regexp_literal(&mut self, literal: &o::RegExpLiteral<'_>) -> L<b::Expression> {
        // Oxc 只读取正则字面量边界，沿用 Boa 词法器的模式校验与标志顺序。
        let pattern = literal.regex.pattern.text.as_str();
        let flags = literal.regex.flags.to_inline_string();
        let flags = flags
            .as_str()
            .parse::<RegExpFlags>()
            .map_err(|err| self.error(literal.span, &err))?;
        regress::backends::try_parse(pattern.chars().map(u32::from), flags.into())
            .map_err(|err| self.error(literal.span, &format!("无效的正则表达式: {err}")))?;
        let mut buf = [0; 8];
        Ok(RegExpLiteral::new(
            self.sym(pattern),
            self.sym(flags.write_to_buf(&mut buf)),
            self.span(literal.span),
        )
        .into())
    }
}
