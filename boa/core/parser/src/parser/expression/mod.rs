//! Expression parsing.
//!
//! More information:
//!  - [MDN documentation][mdn]
//!  - [ECMAScript specification][spec]
//!
//! [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Operators
//! [spec]: https://tc39.es/ecma262/#sec-ecmascript-language-expressions

mod assignment;
mod fpl_or_exp;
mod identifiers;
mod left_hand_side;
mod primary;
mod unary;
mod update;

pub(in crate::parser) mod await_expr;

#[cfg(test)]
mod tests;

use crate::{
    Error,
    lexer::{InputElement, TokenKind},
    parser::{
        AllowAwait, AllowIn, AllowYield, Cursor, OrAbrupt, ParseResult, TokenParser,
        expression::assignment::ExponentiationExpression,
    },
    source::ReadChar,
};
use boa_ast::{
    self as ast, Keyword, Position, Punctuator, Spanned,
    expression::{
        Identifier,
        operator::{
            Binary, BinaryInPrivate,
            binary::{ArithmeticOp, BinaryOp, BitwiseOp, LogicalOp, RelationalOp},
        },
    },
    function::PrivateName,
};
use boa_interner::{Interner, Sym};

pub(super) use self::{assignment::AssignmentExpression, primary::Initializer};
pub(in crate::parser) use {
    fpl_or_exp::FormalParameterListOrExpression,
    identifiers::{BindingIdentifier, LabelIdentifier},
    left_hand_side::LeftHandSideExpression,
    primary::object_initializer::{
        AsyncGeneratorMethod, AsyncMethod, GeneratorMethod, PropertyName,
    },
};

/// Binding power constants for the Pratt binary expression parser.
///
/// Matches the ECMAScript operator precedence table from `ShortCircuitExpression` through
/// `MultiplicativeExpression`, preserving Boa's right-associative `||` AST shape and early errors
/// for unparenthesized `??` mixed with `||` or `&&`.
pub(in crate::parser) const BP_COALESCE: u8 = 1;
const BP_BOOL_OR: u8 = 3;
const BP_BOOL_AND: u8 = 5;
const BP_BIT_OR: u8 = 7;
const BP_BIT_XOR: u8 = 9;
const BP_BIT_AND: u8 = 11;
const BP_EQUALITY: u8 = 13;
pub(in crate::parser) const BP_RELATIONAL: u8 = 15;
const BP_SHIFT: u8 = 17;
const BP_ADDITIVE: u8 = 19;
const BP_MULTIPLICATIVE: u8 = 21;

