//! This module contains Function and Class AST nodes.
//!
//! ECMAScript defines multiple types of functions and classes.
//! They are split into different AST nodes to reduce ambiguity and to make the AST more readable.
//!
//! - Functions:
//!   - [`FunctionDeclaration`]
//!   - [`FunctionExpression`]
//! - Async functions:
//!   - [`AsyncFunctionDeclaration`]
//!   - [`AsyncFunctionExpression`]
//! - Generators
//!   - [`GeneratorDeclaration`]
//!   - [`GeneratorExpression`]
//! - Async Generators
//!   - [`AsyncGeneratorDeclaration`]
//!   - [`AsyncGeneratorExpression`]
//! - Arrow Functions
//!   - [`ArrowFunction`]
//! - Async Arrow Functions
//!   - [`AsyncArrowFunction`]
//! - Classes
//!   - [`ClassDeclaration`]
//!   - [`ClassExpression`]

mod arrow_function;
mod async_arrow_function;
mod async_function;
mod async_generator;
mod class;
mod generator;
mod ordinary_function;
mod parameters;

use std::{ops::ControlFlow, rc::Rc};

pub use arrow_function::ArrowFunction;
pub use async_arrow_function::AsyncArrowFunction;
pub use async_function::{AsyncFunctionDeclaration, AsyncFunctionExpression};
pub use async_generator::{AsyncGeneratorDeclaration, AsyncGeneratorExpression};
use boa_interner::{Interner, Sym, ToIndentedString};
pub use class::{
    ClassDeclaration, ClassElement, ClassElementName, ClassExpression, ClassFieldDefinition,
    ClassMethodDefinition, PrivateFieldDefinition, PrivateName, StaticBlockBody,
};
pub use generator::{GeneratorDeclaration, GeneratorExpression};
pub use ordinary_function::{FunctionDeclaration, FunctionExpression};
pub use parameters::{FormalParameter, FormalParameterList, FormalParameterListFlags};

use crate::{
    LinearPosition, Position, Span, Spanned, StatementList, StatementListItem,
    visitor::{VisitWith, Visitor, VisitorMut},
};

/// Metadata collected during zero-AST pre-parsing of a function body.
///
/// Holds the exact UTF-8 byte span and starting source coordinates needed to re-parse the body
/// on first call (preserving line/column numbers and nested `Function.prototype.toString()`
/// spans), plus summary flags and referenced symbols needed by outer scope analysis.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LazyFunctionBody {
    /// Start byte offset inside the full UTF-8 source text (immediately after `{`).
    pub byte_start: usize,
    /// End byte offset inside the full UTF-8 source text (immediately before `}`).
    pub byte_end: usize,
    /// 1-based `(line, column)` at `byte_start`.
    pub start_pos: Position,
    /// Linear UTF-16 offset at `byte_start`.
    pub start_linear_pos: LinearPosition,
    /// Linear UTF-16 offset immediately before the closing `}` (end of body text).
    pub body_linear_pos_end: LinearPosition,
    /// Linear UTF-16 offset immediately after the closing `}`.
    pub linear_pos_end: LinearPosition,
    /// Whether this function body is strict (inherited or via `"use strict"` directive).
    pub strict: bool,
    /// Whether this function body (or any nested function) contains a direct `eval(...)`.
    pub contains_direct_eval: bool,
    /// Whether this function body (or nested arrow) references `this`.
    pub contains_this: bool,
    /// Whether this function body (or nested arrow) references `super`.
    pub contains_super: bool,
    /// Whether this function body (or nested arrow) references `new.target`.
    pub contains_new_target: bool,
    /// Top-level lexically declared names inside this function body (for parameter/body early error checks).
    pub top_level_lex_names: Box<[Sym]>,
    /// Referenced identifier symbols inside this body that may capture outer bindings.
    pub referenced_idents: Box<[Sym]>,
}

/// A Function body.
///
/// Since `Script` and `FunctionBody` have the same semantics, this is currently
/// only an alias of the former.
///
/// More information:
///  - [ECMAScript reference][spec]
///
/// [spec]: https://tc39.es/ecma262/#prod-FunctionBody
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionBody {
    // Shared, so a function whose body is compiled when it is first called can keep its body
    // without copying it out of the tree.
    pub(crate) statements: Rc<StatementList>,
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) lazy: Option<Box<LazyFunctionBody>>,
    span: Span,
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for FunctionBody {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self {
            statements: Rc::new(StatementList::arbitrary(u)?),
            lazy: None,
            span: Span::arbitrary(u)?,
        })
    }
}

impl FunctionBody {
    /// Creates a new `FunctionBody` AST node.
    #[inline]
    #[must_use]
    pub fn new(statements: StatementList, span: Span) -> Self {
        Self {
            statements: Rc::new(statements),
            lazy: None,
            span,
        }
    }

    /// Creates a lazily pre-parsed `FunctionBody` AST node without allocating child statements.
    #[inline]
    #[must_use]
    pub fn new_lazy(lazy: LazyFunctionBody, span: Span) -> Self {
        let statements = Rc::new(StatementList::new([], lazy.linear_pos_end, lazy.strict));
        Self {
            statements,
            lazy: Some(Box::new(lazy)),
            span,
        }
    }

    /// Returns the lazy pre-parsed metadata if this function body has not been fully parsed yet.
    #[inline]
    #[must_use]
    pub fn lazy(&self) -> Option<&LazyFunctionBody> {
        self.lazy.as_deref()
    }

    /// Returns `true` if this function body was lazily pre-parsed.
    #[inline]
    #[must_use]
    pub const fn is_lazy(&self) -> bool {
        self.lazy.is_some()
    }

    /// Gets the list of statements.
    #[inline]
    #[must_use]
    pub fn statements(&self) -> &[StatementListItem] {
        self.statements.statements()
    }

    /// Gets the statement list.
    #[inline]
    #[must_use]
    pub fn statement_list(&self) -> &StatementList {
        &self.statements
    }

    /// Get the strict mode.
    #[inline]
    #[must_use]
    pub fn strict(&self) -> bool {
        self.statements.strict()
    }

    /// Get end of linear position in source code.
    #[inline]
    #[must_use]
    pub fn linear_pos_end(&self) -> LinearPosition {
        self.statements.linear_pos_end()
    }
}

impl Spanned for FunctionBody {
    #[inline]
    fn span(&self) -> Span {
        self.span
    }
}

impl ToIndentedString for FunctionBody {
    fn to_indented_string(&self, interner: &Interner, indentation: usize) -> String {
        self.statements.to_indented_string(interner, indentation)
    }
}

impl VisitWith for FunctionBody {
    fn visit_with<'a, V>(&'a self, visitor: &mut V) -> ControlFlow<V::BreakTy>
    where
        V: Visitor<'a>,
    {
        for statement in self.statements.statements() {
            visitor.visit_statement_list_item(statement)?;
        }
        ControlFlow::Continue(())
    }

    fn visit_with_mut<'a, V>(&'a mut self, visitor: &mut V) -> ControlFlow<V::BreakTy>
    where
        V: VisitorMut<'a>,
    {
        for statement in &mut *Rc::make_mut(&mut self.statements).statements {
            visitor.visit_statement_list_item_mut(statement)?;
        }
        ControlFlow::Continue(())
    }
}