/// Maps an infix operator token to `(lbp, rbp, BinaryOp)`.
#[inline]
pub(in crate::parser) const fn infix_binding_power(
    kind: &TokenKind,
    allow_in: bool,
) -> Option<(u8, u8, BinaryOp)> {
    match kind {
        TokenKind::Punctuator(p) => match *p {
            Punctuator::Coalesce => Some((
                BP_COALESCE,
                BP_BIT_OR,
                BinaryOp::Logical(LogicalOp::Coalesce),
            )),
            // Right-associative `||` matches Boa's existing `ShortCircuitExpression` AST shape.
            Punctuator::BoolOr => Some((BP_BOOL_OR, BP_BOOL_OR, BinaryOp::Logical(LogicalOp::Or))),
            Punctuator::BoolAnd => Some((
                BP_BOOL_AND,
                BP_BOOL_AND + 1,
                BinaryOp::Logical(LogicalOp::And),
            )),
            Punctuator::Or => Some((BP_BIT_OR, BP_BIT_OR + 1, BinaryOp::Bitwise(BitwiseOp::Or))),
            Punctuator::Xor => Some((
                BP_BIT_XOR,
                BP_BIT_XOR + 1,
                BinaryOp::Bitwise(BitwiseOp::Xor),
            )),
            Punctuator::And => Some((
                BP_BIT_AND,
                BP_BIT_AND + 1,
                BinaryOp::Bitwise(BitwiseOp::And),
            )),
            Punctuator::Eq => Some((
                BP_EQUALITY,
                BP_EQUALITY + 1,
                BinaryOp::Relational(RelationalOp::Equal),
            )),
            Punctuator::NotEq => Some((
                BP_EQUALITY,
                BP_EQUALITY + 1,
                BinaryOp::Relational(RelationalOp::NotEqual),
            )),
            Punctuator::StrictEq => Some((
                BP_EQUALITY,
                BP_EQUALITY + 1,
                BinaryOp::Relational(RelationalOp::StrictEqual),
            )),
            Punctuator::StrictNotEq => Some((
                BP_EQUALITY,
                BP_EQUALITY + 1,
                BinaryOp::Relational(RelationalOp::StrictNotEqual),
            )),
            Punctuator::LessThan => Some((
                BP_RELATIONAL,
                BP_RELATIONAL + 1,
                BinaryOp::Relational(RelationalOp::LessThan),
            )),
            Punctuator::GreaterThan => Some((
                BP_RELATIONAL,
                BP_RELATIONAL + 1,
                BinaryOp::Relational(RelationalOp::GreaterThan),
            )),
            Punctuator::LessThanOrEq => Some((
                BP_RELATIONAL,
                BP_RELATIONAL + 1,
                BinaryOp::Relational(RelationalOp::LessThanOrEqual),
            )),
            Punctuator::GreaterThanOrEq => Some((
                BP_RELATIONAL,
                BP_RELATIONAL + 1,
                BinaryOp::Relational(RelationalOp::GreaterThanOrEqual),
            )),
            Punctuator::LeftSh => Some((BP_SHIFT, BP_SHIFT + 1, BinaryOp::Bitwise(BitwiseOp::Shl))),
            Punctuator::RightSh => {
                Some((BP_SHIFT, BP_SHIFT + 1, BinaryOp::Bitwise(BitwiseOp::Shr)))
            }
            Punctuator::URightSh => {
                Some((BP_SHIFT, BP_SHIFT + 1, BinaryOp::Bitwise(BitwiseOp::UShr)))
            }
            Punctuator::Add => Some((
                BP_ADDITIVE,
                BP_ADDITIVE + 1,
                BinaryOp::Arithmetic(ArithmeticOp::Add),
            )),
            Punctuator::Sub => Some((
                BP_ADDITIVE,
                BP_ADDITIVE + 1,
                BinaryOp::Arithmetic(ArithmeticOp::Sub),
            )),
            Punctuator::Mul => Some((
                BP_MULTIPLICATIVE,
                BP_MULTIPLICATIVE + 1,
                BinaryOp::Arithmetic(ArithmeticOp::Mul),
            )),
            Punctuator::Div => Some((
                BP_MULTIPLICATIVE,
                BP_MULTIPLICATIVE + 1,
                BinaryOp::Arithmetic(ArithmeticOp::Div),
            )),
            Punctuator::Mod => Some((
                BP_MULTIPLICATIVE,
                BP_MULTIPLICATIVE + 1,
                BinaryOp::Arithmetic(ArithmeticOp::Mod),
            )),
            _ => None,
        },
        TokenKind::Keyword((Keyword::InstanceOf, false)) => Some((
            BP_RELATIONAL,
            BP_RELATIONAL + 1,
            BinaryOp::Relational(RelationalOp::InstanceOf),
        )),
        TokenKind::Keyword((Keyword::In, false)) if allow_in => Some((
            BP_RELATIONAL,
            BP_RELATIONAL + 1,
            BinaryOp::Relational(RelationalOp::In),
        )),
        _ => None,
    }
}

/// Expression parsing.
///
/// More information:
///  - [MDN documentation][mdn]
///  - [ECMAScript specification][spec]
///
/// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Operators
/// [spec]: https://tc39.es/ecma262/#prod-Expression
#[derive(Debug, Clone, Copy)]
pub(super) struct Expression {
    allow_in: AllowIn,
    allow_yield: AllowYield,
    allow_await: AllowAwait,
}

impl Expression {
    /// Creates a new `Expression` parser.
    pub(super) fn new<I, Y, A>(allow_in: I, allow_yield: Y, allow_await: A) -> Self
    where
        I: Into<AllowIn>,
        Y: Into<AllowYield>,
        A: Into<AllowAwait>,
    {
        Self {
            allow_in: allow_in.into(),
            allow_yield: allow_yield.into(),
            allow_await: allow_await.into(),
        }
    }
}

impl<R> TokenParser<R> for Expression
where
    R: ReadChar,
{
    type Output = ast::Expression;

    fn parse(self, cursor: &mut Cursor<R>, interner: &mut Interner) -> ParseResult<Self::Output> {
        let mut lhs = AssignmentExpression::new(self.allow_in, self.allow_yield, self.allow_await)
            .parse(cursor, interner)?;
        while let Some(tok) = cursor.peek(0, interner)? {
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::Comma) => {
                    if cursor.peek(1, interner).or_abrupt()?.kind()
                        == &TokenKind::Punctuator(Punctuator::CloseParen)
                    {
                        return Ok(lhs);
                    }

                    if cursor.peek(1, interner).or_abrupt()?.kind()
                        == &TokenKind::Punctuator(Punctuator::Spread)
                    {
                        return Ok(lhs);
                    }

                    cursor.advance(interner);

                    lhs = Binary::new(
                        Punctuator::Comma
                            .as_binary_op()
                            .expect("Could not get binary operation."),
                        lhs,
                        AssignmentExpression::new(
                            self.allow_in,
                            self.allow_yield,
                            self.allow_await,
                        )
                        .parse(cursor, interner)?,
                    )
                    .into();
                }
                _ => break,
            }
        }

        Ok(lhs)
    }
}

/// Parses a logical/binary expression using single-loop Pratt precedence climbing.
///
/// Covers `ShortCircuitExpression` down through `MultiplicativeExpression` in a single parser
/// frame instead of ten recursive-descent levels.
///
/// More information:
///  - [MDN documentation][mdn]
///  - [ECMAScript specification][spec]
///
/// [mdn]: https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Operators/Logical_Operators
/// [spec]: https://tc39.es/ecma262/#prod-ShortCircuitExpression
#[derive(Debug, Clone, Copy)]
struct ShortCircuitExpression {
    allow_in: AllowIn,
    allow_yield: AllowYield,
    allow_await: AllowAwait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviousExpr {
    None,
    Logical,
    Coalesce,
}

impl ShortCircuitExpression {
    /// Creates a new `ShortCircuitExpression` parser.
    pub(super) fn new<I, Y, A>(allow_in: I, allow_yield: Y, allow_await: A) -> Self
    where
        I: Into<AllowIn>,
        Y: Into<AllowYield>,
        A: Into<AllowAwait>,
    {
        Self {
            allow_in: allow_in.into(),
            allow_yield: allow_yield.into(),
            allow_await: allow_await.into(),
        }
    }

    fn parse_binary<R: ReadChar>(
        self,
        cursor: &mut Cursor<R>,
        interner: &mut Interner,
        min_bp: u8,
        mut previous: PreviousExpr,
    ) -> ParseResult<FormalParameterListOrExpression> {
        let mut disallow_relational = false;
        let mut lhs = if min_bp <= BP_RELATIONAL && self.allow_in.0 {
            let token = cursor.peek(0, interner).or_abrupt()?;
            if let TokenKind::PrivateIdentifier(identifier) = *token.kind() {
                let identifier_span = token.span();
                let next = cursor.peek(1, interner).or_abrupt()?;
                match *next.kind() {
                    TokenKind::Keyword((Keyword::In, true)) => {
                        return Err(Error::general(
                            "Keyword must not contain escaped characters",
                            next.span().start(),
                        ));
                    }
                    TokenKind::Keyword((Keyword::In, false)) => {
                        cursor.advance(interner);
                        cursor.advance(interner);
                        let rhs = self
                            .parse_binary(cursor, interner, BP_SHIFT, PreviousExpr::None)?
                            .try_into_expression()?;
                        disallow_relational = true;
                        BinaryInPrivate::new(PrivateName::new(identifier, identifier_span), rhs)
                            .into()
                    }
                    _ => {
                        cursor.set_goal(InputElement::Div);
                        match ExponentiationExpression::new(self.allow_yield, self.allow_await)
                            .parse(cursor, interner)?
                        {
                            FormalParameterListOrExpression::Expression(expr) => expr,
                            other => return Ok(other),
                        }
                    }
                }
            } else {
                cursor.set_goal(InputElement::Div);
                match ExponentiationExpression::new(self.allow_yield, self.allow_await)
                    .parse(cursor, interner)?
                {
                    FormalParameterListOrExpression::Expression(expr) => expr,
                    other => return Ok(other),
                }
            }
        } else {
            cursor.set_goal(InputElement::Div);
            match ExponentiationExpression::new(self.allow_yield, self.allow_await)
                .parse(cursor, interner)?
            {
                FormalParameterListOrExpression::Expression(expr) => expr,
                other => return Ok(other),
            }
        };

        while let Some(tok) = cursor.peek(0, interner)? {
            let kind = tok.kind();
            let Some((lbp, rbp, op)) = infix_binding_power(kind, self.allow_in.0) else {
                if min_bp <= BP_RELATIONAL
                    && !disallow_relational
                    && matches!(
                        *kind,
                        TokenKind::Keyword((Keyword::InstanceOf | Keyword::In, true))
                    )
                {
                    return Err(Error::general(
                        "Keyword must not contain escaped characters",
                        tok.span().start(),
                    ));
                }
                break;
            };

            if lbp < min_bp || (disallow_relational && lbp == BP_RELATIONAL) {
                break;
            }

            let next_previous = match op {
                BinaryOp::Logical(LogicalOp::And) => {
                    if previous == PreviousExpr::Coalesce {
                        return Err(Error::expected(
                            ["??".to_owned()],
                            tok.to_string(interner),
                            tok.span(),
                            "logical expression (cannot use '??' without parentheses within '||' or '&&')",
                        ));
                    }
                    previous = PreviousExpr::Logical;
                    PreviousExpr::None
                }
                BinaryOp::Logical(LogicalOp::Or) => {
                    if previous == PreviousExpr::Coalesce {
                        return Err(Error::expected(
                            ["??".to_owned()],
                            tok.to_string(interner),
                            tok.span(),
                            "logical expression (cannot use '??' without parentheses within '||' or '&&')",
                        ));
                    }
                    previous = PreviousExpr::Logical;
                    PreviousExpr::Logical
                }
                BinaryOp::Logical(LogicalOp::Coalesce) => {
                    if previous == PreviousExpr::Logical {
                        return Err(Error::expected(
                            ["&&".to_owned(), "||".to_owned()],
                            tok.to_string(interner),
                            tok.span(),
                            "cannot use '??' unparenthesized within '||' or '&&'",
                        ));
                    }
                    previous = PreviousExpr::Coalesce;
                    PreviousExpr::None
                }
                _ => PreviousExpr::None,
            };

            disallow_relational = false;
            cursor.advance(interner);
            let rhs = self
                .parse_binary(cursor, interner, rbp, next_previous)?
                .try_into_expression()?;
            lhs = Binary::new(op, lhs, rhs).into();
        }

        Ok(lhs.into())
    }
}

impl<R> TokenParser<R> for ShortCircuitExpression
where
    R: ReadChar,
{
    type Output = FormalParameterListOrExpression;

    fn parse(self, cursor: &mut Cursor<R>, interner: &mut Interner) -> ParseResult<Self::Output> {
        self.parse_binary(cursor, interner, BP_COALESCE, PreviousExpr::None)
    }
}

/// Returns an error if `arguments` or `eval` are used as identifier in strict mode.
fn check_strict_arguments_or_eval(ident: Identifier, position: Position) -> ParseResult<()> {
    match ident.sym() {
        Sym::ARGUMENTS => Err(Error::general(
            "unexpected identifier `arguments` in strict mode",
            position,
        )),
        Sym::EVAL => Err(Error::general(
            "unexpected identifier `eval` in strict mode",
            position,
        )),
        _ => Ok(()),
    }
}
